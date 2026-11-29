//! The event log: what happened to runs and usage limits, in order, so an
//! orchestrator can wait for the next thing instead of polling, and catch up on
//! what it missed after reconnecting. A run appends `run_finished` when it
//! records its outcome. Limits change in many places, and lift by themselves
//! when their reset time passes, so `reconcile` appends `limit_hit` and
//! `limit_lifted` by comparing the accounts' state with what the log last said.

use crate::accounts::{self, Cause, LimitInEffect, Scope};
use crate::lock::write_atomic;
use crate::roster::Roster;
use crate::run_id::RunId;
use crate::run_status::RunStatus;
use crate::settings::Settings;
use serde::de::value::StrDeserializer;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Increases by one with each event, and is never reused.
    pub id: u64,
    pub at: u64,
    #[serde(flatten)]
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "name", content = "data", rename_all = "snake_case")]
pub enum Kind {
    /// A run recorded its outcome: done, failed, limited or cancelled.
    RunFinished {
        run: RunId,
        agent: String,
        account: String,
        state: RunStatus,
    },
    /// A usage limit took effect: on one model, or with no model on the whole
    /// account.
    LimitHit {
        account: String,
        #[serde(rename = "model", default, skip_serializing_if = "Scope::is_account")]
        scope: Scope,
        /// When it resets, if the harness said.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<u64>,
        /// The harness's `message` about it, or the `quota` that is used up.
        #[serde(flatten)]
        cause: Cause,
    },
    /// A limit reset, was cleared, or ended with a run that got through.
    LimitLifted {
        account: String,
        #[serde(rename = "model", default, skip_serializing_if = "Scope::is_account")]
        scope: Scope,
    },
}

/// What each kind of event is called in the log and over MCP.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventName {
    RunFinished,
    LimitHit,
    LimitLifted,
}

impl EventName {
    /// The event called `name`, as an MCP client names it.
    pub fn parse(name: &str) -> Option<EventName> {
        EventName::deserialize(StrDeserializer::<serde::de::value::Error>::new(name)).ok()
    }
}

impl Kind {
    pub fn name(&self) -> EventName {
        match self {
            Kind::RunFinished { .. } => EventName::RunFinished,
            Kind::LimitHit { .. } => EventName::LimitHit,
            Kind::LimitLifted { .. } => EventName::LimitLifted,
        }
    }

    /// The event's own fields, without its name.
    pub fn data(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("events serialize")["data"].take()
    }
}

/// The limit an event is about: its account, and what on it the limit covers.
type LimitKey = (String, Scope);

fn log_file(state_dir: &Path) -> PathBuf {
    state_dir.join("events.jsonl")
}

fn lock(state_dir: &Path) -> Result<crate::lock::FileLock, String> {
    crate::lock::lock(&state_dir.join("events.lock"))
}

/// Every event in the log, oldest first.
pub fn all(settings: &Settings) -> Vec<Event> {
    read(&settings.state_dir)
}

fn read(state_dir: &Path) -> Vec<Event> {
    fs::read_to_string(log_file(state_dir))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The newest event's id, or 0 before the first.
pub fn latest(settings: &Settings) -> u64 {
    all(settings).last().map_or(0, |e| e.id)
}

/// Appends events for what happened, leaving out a run already reported.
fn append(state_dir: &Path, log: &[Event], kinds: Vec<Kind>, now: u64) -> Result<(), String> {
    let reported: BTreeSet<&RunId> = log
        .iter()
        .filter_map(|e| match &e.kind {
            Kind::RunFinished { run, .. } => Some(run),
            _ => None,
        })
        .collect();
    let mut next = log.last().map_or(1, |e| e.id + 1);
    let mut lines = String::new();
    for kind in kinds {
        if let Kind::RunFinished { run, .. } = &kind
            && reported.contains(run)
        {
            continue;
        }
        let event = Event {
            id: next,
            at: now,
            kind,
        };
        lines.push_str(&serde_json::to_string(&event).expect("events serialize"));
        lines.push('\n');
        next += 1;
    }
    if lines.is_empty() {
        return Ok(());
    }
    let path = log_file(state_dir);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("can't open {}: {e}", path.display()))?;
    file.write_all(lines.as_bytes())
        .map_err(|e| format!("can't write {}: {e}", path.display()))
}

