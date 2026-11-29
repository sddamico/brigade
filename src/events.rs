//! The event log: what happened to runs and usage limits, in order, so an
//! orchestrator can wait for the next thing instead of polling, and catch up on
//! what it missed after reconnecting. A run appends `run_finished` when it
//! records its outcome. Limits change in many places, and lift by themselves
//! when their reset time passes, so `reconcile` appends `limit_hit` and
//! `limit_lifted` by comparing the accounts' state with what the log last said.

use crate::accounts;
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// When it resets, if the harness said.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<u64>,
        message: String,
    },
    /// A limit reset, was cleared, or ended with a run that got through.
    LimitLifted {
        account: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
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

/// The limit an event is about: its account, and its model unless it's on the
/// whole account.
type LimitKey = (String, Option<String>);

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
            Kind::LimitHit { account, model, .. } => logged.insert((account.clone(), model.clone()), true),
            Kind::LimitLifted { account, model } => logged.insert((account.clone(), model.clone()), false),
            Kind::RunFinished { .. } => None,
        };
    }
    let current = limits(settings, roster, now, alive);
    let mut kinds = Vec::new();
    for ((account, model), limit) in &current {
        if logged.get(&(account.clone(), model.clone())) != Some(&true) {
            kinds.push(Kind::LimitHit {
                account: account.clone(),
                model: model.clone(),
                until: limit.until,
                message: limit.message.clone(),
            });
        }
    }
    for ((account, model), active) in logged {
        if active && !current.contains_key(&(account.clone(), model.clone())) {
            kinds.push(Kind::LimitLifted { account, model });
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
) -> BTreeMap<LimitKey, accounts::Limit> {
    let mut models: BTreeMap<_, Vec<_>> = roster
        .models_by_account(&settings.env)
        .map(|(account, routes)| {
            (
                account.name.clone(),
                routes.into_iter().map(|(_, model)| model).collect(),
            )
        })
        .collect();
    for account in accounts::known(settings) {
        models.entry(account).or_default();
    }
    let mut limits = BTreeMap::new();
    for (account, routes) in models {
        let state = accounts::load(settings, &account);
        for (model, limit) in state.in_effect(routes.iter().map(String::as_str), now, alive) {
            limits.entry((account.clone(), model)).or_insert(limit);
        }
    }
    limits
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

    /// A backoff limit on agy's gemini-4-neon recorded at 1000, which a run
    /// then probes; returns when the backoff ran out.
    fn probed_limit(settings: &Settings) -> u64 {
        let limit =
            accounts::record_limit(settings, "agy", Some("gemini-4-neon"), "credits too low", None, 1_000).unwrap();
        let mut state = accounts::load(settings, "agy");
        assert!(state.claim_probe("gemini-4-neon", &run("neon-000001"), limit.retry_at));
        accounts::save(settings, "agy", &state).unwrap();
        limit.retry_at
    }

    #[test]
    fn a_limit_isnt_lifted_while_a_run_probes_it() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = Roster::built_in();
        let limit =
            accounts::record_limit(&settings, "agy", Some("gemini-4-neon"), "credits too low", None, 1_000).unwrap();
        reconcile(&settings, &roster, 1_000, &going).unwrap();
        // Once the backoff runs out, one run may try the limit.
        reconcile(&settings, &roster, limit.retry_at, &going).unwrap();
        assert_eq!(limit_events(&settings), [EventName::LimitHit, EventName::LimitLifted]);

        let mut state = accounts::load(&settings, "agy");
        state.claim_probe("gemini-4-neon", &run("neon-000001"), limit.retry_at);
        accounts::save(&settings, "agy", &state).unwrap();
        reconcile(&settings, &roster, limit.retry_at + 60, &going).unwrap();
        reconcile(&settings, &roster, limit.retry_at + 600, &going).unwrap();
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
        accounts::record_limit(
            &settings,
            "agy",
            None,
            "try again later",
            Some(ran_out + 5_000),
            ran_out + 100,
        )
        .unwrap();
        reconcile(&settings, &roster, ran_out + 120, &going).unwrap();
        let limits: Vec<(EventName, Option<String>)> = all(&settings)
            .into_iter()
            .filter_map(|e| match e.kind {
                Kind::LimitHit { model, .. } => Some((EventName::LimitHit, model)),
                Kind::LimitLifted { model, .. } => Some((EventName::LimitLifted, model)),
                Kind::RunFinished { .. } => None,
            })
            .collect();
        assert_eq!(
            limits,
            [
                (EventName::LimitHit, Some("gemini-4-neon".to_string())),
                (EventName::LimitHit, None)
            ],
            "the model's probe is still going"
        );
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
                model: None,
                until: None,
                message: "credits too low".into(),
            },
            Kind::LimitLifted {
                account: "agy".into(),
                model: None,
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
