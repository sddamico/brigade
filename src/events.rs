//! The event log: what happened to runs and usage limits, in order, so an
//! orchestrator can wait for the next thing instead of polling, and catch up on
//! what it missed after reconnecting. A run appends `run_finished` when it
//! records its outcome. Limits change in many places, and lift by themselves
//! when their reset time passes, so `reconcile` appends `limit_hit` and
//! `limit_lifted` by comparing the accounts' state with what the log last said.

use crate::accounts;
use crate::invocation::expand;
use crate::roster::Roster;
use crate::settings::Settings;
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
        run: String,
        agent: String,
        account: String,
        state: String,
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

pub const NAMES: [&str; 3] = ["run_finished", "limit_hit", "limit_lifted"];

impl Kind {
    pub fn name(&self) -> &'static str {
        match self {
            Kind::RunFinished { .. } => NAMES[0],
            Kind::LimitHit { .. } => NAMES[1],
            Kind::LimitLifted { .. } => NAMES[2],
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
pub fn all(state_dir: &Path) -> Vec<Event> {
    fs::read_to_string(log_file(state_dir))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The newest event's id, or 0 before the first.
pub fn latest(state_dir: &Path) -> u64 {
    all(state_dir).last().map_or(0, |e| e.id)
}

/// Appends events for what happened, leaving out a run already reported.
fn append(state_dir: &Path, log: &[Event], kinds: Vec<Kind>, now: u64) -> Result<(), String> {
    let reported: BTreeSet<&str> = log
        .iter()
        .filter_map(|e| match &e.kind {
            Kind::RunFinished { run, .. } => Some(run.as_str()),
            _ => None,
        })
        .collect();
    let mut next = log.last().map_or(1, |e| e.id + 1);
    let mut lines = String::new();
    for kind in kinds {
        if let Kind::RunFinished { run, .. } = &kind
            && reported.contains(run.as_str())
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
    state_dir: &Path,
    run: &str,
    agent: &str,
    account: &str,
    state: &str,
    now: u64,
) -> Result<(), String> {
    let _lock = lock(state_dir)?;
    let kind = Kind::RunFinished {
        run: run.to_string(),
        agent: agent.to_string(),
        account: account.to_string(),
        state: state.to_string(),
    };
    append(state_dir, &all(state_dir), vec![kind], now)
}

/// Appends a `limit_hit` for each limit in effect that the log doesn't have,
/// and a `limit_lifted` for each the log has that's no longer in effect.
pub fn reconcile(
    settings: &Settings,
    roster: &Roster,
    now: u64,
    var: &dyn Fn(&str) -> Option<String>,
) -> Result<(), String> {
    let _lock = lock(&settings.state_dir)?;
    let log = all(&settings.state_dir);
    let mut logged: BTreeMap<LimitKey, bool> = BTreeMap::new();
    for event in &log {
        match &event.kind {
            Kind::LimitHit { account, model, .. } => logged.insert((account.clone(), model.clone()), true),
            Kind::LimitLifted { account, model } => logged.insert((account.clone(), model.clone()), false),
            Kind::RunFinished { .. } => None,
        };
    }
    let current = limits(settings, roster, now, var);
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
    var: &dyn Fn(&str) -> Option<String>,
) -> BTreeMap<LimitKey, accounts::Limit> {
    let mut models: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for entry in roster.entries() {
        let agent = &entry.agent;
        let model = expand(&agent.model, var).unwrap_or_else(|_| agent.model.clone());
        models.entry(agent.account.name.clone()).or_default().insert(model);
    }
    for account in accounts::known(settings) {
        models.entry(account).or_default();
    }
    let mut limits = BTreeMap::new();
    for (account, routes) in models {
        let state = accounts::load(settings, &account);
        let used: Vec<String> = state.models.keys().cloned().collect();
        for model in std::iter::once(String::new()).chain(routes).chain(used) {
            if let Some((limit, scope)) = state.limit_on(&model, now) {
                limits.entry((account.clone(), scope)).or_insert(limit);
            }
        }
    }
    limits
}

/// Drops events older than `keep`, but never the newest, so ids keep counting
/// up from it.
pub fn prune(state_dir: &Path, keep: Duration, now: u64) -> Result<(), String> {
    let _lock = lock(state_dir)?;
    let log = all(state_dir);
    let cutoff = now.saturating_sub(keep.as_secs());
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
    let path = log_file(state_dir);
    let staged = path.with_extension("jsonl.tmp");
    fs::write(&staged, text).map_err(|e| format!("can't write {}: {e}", staged.display()))?;
    fs::rename(&staged, &path).map_err(|e| format!("can't replace {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finished(run: &str) -> Kind {
        Kind::RunFinished {
            run: run.into(),
            agent: "sol".into(),
            account: "codex".into(),
            state: "done".into(),
        }
    }

    #[test]
    fn pruning_keeps_the_newest_event_so_ids_keep_counting_up() {
        let dir = tempfile::tempdir().unwrap();
        let week = Duration::from_secs(7 * 24 * 60 * 60);
        run_finished(dir.path(), "a", "sol", "codex", "done", 1_000).unwrap();
        run_finished(dir.path(), "b", "sol", "codex", "done", 2_000).unwrap();
        prune(dir.path(), week, 2_000 + week.as_secs() + 1).unwrap();
        let kept = all(dir.path());
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].kind, finished("b"));

        run_finished(dir.path(), "c", "sol", "codex", "done", 3_000).unwrap();
        assert_eq!(latest(dir.path()), 3);
    }

    #[test]
    fn a_run_is_reported_finished_once() {
        let dir = tempfile::tempdir().unwrap();
        run_finished(dir.path(), "a", "sol", "codex", "done", 1_000).unwrap();
        run_finished(dir.path(), "a", "sol", "codex", "failed", 1_001).unwrap();
        assert_eq!(all(dir.path()).len(), 1);
    }
}
