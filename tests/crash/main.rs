//! Kills brigade before each thing it does to the world, then judges what's
//! left by the commands a user would run next. `shim.rs` does the killing, in
//! the binary as it ships. The steps come from a trace of the scenario running
//! untouched, so a write added to brigade is covered without a word here.

#![cfg(target_os = "linux")]
#![expect(
    clippy::disallowed_methods,
    clippy::arithmetic_side_effects,
    reason = "a test's fixtures and the processes it starts are its own"
)]

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Most of a case is waiting on brigade's polls, so more run at once than
/// there are cores.
const AT_ONCE: usize = 12;

const ROSTER: &str = r#"
[[account]]
name = "codex"
harness = "codex"
agents = ["sol", "astra"]
max_runs = 1

[fallbacks]
sol = "opus"
"#;

struct Scenario {
    /// The subcommand whose process is crashed; a run's worker is `__exec`.
    process: &'static str,
    prepare: fn(&Sandbox),
    /// The command that is, or starts, that process.
    command: fn(&Sandbox) -> Command,
}

/// A run starting in a worktree of its own.
const START: Scenario = Scenario {
    process: "run",
    prepare: |_| {},
    command: |sandbox| sandbox.command(&["run", "--detach", "--write", "--worktree", "astra", "job"]),
};

/// A worker that probes a limit, hits it again, falls back to another agent
/// and commits what that one wrote.
const WORK: Scenario = Scenario {
    process: "__exec",
    prepare: |sandbox| {
        let since = now().saturating_sub(3600);
        let backoff = json!({ "backoff": { "retry_at": since + 1800, "secs": 1800 } });
        let limit = json!({ "since": since, "last_hit": since, "message": "out of usage", "reset": backoff });
        let accounts = sandbox.state().join("accounts");
        fs::create_dir_all(&accounts).unwrap();
        fs::write(
            accounts.join("codex.json"),
            json!({ "version": 2, "limit": limit }).to_string(),
        )
        .unwrap();
    },
    command: |sandbox| {
        let mut run = sandbox.command(&["run", "--detach", "--write", "--worktree", "sol", "job"]);
        run.env("FAKE_LIMIT", "codex").env("FAKE_WRITE", "new.txt");
        run
    },
};

/// Whoever finds a run whose worker was killed.
const REAP: Scenario = Scenario {
    process: "wait",
    prepare: |sandbox| {
        let mut run = sandbox.command(&["run", "--detach", "--write", "--worktree", "astra", "job"]);
        assert!(run.env("FAKE_SLEEP", "60").output().unwrap().status.success());
        let id = sandbox.recorded_runs().remove(0);
        let dir = sandbox.runs_dir().join(&id);
        until("the harness is going", || {
            dir.join("tree.json").exists() && sandbox.root.join("calls/codex/sleep").exists()
        });
        kill(fs::read_to_string(dir.join("pid")).unwrap().parse().unwrap());
    },
    command: |sandbox| sandbox.command(&["wait", &sandbox.recorded_runs().remove(0)]),
};

/// A prune of two runs that finished: one changed nothing, one did.
const PRUNE: Scenario = Scenario {
    process: "runs",
    prepare: |sandbox| {
        for wrote in ["", "new.txt"] {
            let mut run = sandbox.command(&["run", "--write", "--worktree", "astra", "job"]);
            assert!(run.env("FAKE_WRITE", wrote).output().unwrap().status.success());
        }
    },
    command: |sandbox| sandbox.command(&["runs", "--prune"]),
};

#[test]
fn a_run_killed_as_it_starts_leaves_nothing_going_or_behind() {
    crash_at_each_step(&START, "kill", matters);
}

#[test]
fn a_worker_killed_at_any_step_loses_no_outcome_event_or_work() {
    crash_at_each_step(&WORK, "kill", matters);
}

#[test]
fn a_reaper_killed_at_any_step_leaves_a_run_the_next_one_can_reap() {
    crash_at_each_step(&REAP, "kill", matters);
}

