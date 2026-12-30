//! Drives the brigade binary against fake claude, codex and agy CLIs that
//! record how they were called and print canned output.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::let_underscore_must_use,
    clippy::undocumented_unsafe_blocks,
    reason = "a test's fixtures and the processes it starts are its own, and it fails where brigade would have to cope"
)]

use brigade_backend::accounts;
use brigade_backend::lock::write_atomic;
use brigade_backend::roster_file;
use brigade_domain::limits::{AccountState, Covers, Limit, Quota, Reset, Scope, Window};
use brigade_domain::run_id::RunId;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use support::*;

#[path = "../support/mod.rs"]
mod support;

mod documents;
mod events;
mod failures;
mod fallback;
mod git_hooks;
mod install;
mod leases;
mod limits;
mod mcp;
mod open;
mod results;
mod roster;
mod runs;
mod warnings;
mod worktrees;

fn is_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

#[derive(Deserialize)]
struct Started {
    id: String,
    worktree: Option<StartedWorktree>,
}

#[derive(Deserialize)]
struct StartedWorktree {
    path: PathBuf,
    branch: String,
}

fn detach(sandbox: &Sandbox, args: &[&str]) -> Started {
    detach_with(sandbox, args, &[])
}

fn detach_with(sandbox: &Sandbox, args: &[&str], env: &[(&str, &str)]) -> Started {
    let output = sandbox
        .command(&["run", "--detach", "--json"])
        .args(args)
        .envs(env.iter().copied())
        .output()
        .unwrap();
    run_from_json(&output)
}

fn run_from_json(output: &Output) -> Started {
    assert!(output.status.success(), "{}", stderr(output));
    #[derive(Deserialize)]
    struct RunOutput {
        run: Started,
    }
    serde_json::from_slice::<RunOutput>(&output.stdout).unwrap().run
}

/// Waits until the run's lease has been renewed `times` times from here on. It
/// says when only to the second, so renewals within the same one count once.
fn await_renewals(sandbox: &Sandbox, run: &str, times: usize) {
    let mut last = sandbox.lease(run);
    for renewed in 0..times {
        assert!(
            eventually(|| sandbox.lease(run) > last),
            "nobody renewed the lease of {run} after {renewed} of {times} times"
        );
        last = sandbox.lease(run);
    }
}

/// An account's state as this version stores it, but with a limit missing
/// most of its fields.
fn unparseable_state() -> String {
    let mut state: serde_json::Value = serde_json::from_str(&accounts::written(&AccountState::default())).unwrap();
    state["limit"] = serde_json::json!({ "since": 1 });
    state.to_string()
}

const MUSE_ROSTER: &str = r#"
[[harness]]
name = "muse"
product = "Muse Code"
program = "muse-code"
args = ["exec", "--json", "--model", "{model}"]
efforts = ["low", "high"]
effort_args = ["--effort", "{effort}"]
read_only_args = ["--read-only"]
write_args = ["--yolo"]
resume_args = ["--resume", "{session}"]

[harness.output]
format = "json"
reply = "/result"
session = "/session_id"
error = "/error"
limit_signs = ["usage limit"]

[harness.host]
agents_dir = "~/.muse/agents"
file = "{name}.md"
template = """
---
# {marker}
name: {name}
description: {description}
---

{instructions}
"""

[[account]]
name = "muse"
harness = "muse"

[[account.agent]]
name = "muse"
model = "muse-2"
description = "Muse 2"
"#;

fn calls(sandbox: &Sandbox, cli: &str) -> usize {
    fs::read_to_string(sandbox.root().join("calls").join(cli).join("calls"))
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

fn agent_json(sandbox: &Sandbox, name: &str) -> serde_json::Value {
    let report = json_of(&sandbox.brigade(&["agents", "--json"]));
    let agents = report["agents"].as_array().unwrap();
    agents
        .iter()
        .find(|a| a["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {report}"))
        .clone()
}

/// Waits until `cli` has been called `times` times, so that what's read next
/// isn't from before the last call.
fn await_calls(sandbox: &Sandbox, cli: &str, times: usize) {
    assert!(
        eventually(|| calls(sandbox, cli) == times),
        "{cli} was called {} times",
        calls(sandbox, cli)
    );
}

/// The run's view once `ready` holds for it.
fn view_once(sandbox: &Sandbox, run: &str, ready: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
    let mut view = serde_json::Value::Null;
    assert!(
        eventually(|| {
            view = json_of(&sandbox.brigade(&["wait", run, "--json", "--timeout", "0"]));
            ready(&view)
        }),
        "{view}"
    );
    view
}

/// Waits until the run's worker has looked for a slot and found none. A run
/// reads as waiting from before that.
fn await_look(sandbox: &Sandbox, run: &str) {
    let log = sandbox.run_dir(run).join("worker.log");
    assert!(
        eventually(|| {
            fs::read_to_string(&log).is_ok_and(|text| text.contains("waiting: none of the run's routes has capacity"))
        }),
        "its worker never looked"
    );
}

/// Winds back the backoff of every limit on the account's models so it has
/// run out, with `probe` as the run trying each.
fn run_out_backoffs(sandbox: &Sandbox, account: &str, probe: Option<&str>) {
    edit_account(sandbox, account, |state| {
        assert!(!state.models.is_empty(), "the {account} account has no model limits");
        for limit in state.models.values_mut() {
            let Reset::Backoff { secs, .. } = limit.reset else {
                panic!("a limit with a reset time has no backoff: {limit:?}")
            };
            limit.reset = Reset::Backoff {
                retry_at: now() - 1,
                secs,
                probe: probe.map(|id| RunId::parse(id).unwrap()),
            };
        }
    });
}

/// Moves the reset time of the limit on the whole account into the past.
fn pass_reset(sandbox: &Sandbox, account: &str) {
    edit_account(sandbox, account, |state| {
        let limit = state.limit.as_mut().expect("a limit on the account");
        assert!(matches!(limit.reset, Reset::At(_)), "{limit:?}");
        limit.reset = Reset::At(now() - 1);
    });
}

/// macOS gives another error for a group that is still exiting, whose locks may
/// still be held.
fn group_is_gone(group: i32) -> bool {
    unsafe { libc::killpg(group, 0) == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) }
}