pub fn run_finished(
    settings: &Settings,
    run: &RunId,
    agent: &str,
    account: &str,
    state: RunStatus,
) -> Result<(), String> {
    let _lock = lock(&settings.state_dir)?;
    let kind = Kind::RunFinished {
        run: run.clone(),
        agent: agent.to_string(),
        account: account.to_string(),
        state,
    };
    append(&settings.state_dir, &all(settings), vec![kind], settings.now())
}

/// Appends a `limit_hit` for each limit in effect that the log doesn't have,
/// and a `limit_lifted` for each the log has that's no longer in effect. A
/// limit a run is probing is in effect: `alive` says whether a probe run is
/// still going.
pub fn reconcile(settings: &Settings, roster: &Roster, now: u64, alive: &dyn Fn(&RunId) -> bool) -> Result<(), String> {
    let _lock = lock(&settings.state_dir)?;
    let log = all(settings);
    let mut logged: BTreeMap<LimitKey, bool> = BTreeMap::new();
    for event in &log {
        match &event.kind {
            Kind::LimitHit { account, scope, .. } => logged.insert((account.clone(), scope.clone()), true),
            Kind::LimitLifted { account, scope } => logged.insert((account.clone(), scope.clone()), false),
            Kind::RunFinished { .. } => None,
        };
    }
    let current = limits(settings, roster, now, alive)?;
    let mut kinds = Vec::new();
    for (key, limit) in &current {
        if logged.get(key) != Some(&true) {
            kinds.push(Kind::LimitHit {
                account: key.0.clone(),
                scope: limit.scope.clone(),
                until: limit.lifts.until(),
                cause: limit.cause.clone(),
            });
        }
    }
    for (key, active) in logged {
        if active && !current.contains_key(&key) {
            let (account, scope) = key;
            kinds.push(Kind::LimitLifted { account, scope });
        }
    }
    append(&settings.state_dir, &log, kinds, now)
}

/// Every limit in effect now: on whole accounts, and on the models runs have
/// used or the roster's routes use.
fn limits(
    settings: &Settings,
    roster: &Roster,
    now: u64,
    alive: &dyn Fn(&RunId) -> bool,
) -> Result<BTreeMap<LimitKey, LimitInEffect>, String> {
    let mut models: BTreeMap<String, Vec<String>> = roster
        .accounts()
        .iter()
        .map(|account| {
            let routes = roster.routes_on(&account.name);
            (
                account.name.clone(),
                routes.iter().map(|route| route.listed_model(&settings.env)).collect(),
            )
        })
        .collect();
    for account in accounts::known(settings) {
        models.entry(account).or_default();
    }
    let mut limits = BTreeMap::new();
    for (account, routes) in models {
        let state = accounts::load(settings, &account)?;
        for limit in state.in_effect(routes.iter().map(String::as_str), now, alive) {
            limits.entry((account.clone(), limit.scope.clone())).or_insert(limit);
        }
    }
    Ok(limits)
}

/// Prunes the log as a run starts or `runs --prune` asks, and says on stderr
/// if it couldn't.
pub fn prune_or_warn(settings: &Settings, keep: Duration) {
    if let Err(error) = prune(settings, keep) {
        eprintln!("brigade: couldn't prune the event log: {error}");
    }
}