#[test]
fn a_prune_killed_at_any_step_changes_no_runs_outcome() {
    crash_at_each_step(&PRUNE, "kill", matters);
}

/// Every step, those nothing can see among them, and each change to a file
/// failing as on a full disk too. Worth running after a change to how runs
/// start, end or are pruned. A git or `ps` that can't
/// start is left out: a prune then leaves a worktree behind, and a reaper says
/// it couldn't stop what the harness left running.
#[test]
#[ignore = "takes a minute or two"]
fn every_step_of_every_scenario() {
    let on_a_process = |step: &str| {
        ["spawn", "fork", "kill"]
            .iter()
            .any(|what| step.contains(&format!(" {what}")))
    };
    for scenario in [START, WORK, REAP, PRUNE] {
        crash_at_each_step(&scenario, "kill", |_| true);
        for how in ["fail", "torn"] {
            crash_at_each_step(&scenario, how, |step| !on_a_process(step));
        }
    }
}

/// Whether a kill before the step can leave something the one before it
/// couldn't. The next command sees none of a file on its way to its name, and
/// the directories are there from the first run on.
fn matters(step: &str) -> bool {
    let mut words = step.split(' ').skip(1);
    let (what, on) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
    !(what == "mkdir"
        || what == "open" && (on.ends_with(".tmp") || on.ends_with(".lock"))
        || what == "write" && on.ends_with(".tmp"))
}

fn crash_at_each_step(scenario: &Scenario, how: &str, matters: impl Fn(&str) -> bool + Sync) {
    let untouched = Case::run(scenario, 0, how);
    assert_eq!(untouched.problems, Vec::<String>::new(), "with nothing crashed");
    let mut steps: Vec<u32> = untouched
        .steps
        .iter()
        .filter(|step| matters(step))
        .map(|step| step.split(' ').next().unwrap().parse().unwrap())
        .collect();
    assert!(!steps.is_empty(), "the shim saw brigade do nothing: is it preloaded?");
    steps.reverse();
    let (steps, failed) = (Mutex::new(steps), Mutex::new(BTreeMap::new()));
    std::thread::scope(|scope| {
        for _ in 0..AT_ONCE {
            scope.spawn(|| {
                while let Some(at) = { steps.lock().unwrap().pop() } {
                    let case = Case::run(scenario, at, how);
                    // Runs come in no set order, so this may be another step than the trace had there.
                    let step = case.steps.iter().find(|step| step.starts_with(&format!("{at} ")));
                    if let Some(step) = step.filter(|step| matters(step) && !case.problems.is_empty()) {
                        let problems = case.problems.join("; ");
                        failed
                            .lock()
                            .unwrap()
                            .insert(at, format!("{how} at step {step}: {problems}"));
                    }
                }
            });
        }
    });
    let failed: Vec<String> = failed.into_inner().unwrap().into_values().collect();
    assert!(failed.is_empty(), "{} steps:\n{}", failed.len(), failed.join("\n"));
}

/// A scenario whose process was killed before one step, and what was wrong
/// with what the next commands made of it.
struct Case {
    steps: Vec<String>,
    problems: Vec<String>,
}

impl Case {
    fn run(scenario: &Scenario, at: u32, how: &str) -> Case {
        let sandbox = Sandbox::new();
        (scenario.prepare)(&sandbox);
        let trace = sandbox.root.join("trace");
        (scenario.command)(&sandbox)
            .env("LD_PRELOAD", shim())
            .env("CRASH_IN", scenario.process)
            .env("CRASH_AT", at.to_string())
            .env("CRASH_HOW", how)
            .env("CRASH_TRACE", &trace)
            .output()
            .unwrap();
        let mut problems = Vec::new();
        sandbox.judge(&mut problems);
        let steps = fs::read_to_string(trace).unwrap_or_default();
        Case {
            steps: steps.lines().map(str::to_string).collect(),
            problems,
        }
    }
}