/// Kills a run's worker, and its minder if it has one, once the harness's pid
/// is noted, which a reaper needs to find the harness.
fn kill_worker(sandbox: &Sandbox, id: &str) {
    let worker = await_pid(&sandbox.run_dir(id).join("pid"));
    await_pid(&sandbox.run_dir(id).join("harness.pid"));
    assert_eq!(unsafe { libc::killpg(worker, libc::SIGKILL) }, 0);
    assert!(eventually(|| group_is_gone(worker)), "worker {worker} survived");
}

/// A detached run whose worker is killed once its harness has started the
/// sleep that outlives it.
fn lose_worker(sandbox: &Sandbox) -> (String, i32) {
    let id = detach_with(sandbox, &["astra", "job"], &[(FAKE_SLEEP, LONG_SLEEP)]).id;
    let harness = sandbox.harness_pid("codex");
    await_pid(&sandbox.root().join("calls/codex/sleep"));
    kill_worker(sandbox, &id);
    assert!(!group_is_gone(harness), "the harness's sleep should outlive its worker");
    (id, harness)
}

/// Starts a child in a session of its own, which holds none of the script's
/// output open, and goes on once the child has noted its pid in `away`.
const START_AWAY: &str = r#"
python3 -c '
import os, time
os.setsid()
away = os.path.join(os.environ["HOME"], "away")
with open(away + ".new", "w") as f:
    f.write(str(os.getpid()))
os.rename(away + ".new", away)
time.sleep(300)
' > /dev/null 2>&1 &
until [ -e "$HOME/away" ]; do sleep 0.05; done
"#;

fn away_is_gone(sandbox: &Sandbox) -> bool {
    let away = await_pid(&sandbox.root().join("away"));
    eventually(|| !is_alive(away))
}

/// sol falls back to an agent whose env and args, and its account's, hold
/// literal secrets.
const SECRET_ROSTER: &str = r#"
[[account]]
name = "local"
args = ["--account-flag", "account-arg-secret"]

[[account.agent]]
name = "local-claude"
harness = "claude"
model = "example-model-30b"
description = "A model on its own server"
env = { ANTHROPIC_BASE_URL = "http://example.invalid:8000", ANTHROPIC_AUTH_TOKEN = "env-secret" }
args = ["--agent-flag", "agent-arg-secret"]

[fallbacks]
sol = "local-claude"
"#;

fn carries_no_secret(what: &str, text: &str) {
    for secret in ["env-secret", "account-arg-secret", "agent-arg-secret"] {
        assert!(!text.contains(secret), "{what} carries {secret}: {text}");
    }
}

fn keys(value: &serde_json::Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("not an object: {value}"))
        .keys()
        .map(String::as_str)
        .collect()
}

fn age_run(sandbox: &Sandbox, id: &str, days: u64) {
    let record = sandbox.run_dir(id).join("run.json");
    let mut value: serde_json::Value = serde_json::from_str(&fs::read_to_string(&record).unwrap()).unwrap();
    value["started_at"] = serde_json::json!(value["started_at"].as_u64().unwrap() - days * 24 * 60 * 60);
    fs::write(&record, value.to_string()).unwrap();
}

fn run_rows(sandbox: &Sandbox) -> Vec<serde_json::Value> {
    let output = sandbox.brigade(&["runs", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn pruned_runs(sandbox: &Sandbox) -> usize {
    let before = run_rows(sandbox).len();
    let output = sandbox.brigade(&["runs", "--prune"]);
    assert!(output.status.success(), "{}", stderr(&output));
    before - run_rows(sandbox).len()
}

fn run_state(sandbox: &Sandbox, run: &str) -> String {
    let runs = run_rows(sandbox);
    runs.iter()
        .find(|r| r["id"] == run)
        .map(|r| r["state"].as_str().unwrap().to_string())
        .unwrap_or_else(|| panic!("no run {run} in {runs:?}"))
}

/// A server renews its runs' leases three times in one, so this is 5 seconds
/// between renewals, with 10 to spare.
const MCP_LEASE_SECS: &str = "15";