/// Drops events older than `keep`, but never the newest, so ids keep counting
/// up from it.
pub fn prune(settings: &Settings, keep: Duration) -> Result<(), String> {
    let state_dir = &settings.state_dir;
    let _lock = lock(state_dir)?;
    let log = read(state_dir);
    let cutoff = settings.now().saturating_sub(keep.as_secs());
    let last = log.last().map(|e| e.id);
    let kept: Vec<&Event> = log.iter().filter(|e| e.at > cutoff || Some(e.id) == last).collect();
    if kept.len() == log.len() {
        return Ok(());
    }
    let mut text = String::new();
    for event in kept {
        text.push_str(&serde_json::to_string(event).expect("events serialize"));
        text.push('\n');
    }
    write_atomic(&log_file(state_dir), text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{Lifts, UsedUp, Window};

    use crate::settings::test_settings as settings;

    fn going(_: &RunId) -> bool {
        true
    }

    fn ended(_: &RunId) -> bool {
        false
    }

    fn run(id: &str) -> RunId {
        RunId::parse(id).unwrap()
    }

    fn limit_events(settings: &Settings) -> Vec<EventName> {
        all(settings)
            .iter()
            .filter(|e| matches!(e.kind, Kind::LimitHit { .. } | Kind::LimitLifted { .. }))
            .map(|e| e.kind.name())
            .collect()
    }

    const NEON: &str = "gemini-4-neon";

    fn change(settings: &Settings, f: impl FnOnce(&mut accounts::AccountState)) {
        accounts::update(settings, "agy", f).saved().unwrap();
    }

    /// A backoff limit on agy's gemini-4-neon recorded at 1000; returns when
    /// the backoff runs out.
    fn backoff(settings: &Settings) -> u64 {
        let mut ran_out = 0;
        change(settings, |state| {
            let limit = state.record_limit(&Scope::Model(NEON.into()), "credits too low", None, 1_000);
            ran_out = match limit.lifts {
                Lifts::RetryAt(at) => at,
                lifts => panic!("a limit with no reset time backs off: {lifts:?}"),
            };
        });
        ran_out
    }

    /// The same, which a run then probes.
    fn probed_limit(settings: &Settings) -> u64 {
        let ran_out = backoff(settings);
        change(settings, |state| state.claim_probe(NEON, &run("neon-000001"), ran_out));
        ran_out
    }

    #[test]
    fn a_limit_isnt_lifted_while_a_run_probes_it() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = Roster::built_in();
        let ran_out = backoff(&settings);
        reconcile(&settings, &roster, 1_000, &going).unwrap();
        // Once the backoff runs out, one run may try the limit.
        reconcile(&settings, &roster, ran_out, &going).unwrap();
        assert_eq!(limit_events(&settings), [EventName::LimitHit, EventName::LimitLifted]);

        change(&settings, |state| state.claim_probe(NEON, &run("neon-000001"), ran_out));
        reconcile(&settings, &roster, ran_out + 60, &going).unwrap();
        reconcile(&settings, &roster, ran_out + 600, &going).unwrap();
        assert_eq!(
            limit_events(&settings),
            [EventName::LimitHit, EventName::LimitLifted, EventName::LimitHit],
            "the probe holds other runs, so the limit is in effect until it ends"
        );
    }

    #[test]
    fn a_model_limit_isnt_lifted_when_an_account_limit_hits() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = Roster::built_in();
        let ran_out = probed_limit(&settings);
        reconcile(&settings, &roster, ran_out + 60, &going).unwrap();
        change(&settings, |state| {
            state.record_limit(&Scope::Account, "try again later", Some(ran_out + 5_000), ran_out + 100);
        });
        reconcile(&settings, &roster, ran_out + 120, &going).unwrap();
        let limits: Vec<(EventName, Scope)> = all(&settings)
            .into_iter()
            .filter_map(|e| match e.kind {
                Kind::LimitHit { scope, .. } => Some((EventName::LimitHit, scope)),
                Kind::LimitLifted { scope, .. } => Some((EventName::LimitLifted, scope)),
                Kind::RunFinished { .. } => None,
            })
            .collect();
        assert_eq!(
            limits,
            [
                (EventName::LimitHit, Scope::Model(NEON.into())),
                (EventName::LimitHit, Scope::Account)
            ],
            "the model's probe is still going"
        );
    }

    #[test]
    fn a_limit_event_names_its_model_or_none_for_the_account() {
        let hit = |scope: Scope| {
            serde_json::to_value(Kind::LimitHit {
                account: "agy".into(),
                scope,
                until: None,
                cause: Cause::Message("credits too low".into()),
            })
            .unwrap()
        };
        let on_model = hit(Scope::Model(NEON.into()));
        assert_eq!(on_model["data"]["model"], NEON);
        let on_account = hit(Scope::Account);
        assert!(on_account["data"].get("model").is_none(), "{on_account}");
        for logged in [on_model, on_account] {
            let read: Kind = serde_json::from_value(logged.clone()).unwrap();
            assert_eq!(serde_json::to_value(read).unwrap(), logged);
        }
    }

    #[test]
    fn a_limit_event_carries_the_harnesss_message_or_the_used_up_quota() {
        let hit = |cause: Cause| Event {
            id: 1,
            at: 1_000,
            kind: Kind::LimitHit {
                account: "codex".into(),
                scope: Scope::Account,
                until: Some(9_000),
                cause,
            },
        };
        let said = hit(Cause::Message("try again later".into()));
        let used_up = hit(Cause::Quota(UsedUp {
            name: "codex".into(),
            window: Window::Minutes(300),
        }));
        assert_eq!(
            serde_json::to_value(&said).unwrap()["data"],
            serde_json::json!({"account": "codex", "until": 9_000, "message": "try again later"})
        );
        assert_eq!(
            serde_json::to_value(&used_up).unwrap()["data"],
            serde_json::json!({"account": "codex", "until": 9_000,
                "quota": {"name": "codex", "window": {"minutes": 300}}})
        );
        for event in [said, used_up] {
            let line = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), event, "{line}");
        }
    }

    #[test]
    fn a_probe_that_died_lifts_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = Roster::built_in();
        let ran_out = probed_limit(&settings);
        reconcile(&settings, &roster, ran_out + 60, &going).unwrap();
        assert_eq!(limit_events(&settings), [EventName::LimitHit]);
        reconcile(&settings, &roster, ran_out + 120, &ended).unwrap();
        assert_eq!(limit_events(&settings), [EventName::LimitHit, EventName::LimitLifted]);
    }

    fn finished(run: &str) -> Kind {
        Kind::RunFinished {
            run: self::run(run),
            agent: "sol".into(),
            account: "codex".into(),
            state: RunStatus::Done,
        }
    }

    #[test]
    fn every_event_is_logged_under_its_event_name() {
        let kinds = [
            finished("sol-00000a"),
            Kind::LimitHit {
                account: "agy".into(),
                scope: Scope::Account,
                until: None,
                cause: Cause::Message("credits too low".into()),
            },
            Kind::LimitLifted {
                account: "agy".into(),
                scope: Scope::Account,
            },
        ];
        for kind in kinds {
            let logged = serde_json::to_value(&kind).unwrap();
            assert_eq!(logged["name"], serde_json::to_value(kind.name()).unwrap());
            assert_eq!(EventName::parse(logged["name"].as_str().unwrap()), Some(kind.name()));
        }
    }

    #[test]
    fn pruning_keeps_the_newest_event_so_ids_keep_counting_up() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let week = Duration::from_secs(7 * 24 * 60 * 60);
        clock.set(1_000);
        run_finished(&settings, &run("sol-00000a"), "sol", "codex", RunStatus::Done).unwrap();
        clock.set(2_000);
        run_finished(&settings, &run("sol-00000b"), "sol", "codex", RunStatus::Done).unwrap();
        clock.set(2_000 + week.as_secs() + 1);
        prune(&settings, week).unwrap();
        let kept = all(&settings);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].kind, finished("sol-00000b"));

        clock.set(3_000);
        run_finished(&settings, &run("sol-00000c"), "sol", "codex", RunStatus::Done).unwrap();
        assert_eq!(latest(&settings), 3);
    }

    #[test]
    fn a_run_is_reported_finished_once() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        run_finished(&settings, &run("sol-00000a"), "sol", "codex", RunStatus::Done).unwrap();
        run_finished(&settings, &run("sol-00000a"), "sol", "codex", RunStatus::Failed).unwrap();
        assert_eq!(all(&settings).len(), 1);
    }
}