struct Sandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Sandbox {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let bin = root.join("bin");
        for made in [&bin, &root.join("work"), &root.join("config/brigade")] {
            fs::create_dir_all(made).unwrap();
        }
        // Linked, since a fake written here could still be open for writing in
        // a process another case forks, and then wouldn't run.
        let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-cli.sh");
        assert_ne!(
            fs::metadata(fake).unwrap().permissions().mode() & 0o111,
            0,
            "{fake} has to be executable"
        );
        for name in ["claude", "codex", "agy"] {
            symlink(fake, bin.join(name)).unwrap();
        }
        fs::write(root.join("config/brigade/roster.toml"), ROSTER).unwrap();
        let sandbox = Sandbox { _dir: dir, root };
        for args in [
            &["init", "-qb", "main"][..],
            &["commit", "-q", "--allow-empty", "-m", "start"],
        ] {
            sandbox.git(args);
        }
        sandbox
    }

    fn process(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        let path = format!("{}:{}", self.root.join("bin").display(), std::env::var("PATH").unwrap());
        command
            .current_dir(self.root.join("work"))
            .env_clear()
            .envs([("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")])
            .envs([("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@example.com")])
            .envs([("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@example.com")])
            .env("PATH", path)
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("FAKE_LOG", self.root.join("calls"))
            .env("FAKE_FIXTURES", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures"))
            .stdin(Stdio::null());
        command
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.process(env!("CARGO_BIN_EXE_brigade"));
        command.args(args);
        command
    }

    fn brigade(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.brigade(args);
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{args:?}: {output:?}"))
    }

    fn git(&self, args: &[&str]) -> String {
        let output = self.process("git").args(args).output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    fn state(&self) -> PathBuf {
        self.root.join("state/brigade")
    }

    fn runs_dir(&self) -> PathBuf {
        self.state().join("runs")
    }

    /// Every run directory, with a record or without.
    fn run_dirs(&self) -> Vec<PathBuf> {
        let entries = fs::read_dir(self.runs_dir()).into_iter().flatten();
        entries.map(|entry| entry.unwrap().path()).collect()
    }

    fn recorded_runs(&self) -> Vec<String> {
        let recorded = self.run_dirs().into_iter().filter(|dir| dir.join("run.json").exists());
        recorded
            .map(|dir| dir.file_name().unwrap().to_str().unwrap().to_string())
            .collect()
    }

    /// The outcome in a run's result.json: its status and its reply.
    fn outcome(&self, run: &str) -> Option<(Value, Value)> {
        let text = fs::read(self.runs_dir().join(run).join("result.json")).ok()?;
        let outcome: Value = serde_json::from_slice(&text).unwrap();
        Some((outcome["status"].clone(), outcome["message"].clone()))
    }

    /// The processes still going that were started from this sandbox.
    fn processes(&self) -> Vec<(i32, String)> {
        let home = format!("HOME={}\0", self.root.display());
        let mut found = Vec::new();
        for entry in fs::read_dir("/proc").unwrap().flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse() else {
                continue;
            };
            // A zombie's reads as empty.
            let environ = fs::read(entry.path().join("environ")).unwrap_or_default();
            if String::from_utf8_lossy(&environ).contains(&home) {
                let command = fs::read(entry.path().join("cmdline")).unwrap_or_default();
                found.push((pid, String::from_utf8_lossy(&command).replace('\0', " ")));
            }
        }
        found
    }

    fn until_no_worker(&self) {
        until("the worker is gone", || {
            !self
                .processes()
                .iter()
                .any(|(_, command)| command.contains("brigade __exec"))
        });
    }

    /// Runs the commands that come next, and adds what's wrong to `problems`.
    fn judge(&self, problems: &mut Vec<String>) {
        // The worker, when it wasn't the one killed.
        self.until_no_worker();
        let recorded: Vec<_> = self
            .recorded_runs()
            .into_iter()
            .map(|run| (self.outcome(&run), run))
            .collect();
        for (outcome, run) in &recorded {
            let view = self.json(&["wait", "--json", "--timeout", "10", run]);
            match outcome {
                Some(outcome) if *outcome != (view["status"].clone(), view["message"].clone()) => {
                    problems.push(format!("a run recorded as {outcome:?} reads as {view}"));
                }
                None if view["status"] != "failed" => problems.push(format!("a run with no outcome reads as {view}")),
                Some(_) | None => {}
            }
        }
        self.json(&["capacity", "--json"]);
        self.brigade(&["capacity", "--clear", "codex"]);
        let next = self.brigade(&["run", "astra", "next"]);
        if !next.status.success() {
            problems.push(format!("the next run on the account: {next:?}"));
        }
        // It records the outcome the run command waits for before it logs it.
        self.until_no_worker();
        self.check_events(problems);
        if !self.processes().is_empty() {
            problems.push(format!("still running: {:?}", self.processes()));
        }
        self.check_worktrees(problems);
    }

    /// Each run that ended is in the event log once, as it ended.
    fn check_events(&self, problems: &mut Vec<String>) {
        let log = fs::read_to_string(self.state().join("events.jsonl")).unwrap();
        let events: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap_or_default())
            .collect();
        if events.contains(&Value::Null) {
            problems.push(format!("events no one can read: {log}"));
        }
        for run in self.recorded_runs() {
            let logged: Vec<&Value> = events.iter().filter(|event| event["data"]["run"] == *run).collect();
            let Some((ended, _)) = self.outcome(&run) else {
                problems.push(format!("{run} never ended"));
                continue;
            };
            if logged.len() != 1 || logged[0]["data"]["state"] != ended {
                problems.push(format!("{run} ended {ended} and is logged as {logged:?}"));
            }
        }
    }

    /// Once every run is old enough to go, the only worktrees and branches
    /// left are the ones with an agent's work, and none of that is lost.
    fn check_worktrees(&self, problems: &mut Vec<String>) {
        let worktrees = self.state().join("worktrees/work");
        let has_work = |branch: &str| {
            let run = branch.rsplit('/').next().unwrap();
            worktrees.join(run).join("new.txt").exists() || !self.git(&["ls-tree", branch, "new.txt"]).is_empty()
        };
        let branches = || self.git(&["branch", "--list", "--format=%(refname:short)", "brigade/*"]);
        let worked = branches().lines().filter(|branch| has_work(branch)).count();
        for dir in self.run_dirs() {
            let long_ago = SystemTime::now() - 8 * DAY;
            fs::File::open(dir).unwrap().set_modified(long_ago).unwrap();
        }
        self.brigade(&["runs", "--prune"]);
        if !self.run_dirs().is_empty() {
            problems.push(format!("a prune left {:?}", self.run_dirs()));
        }
        let (left, empty): (Vec<String>, Vec<String>) = branches()
            .lines()
            .map(str::to_string)
            .partition(|branch| has_work(branch));
        if left.len() != worked {
            problems.push(format!("a prune took an agent's work: {left:?} are left of {worked}"));
        }
        if !empty.is_empty() {
            problems.push(format!("branches with nothing on them: {empty:?}"));
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        for (pid, _) in self.processes() {
            kill(pid);
        }
    }
}

/// Built by cargo as an example, next to the binary.
fn shim() -> PathBuf {
    let shim = Path::new(env!("CARGO_BIN_EXE_brigade")).with_file_name("examples/libcrash_shim.so");
    assert!(
        shim.exists(),
        "run `cargo build --example crash_shim`: `--test crash` alone doesn't build it"
    );
    shim
}

fn now() -> u64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.unwrap().as_secs()
}

fn kill(pid: i32) {
    // SAFETY: it only sends a signal, to a process this test started.
    let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
}

fn until(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "gave up waiting until {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
