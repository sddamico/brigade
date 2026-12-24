//! What the frontends' unit tests share. It's built from what the backend and
//! the domain make public, as the frontends are: a crate's tests can't use
//! another crate's test code, such as `fixtures.rs`.

use crate::runs::{RUN_RECORD_VERSION, RunRecord};
use crate::settings::{Probes, Settings};
use crate::time::Clock;
use crate::vars::Env;
use crate::worktree::without_repo_vars;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

#[derive(Debug)]
struct StoppedClock;

impl Clock for StoppedClock {
    fn now(&self) -> u64 {
        1_000
    }
}

/// Settings under `dir`, on a clock that stays at 1,000.
pub(crate) fn settings(dir: &Path) -> Settings {
    settings_from(Env::from_pairs([("HOME", dir.to_str().unwrap())]))
}

/// The settings brigade reads from `env`, on the same clock.
pub(crate) fn settings_from(env: Env) -> Settings {
    Settings::new(env, Probes::default(), Arc::new(StoppedClock)).unwrap()
}

/// neon's route, as run.json keeps it.
pub(crate) fn neon() -> Value {
    json!({
        "agent": "neon",
        "account": "agy",
        "harness": "agy",
        "model": "gemini-4-neon",
        "efforts": ["low", "medium", "high", "xhigh"],
    })
}

/// A read-only run on neon that hasn't run yet, read from a run.json with
/// `fields` in place of its own.
pub(crate) fn run(fields: Value) -> RunRecord {
    let mut record = json!({
        "version": RUN_RECORD_VERSION,
        "id": "neon-00000a",
        "routes": [neon()],
        "current": 0,
        "access": "read-only",
        "cwd": "/",
        "depth": 1,
        "started_at": 0,
        "wait": false,
    });
    let Value::Object(fields) = fields else {
        panic!("not run.json's fields: {fields}")
    };
    record.as_object_mut().unwrap().extend(fields);
    serde_json::from_value(record).unwrap()
}

/// What git prints for `args` in `dir`, trimmed. It commits as someone made
/// up, whatever the machine's own git config says.
pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let output = without_repo_vars(&mut Command::new("git"))
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}
