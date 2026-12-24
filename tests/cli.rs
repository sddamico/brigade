//! Drives the brigade binary against fake claude, codex and agy CLIs that
//! record how they were called and print canned output.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::disallowed_methods,
    clippy::let_underscore_must_use,
    clippy::undocumented_unsafe_blocks,
    reason = "a test's fixtures and the processes it starts are its own, and it fails where brigade would have to cope"
)]

use brigade::accounts::{AccountState, Covers, Limit, Quota, Reset, Window};
use brigade::roster::Roster;
use brigade::run_id::RunId;
use brigade::time::{Clock, SystemClock};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[path = "cli/documents.rs"]
mod documents;

const SANDBOX_ENV: &[(&str, &str)] = &[
    // Match the zone of the fake harness reset times.
    ("TZ", "America/New_York"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_AUTHOR_NAME", "t"),
    ("GIT_AUTHOR_EMAIL", "t@example.com"),
    ("GIT_COMMITTER_NAME", "t"),
    ("GIT_COMMITTER_EMAIL", "t@example.com"),
];

/// The binary these tests drive: the one cargo just built, or the one
/// `BRIGADE_BINARY` names, as when a release's are checked.
fn brigade() -> String {
    std::env::var("BRIGADE_BINARY").unwrap_or_else(|_| env!("CARGO_BIN_EXE_brigade").into())
}

struct Sandbox {
    _dir: tempfile::TempDir,
    // Canonical, since macOS temp dirs sit behind the /var -> /private/var link.
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Sandbox {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("fake-cli");
        fs::write(&fake, include_str!("fixtures/fake-cli.sh")).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        for name in ["claude", "codex", "agy", "muse-code"] {
            std::os::unix::fs::symlink(&fake, bin.join(name)).unwrap();
        }
        fs::create_dir_all(root.join("work")).unwrap();
        Sandbox { _dir: dir, root }
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn work(&self) -> PathBuf {
        self.root().join("work").canonicalize().unwrap()
    }

    fn user_roster_file(&self) -> PathBuf {
        self.root().join("config/brigade/roster.toml")
    }

    fn user_roster(&self, text: &str) {
        let path = self.user_roster_file();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// The roster runs in the sandbox see.
    fn roster(&self) -> Roster {
        Roster::load(&self.user_roster_file()).unwrap()
    }

    fn process(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        let path = std::env::var_os("PATH").expect("tests need PATH");
        let path =
            std::env::join_paths(std::iter::once(self.root().join("bin")).chain(std::env::split_paths(&path))).unwrap();
        command
            .current_dir(self.work())
            .env_clear()
            .envs(SANDBOX_ENV.iter().copied())
            .env("PATH", path)
            .env("HOME", self.root())
            .env("XDG_CONFIG_HOME", self.root().join("config"))
            .env("XDG_STATE_HOME", self.root().join("state"))
            .env("FAKE_LOG", self.root().join("calls"))
            .env("FAKE_FIXTURES", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures"))
            .stdin(Stdio::null());
        command
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.process(&brigade());
        command.args(args);
        command
    }

    fn run_dir(&self, id: &str) -> PathBuf {
        self.root().join("state/brigade/runs").join(id)
    }

    fn brigade(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn brigade_with_stdin(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Err(error) = child.stdin.take().unwrap().write_all(stdin.as_bytes()) {
            // brigade may refuse its arguments and exit before it reads stdin.
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error}");
        }
        child.wait_with_output().unwrap()
    }

    fn call(&self, cli: &str, file: &str) -> String {
        fs::read_to_string(self.root().join("calls").join(cli).join(file)).unwrap()
    }

    fn args(&self, cli: &str) -> Vec<String> {
        self.call(cli, "args")
            .split("\n--\n")
            .filter(|a| !a.is_empty())
            .map(String::from)
            .collect()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn now() -> u64 {
    SystemClock.now()
}

fn is_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

fn eventually(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

fn await_pid(path: &Path) -> i32 {
    let mut pid = None;
    assert!(
        eventually(Duration::from_secs(10), || {
            pid = fs::read_to_string(path).ok().and_then(|text| text.trim().parse().ok());
            pid.is_some()
        }),
        "no pid in {}",
        path.display()
    );
    pid.unwrap()
}

impl Sandbox {
    fn harness_pid(&self, cli: &str) -> i32 {
        await_pid(&self.root().join("calls").join(cli).join("pid"))
    }

    /// Lets the runs of `cli` that `FAKE_HOLD` keeps working finish.
    fn release(&self, cli: &str) {
        let log = self.root().join("calls").join(cli);
        fs::create_dir_all(&log).unwrap();
        fs::write(log.join("released"), "").unwrap();
    }

    /// Has the next runs of `cli` under `FAKE_HOLD` wait for a release again.
    fn hold_again(&self, cli: &str) {
        fs::remove_file(self.root().join("calls").join(cli).join("released")).unwrap();
    }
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

#[test]
fn read_only_codex_run_prints_the_reply_and_how_to_continue() {
    let sandbox = Sandbox::new();
    let roster = Roster::built_in();
    let model = &roster.routes("sol")[0].model;
    let output = sandbox.brigade(&["run", "sol", "--effort", "high", "find", "the", "bug"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let out = stdout(&output);
    assert!(out.starts_with("codex reply\n"), "{out}");
    assert!(
        out.contains(&format!(
            "[brigade] sol ran in Codex on the codex account ({model}, effort high, read-only)"
        )),
        "{out}"
    );
    let work = sandbox.work();
    assert!(
        out.contains(&format!(
            "brigade run sol --account codex --resume codex-thread --cwd {} --effort high\n",
            work.display()
        )),
        "{out}"
    );

    let args = sandbox.args("codex");
    assert!(args.windows(2).any(|w| w == ["-s", "read-only"]), "{args:?}");
    assert!(args.windows(2).any(|w| w == ["-m", model]), "{args:?}");
    assert!(sandbox.call("codex", "stdin").ends_with("find the bug"));
    assert_eq!(sandbox.call("codex", "env").lines().next(), Some("1"));
    assert_eq!(sandbox.call("codex", "cwd").trim(), work.to_str().unwrap());
}

#[test]
fn write_run_on_a_resumed_claude_session_takes_the_task_from_stdin() {
    let sandbox = Sandbox::new();
    let output = sandbox.brigade_with_stdin(&["run", "opus", "--write", "--resume", "s-0"], "apply the fix\n");
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("--resume s-0 --cwd"));
    assert!(stdout(&output).contains(" --write\n"));

    let args = sandbox.args("claude");
    assert!(args.windows(2).any(|w| w == ["--resume", "s-0"]), "{args:?}");
    assert!(!args.contains(&"--disallowedTools".to_string()), "{args:?}");
    assert_eq!(sandbox.call("claude", "stdin"), "apply the fix");
}

#[test]
fn user_roster_agents_get_their_env_expanded() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
        [[account]]
        name = "local"

        [[account.agent]]
        name = "lab-claude"
        harness = "claude"
        model = "local"
        effort = "medium"
        description = "A local model"
        env = { ANTHROPIC_BASE_URL = "$LAB_SERVER" }
        "#,
    );

    let listed = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        listed.contains("lab-claude: A local model.\n  local account: Claude Code (local, effort medium, from "),
        "{listed}"
    );

    let unset = sandbox.brigade(&["run", "lab-claude", "hello"]);
    assert!(!unset.status.success());
    assert!(
        stderr(&unset).contains("`lab-claude` on the local account needs $LAB_SERVER, which isn't set"),
        "{}",
        stderr(&unset)
    );
    assert!(
        !sandbox.root().join("state/brigade/runs").exists(),
        "the run started before its variables were checked"
    );

    let output = sandbox
        .command(&["run", "lab-claude", "hello"])
        .env("LAB_SERVER", "http://box:8787")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(sandbox.call("claude", "env").lines().nth(1), Some("http://box:8787"));
}

#[test]
fn a_doubled_dollar_reaches_the_harness_as_one_literal_dollar() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
        [[account]]
        name = "local"
        harness = "claude"
        env = { ANTHROPIC_BASE_URL = "http://user:pa$$word@box:8787" }
        args = ["--tag=$$HOME"]

        [[account.agent]]
        name = "lab-claude"
        model = "local"
        description = "A local model"
        "#,
    );

    let output = sandbox.brigade(&["run", "lab-claude", "hello"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        sandbox.call("claude", "env").lines().nth(1),
        Some("http://user:pa$word@box:8787")
    );
    let args = sandbox.args("claude");
    assert!(args.contains(&"--tag=$HOME".to_string()), "{args:?}");
}

#[test]
fn a_model_the_call_names_reaches_the_harness_as_written() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "sol", "--json", "--model", "$MODEL", "hello"])
        .env("MODEL", "example-model-30b")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let view: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(view["run"]["model"], "$MODEL");
    let given_model = |sandbox: &Sandbox| sandbox.args("codex").windows(2).any(|w| w == ["-m", "$MODEL"]);
    assert!(given_model(&sandbox), "{:?}", sandbox.args("codex"));

    let mut server = sandbox.command(&[]);
    server.env("MODEL", "example-model-30b");
    let mut mcp = Mcp::start(server);
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "model": "$MODEL", "task": "go" }),
    );
    assert!(!failed, "{started}");
    assert_eq!(
        started["run"]["model"], "$MODEL",
        "the server's environment stays its own"
    );
    let run = started["run"]["id"].as_str().unwrap();
    assert!(sandbox.brigade(&["wait", run]).status.success());
    assert!(given_model(&sandbox), "{:?}", sandbox.args("codex"));
}

#[test]
fn a_blank_model_or_session_is_refused_on_the_call() {
    let sandbox = Sandbox::new();
    for blank in ["", " "] {
        let refused = sandbox.brigade(&["run", "sol", "--model", blank, "hello"]);
        assert_eq!(
            stderr(&refused),
            "brigade: --model is blank; leave it out to run the agent's own model\n"
        );
        let refused = sandbox.brigade(&["run", "neon", "--resume", blank, "hello"]);
        assert_eq!(
            stderr(&refused),
            "brigade: --resume is blank; leave it out to start a new session\n"
        );
    }
    assert_eq!(calls(&sandbox, "codex") + calls(&sandbox, "agy"), 0);
}

#[test]
fn detached_runs_report_running_until_they_finish() {
    let sandbox = Sandbox::new();
    let id = detach_with(&sandbox, &["neon", "research", "it"], &[("FAKE_HOLD", "1")]).id;
    sandbox.harness_pid("agy");

    let early = sandbox.brigade(&["wait", &id, "--timeout", "0"]);
    assert_eq!(early.status.code(), Some(3));
    assert!(stdout(&early).contains("is still running"), "{}", stdout(&early));

    sandbox.release("agy");
    let done = sandbox.brigade(&["wait", &id]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert!(stdout(&done).starts_with("agy reply\n"), "{}", stdout(&done));
    assert!(sandbox.args("agy")[0].starts_with("--print=This is a read-only run"));
}

#[test]
fn a_detached_run_a_full_account_holds_starts_out_waiting_with_what_holds_it() {
    let sandbox = Sandbox::new();
    sandbox
        .user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"helium\"]\nmax_runs = 1\n");
    let start = |agent: &str| {
        let output = sandbox
            .command(&["run", agent, "--detach", "--json", "go"])
            .env("FAKE_SLEEP", "30")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        json_of(&output)
    };
    let first = start("neon");
    assert_eq!(first["status"], "running", "{first}");
    assert!(first.get("waiting_for").is_none(), "{first}");
    sandbox.harness_pid("agy");

    let second = start("helium");
    assert_eq!(second["status"], "waiting", "{second}");
    let id = second["run"]["id"].as_str().unwrap();
    let waited = json_of(&sandbox.brigade(&["wait", id, "--timeout", "0", "--json"]));
    assert_eq!(second["waiting_for"], waited["waiting_for"], "as wait shows it");
    assert_eq!(second["waiting_for"]["state"], "full", "{second}");

    let text = stdout(&sandbox.brigade(&["run", "helium", "--detach", "go"]));
    let third = text.split(' ').nth(3).unwrap();
    assert!(
        text.starts_with(&format!(
            "[brigade] started run {third} (helium in Antigravity); it is waiting for the agy account, which is \
             already running as many as it takes (1). Wait for it with: "
        )),
        "{text}"
    );
    for run in [first["run"]["id"].as_str().unwrap(), id, third] {
        sandbox.brigade(&["cancel", run]);
    }
}

#[test]
fn a_detached_run_reports_waiting_on_a_limit_only_when_it_will_wait_it_out() {
    let sandbox = Sandbox::new();
    let limited = sandbox
        .command(&["run", "sonnet", "go"])
        .env("FAKE_LIMIT", "claude")
        .env("FAKE_RESETS_AT", (now() + 3600).to_string())
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4), "{}", stderr(&limited));
    let start = |wait: &[&str]| {
        let output = sandbox
            .command(&["run", "sonnet", "--no-fallback", "--detach", "--json"])
            .args(wait)
            .arg("go")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        json_of(&output)
    };

    let ends = start(&[]);
    assert_eq!(ends["status"], "running", "{ends}");
    assert!(ends.get("waiting_for").is_none(), "{ends}");
    let id = ends["run"]["id"].as_str().unwrap();
    assert_eq!(sandbox.brigade(&["wait", id]).status.code(), Some(4));

    let waits = start(&["--wait"]);
    assert_eq!(waits["status"], "waiting", "{waits}");
    assert_eq!(waits["waiting_for"]["state"], "limited", "{waits}");
    sandbox.brigade(&["cancel", waits["run"]["id"].as_str().unwrap()]);
}

#[test]
fn a_detached_run_whose_hold_cant_be_read_still_returns_its_id() {
    let sandbox = Sandbox::new();
    let state = sandbox.root().join("state/brigade/accounts/claude.json");
    fs::create_dir_all(state.parent().unwrap()).unwrap();
    fs::write(&state, "not json").unwrap();

    let output = sandbox.brigade(&["run", "sonnet", "--detach", "--json", "go"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let id = json_of(&output)["run"]["id"].as_str().unwrap().to_string();
    // Not `runs`: while the run waits, listing it reads the account's state
    // for its hold, and fails as every command that needs that state does.
    let waited = sandbox.brigade(&["wait", &id]);
    assert_eq!(waited.status.code(), Some(1), "{}", stderr(&waited));
    assert!(
        stderr(&waited).contains("can't read the claude account's state"),
        "the run it started ended on the state it couldn't read: {}",
        stderr(&waited)
    );
}

#[test]
fn a_failing_harness_reports_its_error_and_logs() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "astra", "go"])
        .env("FAKE_FAIL", "disk full")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(
        err.contains("[brigade] astra failed on the codex account: `codex` exited with code 1: "),
        "{err}"
    );
    assert!(err.contains("fake codex: disk full"), "{err}");
    assert!(err.contains("[brigade] logs: "), "{err}");
}

#[test]
fn a_failure_reason_that_isnt_all_utf8_is_still_reported() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "opus", "go"])
        .env("FAKE_FAIL", std::ffi::OsStr::from_bytes(b"disk \xff full"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains("fake claude: disk \u{fffd} full"), "{err}");
}

#[test]
fn a_usage_limit_is_its_own_outcome() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "sol", "--json", "go"])
        .env("FAKE_LIMIT", "codex")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    let value = json_of(&output);
    assert_eq!(value["status"], "limited");
    let error = value["error"].as_str().unwrap();
    assert!(error.starts_with("You’ve hit your usage limit."), "{error}");
    assert!(error.ends_with("try again at Nov 14th, 2030 7:50 AM."), "{error}");

    let json = sandbox
        .command(&["run", "neon", "--json", "go"])
        .env("FAKE_LIMIT", "agy")
        .output()
        .unwrap();
    assert_eq!(json.status.code(), Some(4));
    let value: serde_json::Value = serde_json::from_str(&stdout(&json)).unwrap();
    assert_eq!(value["status"], "limited");
    assert_eq!(value["error"], "Your AI credits balance is too low to continue.");
}

#[test]
fn a_limited_run_switches_to_its_fallback() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[fallbacks]\nsol = \"opus\"\n");

    let output = sandbox
        .command(&["run", "sol", "--json", "go"])
        .env("FAKE_LIMIT", "codex")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(view["message"], "claude reply", "{view}");
    assert_eq!(view["session"], "claude-session", "{view}");
    assert_eq!(ran_on(&view), ("opus", "claude"));
    assert_eq!(left_behind(&view), [("codex", "limited")]);
    assert_eq!(view["run"]["fell_back_from"][0]["agent"], "sol", "{view}");
    let args = sandbox.args("claude");
    assert!(args.windows(2).any(|pair| pair == ["--model", "opus"]), "{args:?}");

    let started = detach_with(&sandbox, &["sol", "go"], &[("FAKE_LIMIT", "codex")]);
    let waited = json_of(&sandbox.brigade(&["wait", &started.id, "--json"]));
    assert_eq!(ran_on(&waited), ("opus", "claude"));

    let both = sandbox
        .command(&["run", "sol", "--json", "go"])
        .env("FAKE_LIMIT", "codex claude")
        .output()
        .unwrap();
    assert_eq!(both.status.code(), Some(4));
    let view = json_of(&both);
    assert_eq!(ran_on(&view), ("opus", "claude"));
    assert_eq!(view["ran"], true, "{view}");
    assert_eq!(
        left_behind(&view),
        [("codex", "limited")],
        "the run ended on the route it last ran on, so it didn't leave that one behind"
    );
}

#[test]
fn a_run_whose_routes_are_only_full_waits_rather_than_falling_back() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"codex\"\nharness = \"codex\"\nagents = [\"sol\", \"astra\"]\nmax_runs = 1\n\n\
         [fallbacks]\nsol = \"opus\"\n",
    );
    let filler = detach_with(&sandbox, &["astra", "go"], &[("FAKE_HOLD", "1")]).id;
    sandbox.harness_pid("codex");

    let run = detach(&sandbox, &["sol", "go"]).id;
    let view = view_once(&sandbox, &run, |view| view["status"] == "waiting");
    assert_eq!(view["waiting_for"]["account"], "codex", "{view}");
    assert_eq!(view["waiting_for"]["state"], "full", "{view}");

    sandbox.release("codex");
    assert!(sandbox.brigade(&["wait", &filler]).status.success());
    let done = sandbox.brigade(&["wait", &run]);
    assert!(stdout(&done).starts_with("codex reply\n"), "{}", stderr(&done));
    assert_eq!(
        calls(&sandbox, "claude"),
        0,
        "no limit, so nothing went to sol's fallback"
    );
}

#[test]
fn a_run_with_a_full_route_and_a_limited_one_waits_for_the_slot_rather_than_falling_back() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\nmax_runs = 1\n\n\
         [fallbacks]\nopus = \"sol\"\n",
    );
    let limited = sandbox
        .command(&["run", "sonnet", "go"])
        .env("FAKE_LIMIT", "claude")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4), "{}", stderr(&limited));
    let filler = detach_with(&sandbox, &["neon", "go"], &[("FAKE_HOLD", "1")]).id;
    sandbox.harness_pid("agy");

    // opus's route on claude is limited, and its route on agy only full.
    let run = detach(&sandbox, &["opus", "go"]).id;
    let view = view_once(&sandbox, &run, |view| view["status"] == "waiting");
    assert_eq!(view["waiting_for"]["account"], "agy", "{view}");
    assert_eq!(view["waiting_for"]["state"], "full", "{view}");

    sandbox.release("agy");
    assert!(sandbox.brigade(&["wait", &filler]).status.success());
    let done = sandbox.brigade(&["wait", &run]);
    assert!(stdout(&done).starts_with("agy reply\n"), "{}", stderr(&done));
    assert_eq!(
        calls(&sandbox, "codex"),
        0,
        "one of opus's own routes wasn't limited, so nothing went to its fallback"
    );
}

#[test]
fn a_run_waiting_for_a_slot_falls_back_once_its_route_is_limited() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"codex\"\nharness = \"codex\"\nagents = [\"sol\", \"astra\"]\nmax_runs = 1\n\n\
         [fallbacks]\nsol = \"opus\"\n",
    );
    // The run holding codex's one slot ends on a usage limit.
    detach_with(
        &sandbox,
        &["astra", "go"],
        &[("FAKE_HOLD", "1"), ("FAKE_LIMIT", "codex")],
    );
    sandbox.harness_pid("codex");

    let run = detach(&sandbox, &["sol", "go"]).id;
    view_once(&sandbox, &run, |view| view["waiting_for"]["state"] == "full");
    sandbox.release("codex");
    let done = sandbox.brigade(&["wait", &run, "--json"]);
    let view = json_of(&done);
    assert_eq!(view["message"], "claude reply", "{view}");
    assert_eq!(left_behind(&view), [("codex", "limited")], "{view}");
    assert_eq!(view["run"]["waited"]["on"], "slot", "{view}");
    assert_eq!(calls(&sandbox, "codex"), 1, "sol never ran on codex");
}

#[test]
fn a_run_waiting_for_a_slot_falls_back_once_the_roster_turns_its_agent_off() {
    let sandbox = Sandbox::new();
    let roster = "[[account]]\nname = \"codex\"\nharness = \"codex\"\nagents = [\"sol\", \"astra\"]\nmax_runs = 1\n";
    sandbox.user_roster(roster);
    detach_with(&sandbox, &["astra", "go"], &[("FAKE_HOLD", "1")]);
    sandbox.harness_pid("codex");

    let run = detach(&sandbox, &["--fallback", "opus", "sol", "go"]).id;
    view_once(&sandbox, &run, |view| view["waiting_for"]["state"] == "full");
    sandbox.user_roster(&format!("{roster}disabled_agents = [\"sol\"]\n"));
    let view = json_of(&sandbox.brigade(&["wait", &run, "--json"]));
    assert_eq!(view["message"], "claude reply", "{view}");
    assert_eq!(left_behind(&view), [("codex", "turned_off")], "{view}");
    let file = sandbox.user_roster_file();
    assert_eq!(view["run"]["fell_back_from"][0]["key"], "disabled_agents", "{view}");
    assert_eq!(
        view["run"]["fell_back_from"][0]["file"],
        file.to_str().unwrap(),
        "{view}"
    );
    assert_eq!(calls(&sandbox, "codex"), 1, "sol never ran on codex");
}

#[test]
fn a_run_falls_back_to_one_agent_and_no_further() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[fallbacks]\nsol = \"opus\"\nopus = \"neon\"\n");

    let output = sandbox
        .command(&["run", "sol", "--json", "go"])
        .env("FAKE_LIMIT", "codex claude")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(left_behind(&view), [("codex", "limited")]);
    assert_eq!(ran_on(&view), ("opus", "claude"));
    assert_eq!(calls(&sandbox, "agy"), 0, "opus's fallback, neon, isn't sol's");

    let opus = sandbox
        .command(&["run", "opus", "go"])
        .env("FAKE_LIMIT", "claude")
        .output()
        .unwrap();
    assert!(
        stdout(&opus).starts_with("agy reply\n"),
        "opus's own runs fall back to neon: {}",
        stderr(&opus)
    );
}

#[test]
fn an_asked_effort_runs_only_on_the_routes_that_take_it() {
    let sandbox = Sandbox::new();
    // The catalog's opus takes low to high in agy, and max in Claude Code.
    sandbox.user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n");

    let max = sandbox
        .command(&["run", "opus", "--effort", "max", "go"])
        .env("FAKE_LIMIT", "claude")
        .output()
        .unwrap();
    assert_eq!(
        max.status.code(),
        Some(4),
        "the agy route doesn't take max, so the run has nowhere else to go: {}",
        stderr(&max)
    );
    assert_eq!(calls(&sandbox, "agy"), 0);

    let high = sandbox
        .command(&["run", "opus", "--effort", "high", "go"])
        .env("FAKE_LIMIT", "claude")
        .output()
        .unwrap();
    assert!(high.status.success(), "{}", stderr(&high));
    assert!(stdout(&high).starts_with("agy reply\n"), "{}", stdout(&high));
    let args = sandbox.args("agy");
    assert!(args.windows(2).any(|pair| pair == ["--effort", "high"]), "{args:?}");

    let ultra = sandbox.brigade(&["run", "opus", "--effort", "ultra", "go"]);
    assert!(
        stderr(&ultra).contains(
            "brigade: opus takes effort low, medium, high, xhigh, max in Claude Code on the claude account, and \
             effort low, medium, high in Antigravity on the agy account"
        ),
        "{}",
        stderr(&ultra)
    );
}

#[test]
fn a_call_can_pick_or_refuse_the_fallback() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[fallbacks]\nsol = \"opus\"\n");

    let refused = sandbox
        .command(&["run", "sol", "--no-fallback", "go"])
        .env("FAKE_LIMIT", "codex")
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(4));

    let picked = sandbox
        .command(&["run", "sol", "--fallback", "neon", "--json", "go"])
        .env("FAKE_LIMIT", "codex")
        .output()
        .unwrap();
    assert!(picked.status.success(), "{}", stderr(&picked));
    let view = json_of(&picked);
    assert_eq!(view["message"], "agy reply", "{view}");
    assert_eq!(ran_on(&view), ("neon", "agy"));

    let resumed = sandbox
        .command(&["run", "sol", "--resume", "codex-thread", "go"])
        .env("FAKE_LIMIT", "codex")
        .output()
        .unwrap();
    assert_eq!(
        resumed.status.code(),
        Some(4),
        "a resumed session can't move to another agent"
    );
}

impl Sandbox {
    fn git_in(&self, dir: &Path, args: &[&str]) -> String {
        let output = self.process("git").args(args).current_dir(dir).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", stderr(&output));
        stdout(&output)
    }

    /// Makes the sandbox's work dir a repo with one commit and a `pkg/` subdirectory.
    fn repo(&self) -> PathBuf {
        let work = self.work();
        self.git_in(&work, &["init", "-q", "-b", "main"]);
        fs::create_dir_all(work.join("pkg")).unwrap();
        fs::write(work.join("pkg/inner.txt"), "v1\n").unwrap();
        self.git_in(&work, &["add", "-A"]);
        self.git_in(&work, &["commit", "-q", "-m", "start"]);
        work
    }
}

#[test]
fn a_write_run_in_a_worktree_commits_its_changes_on_its_branch() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = sandbox
        .command(&["run", "helium", "--write", "--worktree", "--json", "build", "it"])
        .current_dir(work.join("pkg"))
        .env("FAKE_WRITE", "made.txt")
        .output()
        .unwrap();
    let started = run_from_json(&started);
    let StartedWorktree { path: worktree, branch } = started.worktree.unwrap();
    let output = sandbox.brigade(&["wait", &started.id]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);

    // It ran in the same subdirectory of the worktree that it was started from.
    let cwd = PathBuf::from(sandbox.call("agy", "cwd").trim());
    assert_eq!(cwd, worktree.join("pkg"));
    assert!(worktree.starts_with(sandbox.root().join("state/brigade/worktrees/work")));

    assert_eq!(branch, format!("brigade/{}", started.id));
    assert_eq!(sandbox.git_in(&worktree, &["branch", "--show-current"]).trim(), branch);
    assert!(
        out.contains(&format!("on branch {branch}, in worktree {}", worktree.display())),
        "{out}"
    );
    assert!(out.contains("[brigade] its changes are committed as "), "{out}");
    assert_eq!(
        sandbox
            .git_in(&work, &["log", "--format=%s%n%b", &format!("main..{branch}")])
            .trim(),
        format!("build it\nbrigade run {}: helium on the agy account", started.id)
    );
    assert!(sandbox.git_in(&worktree, &["status", "--porcelain"]).is_empty());
    assert!(!work.join("pkg/made.txt").exists(), "the main checkout was changed");
    assert!(!sandbox.args("agy").contains(&"--settings".to_string()));

    // A follow-up in the worktree still names it.
    let resume_line = out
        .lines()
        .find(|l| l.starts_with("[brigade] continue it with: "))
        .unwrap();
    let mut words: Vec<String> = resume_line
        .trim_start_matches("[brigade] continue it with: brigade ")
        .split(' ')
        .map(String::from)
        .collect();
    words.push("more".into());
    let args: Vec<&str> = words.iter().map(String::as_str).collect();
    let followup = sandbox.command(&args).env("FAKE_WRITE", "more.txt").output().unwrap();
    assert!(followup.status.success(), "{}", stderr(&followup));
    assert!(
        stdout(&followup).contains(&format!("on branch {branch}, in worktree {}", worktree.display())),
        "{}",
        stdout(&followup)
    );
}

#[test]
fn a_worktree_needs_a_write_run_and_a_commit_to_start_from() {
    let sandbox = Sandbox::new();
    let read_only = sandbox.brigade(&["run", "neon", "--worktree", "look"]);
    assert_eq!(read_only.status.code(), Some(1));
    assert!(
        stderr(&read_only).contains("brigade: --worktree needs --write"),
        "{}",
        stderr(&read_only)
    );

    sandbox.git_in(&sandbox.work(), &["init", "-q", "-b", "main"]);
    let empty = sandbox.brigade(&["run", "neon", "--write", "--worktree", "go"]);
    assert!(
        stderr(&empty).contains("--worktree needs a commit to branch from"),
        "{}",
        stderr(&empty)
    );
    let runs = sandbox.root().join("state/brigade/runs");
    assert_eq!(
        fs::read_dir(&runs).map(|d| d.count()).unwrap_or(0),
        0,
        "a refused run left a run dir"
    );
}

#[test]
fn a_failed_worktree_run_cleans_up_only_when_it_changed_nothing() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let failed = sandbox
        .command(&["run", "sol", "--write", "--worktree", "go"])
        .env("FAKE_FAIL", "boom")
        .output()
        .unwrap();
    assert!(
        stderr(&failed).contains("it left no changes, so its worktree and branch brigade/sol-"),
        "{}",
        stderr(&failed)
    );
    assert!(
        !sandbox
            .git_in(&work, &["branch", "--list", "brigade/*"])
            .contains("brigade/")
    );

    let messy = sandbox
        .command(&["run", "sol", "--write", "--worktree", "go"])
        .env("FAKE_FAIL", "boom")
        .env("FAKE_WRITE", "half.txt")
        .output()
        .unwrap();
    assert!(stderr(&messy).contains("is still there"), "{}", stderr(&messy));
    assert!(
        sandbox
            .git_in(&work, &["branch", "--list", "brigade/*"])
            .contains("brigade/sol-")
    );
}

#[test]
fn new_files_are_kept_and_committed_where_git_is_set_to_hide_them() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    sandbox.git_in(&work, &["config", "status.showUntrackedFiles", "no"]);
    let run = |fails: bool| {
        let mut command = sandbox.command(&["run", "sol", "--write", "--worktree", "go"]);
        command.env("FAKE_WRITE", "made.txt");
        if fails {
            command.env("FAKE_FAIL", "boom");
        }
        command.output().unwrap()
    };
    let failed = run(true);
    assert!(stderr(&failed).contains("is still there"), "{}", stderr(&failed));
    let done = run(false);
    assert!(
        stdout(&done).contains("[brigade] its changes are committed as "),
        "{}",
        stdout(&done)
    );
}

#[test]
fn a_worktree_run_notes_uncommitted_changes_it_left_out() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    fs::write(work.join("pkg/inner.txt"), "v2 in progress\n").unwrap();
    let output = sandbox.brigade(&["run", "opus", "--write", "--worktree", "go"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("note: the worktree started from HEAD, so uncommitted changes in"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn the_uncommitted_changes_note_names_the_checkout_the_run_branched_from() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let linked = sandbox.root().join("linked");
    sandbox.git_in(
        &work,
        &["worktree", "add", "-q", "-b", "feature", linked.to_str().unwrap()],
    );
    fs::write(linked.join("pkg/inner.txt"), "v2 in progress\n").unwrap();
    let output = sandbox
        .command(&["run", "opus", "--write", "--worktree", "go"])
        .current_dir(&linked)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains(&format!(
            "note: the worktree started from HEAD, so uncommitted changes in {} aren't in it\n",
            linked.display()
        )),
        "{}",
        stdout(&output)
    );
}

#[test]
fn runs_refuse_to_nest_past_the_depth_cap() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "sol", "x"])
        .env("BRIGADE_DEPTH", "2")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("runs nest at most 2 deep; do the task yourself"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn an_mcp_server_given_only_the_passed_variables_still_refuses_a_run_at_the_depth_cap() {
    let sandbox = Sandbox::new();
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../plugin/.codex-plugin/plugin.json")).unwrap();
    let passed = &manifest["mcpServers"]["brigade"]["env_vars"];
    let mut worker = sandbox.command(&[]);
    worker.env("BRIGADE_DEPTH", "2");
    // Codex starts an MCP server with HOME, PATH and the variables the plugin
    // names, from the environment of the run that started Codex.
    let mut server = Command::new(brigade());
    server.current_dir(sandbox.work()).env_clear();
    for (name, value) in worker.get_envs() {
        let name = name.to_str().unwrap();
        let passes = ["HOME", "PATH"].contains(&name)
            || name.starts_with("FAKE_")
            || passed.as_array().unwrap().iter().any(|p| p == name);
        if let (true, Some(value)) = (passes, value) {
            server.env(name, value);
        }
    }

    let mut mcp = Mcp::start(server);
    let (refused, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "nested" }),
    );
    assert!(failed, "a depth-2 worker's server started a run: {refused}");
    assert_eq!(refused["error"]["kind"], "too_deep", "{refused}");
}

#[test]
fn a_catalog_agent_no_account_offers_is_refused_with_how_to_offer_it() {
    let sandbox = Sandbox::new();
    let refused = sandbox.brigade(&["run", "haiku", "x"]);
    assert_eq!(
        stderr(&refused),
        "brigade: no account offers `haiku`; the catalog has it for claude, so declare an account in your roster \
         with `harness = \"claude\"` and `agents = [\"haiku\"]`\n"
    );
    let fallback = stderr(&sandbox.brigade(&["run", "sol", "--fallback", "haiku", "x"]));
    assert!(
        fallback.contains("sol can't fall back to `haiku`, which isn't offered by any account; the catalog has it"),
        "{fallback}"
    );
    assert_eq!(calls(&sandbox, "codex"), 0);
}

#[test]
fn what_the_roster_turned_off_is_refused_as_turned_off_and_where() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "agy"
disabled_agents = ["carbon", "helium"]

[[account]]
name = "work"
harness = "agy"
agents = ["helium"]

[[account]]
name = "local"
enabled = false
[[account.agent]]
name = "mine"
harness = "claude"
model = "example-model-30b"
description = "A test agent"
"#,
    );
    let file = sandbox.user_roster_file();
    let file = file.display();
    let refused = |args: &[&str]| stderr(&sandbox.brigade(args));
    assert_eq!(
        refused(&["run", "carbon", "x"]),
        format!("brigade: agent `carbon` is turned off by `disabled_agents` on account `agy` in {file}\n")
    );
    assert_eq!(
        refused(&["run", "sol", "--fallback", "carbon", "x"]),
        format!(
            "brigade: sol can't fall back to `carbon`, which is turned off by `disabled_agents` on account `agy` in {file}\n"
        )
    );
    assert_eq!(
        refused(&["run", "mine", "x"]),
        format!("brigade: agent `mine` is turned off by `enabled = false` on account `local` in {file}\n")
    );
    assert_eq!(
        refused(&["run", "neon", "--account", "local", "x"]),
        format!("brigade: account `local` is turned off by `enabled = false` in {file}\n")
    );
    assert_eq!(
        refused(&["capacity", "--clear", "local"]),
        format!("brigade: account `local` is turned off by `enabled = false` in {file}\n")
    );
    assert_eq!(
        refused(&["run", "helium", "--account", "agy", "x"]),
        format!(
            "brigade: helium is turned off by `disabled_agents` on account `agy` in {file}; the work account offers \
             it\n"
        )
    );
    assert_eq!(calls(&sandbox, "agy") + calls(&sandbox, "codex"), 0);
}

#[test]
fn turning_off_an_agent_an_account_doesnt_offer_is_a_warning_each_command_shows_once() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[[account]]\nname = \"agy\"\ndisabled_agents = [\"carbon\", \"argon\"]\n");
    let file = sandbox.user_roster_file().display().to_string();
    let warning = format!(
        "{file}: account `agy` has `argon` in `disabled_agents`, but doesn't offer it, so that turns nothing off; \
         try one of: neon, helium, carbon"
    );
    let ran = sandbox.brigade(&["run", "neon", "go"]);
    assert!(ran.status.success(), "the roster loads: {}", stderr(&ran));
    assert_eq!(stderr(&ran), format!("brigade: warning: {warning}\n"));
    let agents = sandbox.brigade(&["agents", "--json"]);
    assert_eq!(stderr(&agents), format!("brigade: warning: {warning}\n"));
    assert_eq!(
        json_of(&agents)["roster_warnings"],
        serde_json::json!([{ "kind": "turns_off_what_it_doesnt_offer", "message": warning }])
    );
    let refused = stderr(&sandbox.brigade(&["run", "carbon", "go"]));
    assert!(
        refused.ends_with(&format!(
            "agent `carbon` is turned off by `disabled_agents` on account `agy` in {file}\n"
        )),
        "the rest of the list still turns agents off: {refused}"
    );

    let mut mcp = Mcp::start(sandbox.command(&[]));
    for tool in ["agents", "capacity"] {
        let (report, failed) = mcp.call(tool, serde_json::json!({}));
        assert!(!failed, "{report}");
        assert_eq!(
            report["roster_warnings"][0]["message"],
            warning.as_str(),
            "the {tool} tool"
        );
    }
}

#[test]
fn unknown_agents_and_unsupported_efforts_are_rejected() {
    let sandbox = Sandbox::new();
    let unknown = stderr(&sandbox.brigade(&["run", "gpt", "x"]));
    let names = Roster::built_in().names().join(", ");
    assert!(
        unknown.contains(&format!("no agent `gpt` in the roster; try one of: {names}")),
        "{unknown}"
    );
    let effort = stderr(&sandbox.brigade(&["run", "neon", "--effort", "ultra", "x"]));
    assert!(
        effort.contains("neon takes effort low, medium, high, xhigh in Antigravity"),
        "{effort}"
    );
}

#[test]
fn an_agent_whose_efforts_are_empty_refuses_every_effort_and_runs_without_one() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "local"
harness = "claude"
[[account.agent]]
name = "lab"
model = "example-model-30b"
description = "The local model"
efforts = []
"#,
    );
    let refused = sandbox.brigade(&["run", "lab", "--effort", "high", "x"]);
    assert!(!refused.status.success());
    assert_eq!(stderr(&refused), "brigade: lab takes no effort levels in Claude Code\n");
    assert_eq!(calls(&sandbox, "claude"), 0);

    let ran = sandbox.brigade(&["run", "lab", "x"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    assert!(!sandbox.args("claude").contains(&"--effort".to_string()));
}

#[test]
fn a_refused_run_doesnt_wait_for_its_task() {
    let sandbox = Sandbox::new();
    let mut refused = sandbox
        .command(&["run", "gpt"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Held open: the task would only end when this closes.
    let stdin = refused.stdin.take().unwrap();
    assert!(
        eventually(Duration::from_secs(10), || refused.try_wait().unwrap().is_some()),
        "the refusal waited for the task on stdin"
    );
    drop(stdin);
    let output = refused.wait_with_output().unwrap();
    assert!(
        stderr(&output).contains("no agent `gpt` in the roster"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn cancel_stops_the_harness_and_records_why() {
    let sandbox = Sandbox::new();
    let id = detach_with(&sandbox, &["neon", "--write", "long", "job"], &[("FAKE_SLEEP", "30")]).id;
    let harness = sandbox.harness_pid("agy");
    assert!(is_alive(harness));

    let cancelled = sandbox.brigade(&["cancel", &id]);
    assert!(cancelled.status.success(), "{}", stderr(&cancelled));
    assert!(
        stderr(&cancelled).contains("was cancelled with `brigade cancel`"),
        "{}",
        stderr(&cancelled)
    );
    assert!(!is_alive(harness), "the harness outlived its cancel");

    let waited = sandbox.brigade(&["wait", &id]);
    assert_eq!(waited.status.code(), Some(1));
    assert!(stderr(&waited).contains("was cancelled"), "{}", stderr(&waited));
}

#[test]
fn cancel_reaches_commands_the_harness_started_in_their_own_session() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["astra", "job"],
        &[("FAKE_SLEEP", "30"), ("FAKE_DETACHED_CHILD", "1")],
    )
    .id;
    let detached = await_pid(&sandbox.root().join("calls/codex/detached-child"));
    assert!(is_alive(detached));

    assert!(sandbox.brigade(&["cancel", &id]).status.success());
    assert!(
        eventually(Duration::from_secs(5), || !is_alive(detached)),
        "a command in its own session outlived the cancel"
    );
}

#[test]
fn a_run_nobody_waits_on_says_its_lease_lapsed_as_data() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["sol", "long", "job"],
        &[("FAKE_SLEEP", "30"), ("BRIGADE_LEASE_SECS", "1")],
    )
    .id;
    let harness = sandbox.harness_pid("codex");
    assert!(
        eventually(Duration::from_secs(5), || !is_alive(harness)),
        "the harness outlived its lease"
    );
    let view = json_of(&sandbox.brigade(&["wait", &id, "--json"]));
    assert_eq!(view["status"], "cancelled", "{view}");
    assert_eq!(
        view["reason"],
        serde_json::json!({ "kind": "lease_lapsed", "secs": 1 }),
        "{view}"
    );
    let waited = sandbox.brigade(&["wait", &id]);
    assert!(
        stderr(&waited).contains("was cancelled because nobody waited on it for 1s"),
        "{}",
        stderr(&waited)
    );
}

#[test]
fn waiting_on_a_run_keeps_its_lease() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["sol", "job"],
        &[("FAKE_SLEEP", "3"), ("BRIGADE_LEASE_SECS", "1")],
    )
    .id;
    let done = sandbox
        .command(&["wait", &id])
        .env("BRIGADE_LEASE_SECS", "1")
        .output()
        .unwrap();
    assert!(done.status.success(), "{}", stderr(&done));
    assert!(stdout(&done).starts_with("codex reply\n"));
}

#[test]
fn ctrl_c_on_a_foreground_run_cancels_it() {
    let sandbox = Sandbox::new();
    let child = sandbox
        .command(&["run", "opus", "job"])
        .env("FAKE_SLEEP", "30")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let harness = sandbox.harness_pid("claude");
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130));
    assert!(
        stderr(&output).contains("was cancelled because brigade was interrupted (SIGINT)"),
        "{}",
        stderr(&output)
    );
    assert!(!is_alive(harness), "the harness outlived Ctrl-C");
}

#[test]
fn ctrl_c_while_a_run_starts_cancels_it_once_it_has() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    // A git that's slow to add the worktree, and says when it starts to.
    let real_git = Command::new("sh").args(["-c", "command -v git"]).output().unwrap();
    let real_git = String::from_utf8(real_git.stdout).unwrap();
    let adding = sandbox.root().join("adding");
    let git = sandbox.root().join("bin/git");
    fs::write(
        &git,
        format!(
            "#!/bin/sh\nif [ \"$3\" = worktree ]; then touch '{}'; sleep 2; fi\nexec {} \"$@\"\n",
            adding.display(),
            real_git.trim()
        ),
    )
    .unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();

    let child = sandbox
        .command(&["run", "sol", "--write", "--worktree", "job"])
        .env("FAKE_SLEEP", "30")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(eventually(Duration::from_secs(10), || adding.exists()));
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130), "{}", stderr(&output));
    let rows = run_rows(&sandbox);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["state"], "cancelled", "{rows:?}");
}

#[test]
fn the_call_can_choose_the_model_and_otherwise_leaves_effort_to_the_harness() {
    let sandbox = Sandbox::new();
    let output = sandbox.brigade(&["run", "sol", "--model", "example-model", "go"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        out.contains("(example-model, the harness's default effort, read-only)"),
        "{out}"
    );
    assert!(out.contains(" --model example-model\n"), "{out}");
    let args = sandbox.args("codex");
    assert!(args.windows(2).any(|w| w == ["-m", "example-model"]), "{args:?}");
    assert!(
        !args.iter().any(|a| a.starts_with("model_reasoning_effort")),
        "{args:?}"
    );
}

#[test]
fn an_agy_model_id_with_an_effort_suffix_runs_at_that_effort() {
    let sandbox = Sandbox::new();
    let model = sandbox.roster().routes("helium")[0].model.clone();
    let low = format!("{model}-low");
    let output = sandbox.brigade(&["run", "helium", "--model", &low, "go"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains(&format!("({low}, effort low, read-only)")), "{out}");
    let args = sandbox.args("agy");
    assert!(args.windows(2).any(|w| w == ["--model", low.as_str()]), "{args:?}");
    assert!(!args.contains(&"--effort".to_string()), "the id picks it: {args:?}");
}

#[test]
fn a_waiter_whose_caller_was_killed_stops_holding_the_run() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["neon", "job"],
        &[("FAKE_SLEEP", "30"), ("BRIGADE_LEASE_SECS", "2")],
    )
    .id;
    let harness = sandbox.harness_pid("agy");
    let lease = sandbox.run_dir(&id).join("lease");
    let renewed_at = || fs::read_to_string(&lease).ok()?.trim().parse::<u64>().ok();
    let detached_at = renewed_at().unwrap();

    // A stand-in for a forwarder's shell: it waits on the run, then is killed
    // outright, leaving its `brigade wait` orphaned.
    let waiter_pid = sandbox.root().join("waiter.pid");
    let mut caller = sandbox
        .process("sh")
        .arg("-c")
        .arg(r#""$BRIGADE" wait "$RUN" > /dev/null 2>&1 & echo $! > "$WAITER_PID"; wait"#)
        .env("BRIGADE", brigade())
        .env("RUN", &id)
        .env("WAITER_PID", &waiter_pid)
        .spawn()
        .unwrap();
    let waiter = await_pid(&waiter_pid);
    let held_lease = eventually(Duration::from_secs(5), || {
        renewed_at().is_some_and(|renewed| renewed > detached_at)
    });
    caller.kill().unwrap();
    caller.wait().unwrap();
    assert!(held_lease, "the waiter never renewed the lease");

    assert!(
        eventually(Duration::from_secs(5), || !is_alive(waiter)),
        "the orphaned waiter kept going"
    );
    assert!(
        eventually(Duration::from_secs(5), || !is_alive(harness)),
        "the run outlived its killed caller"
    );
}

#[test]
fn an_agent_that_commits_its_own_work_still_counts_as_changing_something() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["neon", "--write", "--worktree", "go"],
        &[("FAKE_COMMIT", "self.txt")],
    );
    let output = sandbox.brigade(&["wait", &started.id]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("[brigade] its changes are committed as "), "{out}");
    assert!(!out.contains("changed nothing"), "{out}");
    let branch = started.worktree.unwrap().branch;
    assert_eq!(
        sandbox
            .git_in(&work, &["log", "--format=%s", &format!("main..{branch}")])
            .trim(),
        "agent's own commit"
    );
}

#[test]
fn a_worktree_agent_is_told_to_leave_the_checkout_alone_and_caught_when_it_doesnt() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let output = sandbox
        .command(&["run", "sol", "--write", "--worktree", "go"])
        .env("FAKE_ESCAPE", &work)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let brief = sandbox.call("codex", "stdin");
    assert!(
        brief.starts_with("You're working in a git worktree made for this task, at "),
        "{brief}"
    );
    assert!(
        brief.contains(&format!("{} is the user's own checkout", work.display())),
        "{brief}"
    );
    let out = stdout(&output);
    assert!(
        out.contains(&format!(
            "[brigade] warning: the user's checkout {} changed during the run: it's on branch escaped now, not branch main. Unless the user did that, the agent worked there",
            work.display()
        )),
        "{out}"
    );

    let clean = sandbox.brigade(&["run", "sol", "--write", "--worktree", "go"]);
    assert!(!stdout(&clean).contains("warning"), "{}", stdout(&clean));
}

#[test]
fn a_checkout_that_switched_branch_is_reported_with_both_branches() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let output = sandbox
        .command(&["run", "sol", "--write", "--worktree", "--json", "go"])
        .env("FAKE_ESCAPE", &work)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(
        view["checkout_changed"],
        serde_json::json!({ "kind": "branch", "was": "main", "now": "escaped" }),
        "{view}"
    );
}

#[test]
fn work_committed_on_the_agents_own_branch_lands_on_the_runs_branch() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["neon", "--write", "--worktree", "go"],
        &[("FAKE_BRANCH", "own"), ("FAKE_COMMIT", "self.txt")],
    );
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    let output = sandbox.brigade(&["wait", &started.id]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(branch.starts_with("brigade/neon-"), "{out}");
    assert_eq!(
        sandbox
            .git_in(&work, &["log", "--format=%s", &format!("main..{branch}")])
            .trim(),
        "agent's own commit"
    );
    assert!(
        out.contains(&format!(
            "[brigade] the agent also made branch own; anything it committed there is on {branch} too, so delete it \
             once {branch} is merged\n"
        )),
        "{out}"
    );
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);
}

#[test]
fn an_agent_that_renames_its_branch_still_leaves_its_work_on_the_runs_branch() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["neon", "--write", "--worktree", "go"],
        &[("FAKE_RENAME_BRANCH", "own"), ("FAKE_WRITE", "made.txt")],
    );
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    let output = sandbox.brigade(&["wait", &started.id]);
    let out = stdout(&output);
    assert!(out.contains("[brigade] its changes are committed as "), "{out}");
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);
    assert!(
        sandbox
            .git_in(&work, &["show", "--name-only", "--format=", &branch])
            .contains("made.txt")
    );
}

/// A worktree run whose agent switched to branch `own` and committed nothing,
/// with its reply.
fn switched_branch_and_committed_nothing(sandbox: &Sandbox) -> (String, StartedWorktree) {
    let started = detach_with(
        sandbox,
        &["neon", "--write", "--worktree", "go"],
        &[("FAKE_BRANCH", "own")],
    );
    let output = sandbox.brigade(&["wait", &started.id]);
    assert!(output.status.success(), "{}", stderr(&output));
    (stdout(&output), started.worktree.unwrap())
}

#[test]
fn an_agent_that_switches_branch_and_commits_nothing_is_put_back_on_the_runs_branch() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let (out, StartedWorktree { branch, path }) = switched_branch_and_committed_nothing(&sandbox);
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);
    assert!(
        out.contains(&format!(
            "[brigade] it changed nothing; its worktree {} is on branch {branch}\n\
             [brigade] the agent also made branch own, with nothing committed on it; delete it if it isn't needed\n",
            path.display()
        )),
        "{out}"
    );
}

#[test]
fn a_follow_up_after_a_branch_switch_commits_on_the_runs_branch() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let (_, StartedWorktree { branch, path }) = switched_branch_and_committed_nothing(&sandbox);
    let follow_up = sandbox
        .command(&["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "more"])
        .env("FAKE_WRITE", "more.txt")
        .output()
        .unwrap();
    assert!(follow_up.status.success(), "{}", stderr(&follow_up));
    assert!(
        stdout(&follow_up).contains(&format!("on branch {branch}, in worktree {}", path.display())),
        "{}",
        stdout(&follow_up)
    );
    assert_eq!(
        sandbox
            .git_in(&work, &["log", "--format=%s", &format!("main..{branch}")])
            .trim(),
        "more"
    );
    assert!(sandbox.git_in(&path, &["status", "--porcelain"]).is_empty());
}

#[test]
fn a_failed_run_that_switched_branch_is_put_back_on_the_runs_branch_with_its_changes() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["neon", "--write", "--worktree", "go"],
        &[
            ("FAKE_BRANCH", "own"),
            ("FAKE_WRITE", "half.txt"),
            ("FAKE_FAIL", "boom"),
        ],
    );
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    let failed = sandbox.brigade(&["wait", &started.id]);
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    let err = stderr(&failed);
    assert!(
        err.contains(&format!(
            "[brigade] its worktree {} on branch {branch} is still there\n\
             [brigade] the agent also made branch own; anything it committed there is on {branch} too, so delete it \
             once {branch} is merged\n",
            path.display()
        )),
        "{err}"
    );
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);
    assert!(path.join("half.txt").exists());

    let follow_up = sandbox
        .command(&["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "finish it"])
        .env("FAKE_WRITE", "fix.txt")
        .output()
        .unwrap();
    assert!(follow_up.status.success(), "{}", stderr(&follow_up));
    assert_eq!(
        sandbox
            .git_in(&work, &["log", "--format=%s", &format!("main..{branch}")])
            .trim(),
        "finish it"
    );
    assert!(sandbox.git_in(&path, &["status", "--porcelain"]).is_empty());
}

/// A worktree run whose agent commits on the run's branch and then switches to
/// a new branch, `leave`, from the commit before, with `more` env on top.
fn left_after_committing(sandbox: &Sandbox, leave: &str, more: &[(&str, &str)]) -> (Output, StartedWorktree) {
    let mut env = vec![("FAKE_COMMIT", "self.txt"), ("FAKE_LEAVE", leave)];
    env.extend_from_slice(more);
    let started = detach_with(sandbox, &["sol", "--write", "--worktree", "go"], &env);
    (sandbox.brigade(&["wait", &started.id]), started.worktree.unwrap())
}

#[test]
fn putting_a_worktree_back_on_its_runs_branch_never_drops_the_runs_commits() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let runs_commits = |branch: &str| sandbox.git_in(&work, &["log", "--format=%s", &format!("main..{branch}")]);

    let (done, StartedWorktree { branch, path }) = left_after_committing(&sandbox, "own", &[]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(runs_commits(&branch).trim(), "agent's own commit");
    let commit = sandbox.git_in(&work, &["rev-parse", "--short=7", &branch]);
    assert!(
        stdout(&done).contains(&format!(
            "[brigade] its changes are committed as {} on branch {branch}",
            commit.trim()
        )),
        "{}",
        stdout(&done)
    );
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);

    let (failed, StartedWorktree { branch, path }) =
        left_after_committing(&sandbox, "own-too", &[("FAKE_FAIL", "boom")]);
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    assert_eq!(runs_commits(&branch).trim(), "agent's own commit");
    assert!(
        stderr(&failed).contains(&format!(
            "[brigade] its worktree {} on branch {branch} is still there",
            path.display()
        )),
        "{}",
        stderr(&failed)
    );
}

#[test]
fn an_agents_branch_that_went_another_way_keeps_its_commits_and_is_named_as_diverged() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let (done, StartedWorktree { branch, path }) =
        left_after_committing(&sandbox, "own", &[("FAKE_OTHER_COMMIT", "other.txt")]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);
    let log = |range: String| sandbox.git_in(&work, &["log", "--format=%s", &range]);
    assert_eq!(log(format!("main..{branch}")).trim(), "agent's own commit");
    assert_eq!(log(format!("{branch}..own")).trim(), "agent's other commit");

    let other = sandbox.git_in(&work, &["rev-parse", "--short=7", "own"]);
    let other = other.trim();
    assert!(
        stdout(&done).contains(&format!(
            "[brigade] the agent also made branch own, which went another way; {branch} doesn't have what it \
             committed there ({other}), so merge or cherry-pick that if it's wanted\n"
        )),
        "{}",
        stdout(&done)
    );
    let id = branch.trim_start_matches("brigade/");
    let view = json_of(&sandbox.brigade(&["wait", id, "--json"]));
    assert_eq!(
        view["worktree"]["agent_branch"],
        serde_json::json!({ "name": "own", "diverged": [other] }),
        "{view}"
    );
}

#[test]
fn work_committed_on_a_detached_head_is_reported_where_it_is_and_not_on_the_runs_branch() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    for (fail, code) in [(None, 0), (Some(("FAKE_FAIL", "boom")), 1)] {
        let mut env = vec![
            ("FAKE_COMMIT", "self.txt"),
            ("FAKE_DETACH", "1"),
            ("FAKE_OTHER_COMMIT", "other.txt"),
        ];
        env.extend(fail);
        let started = detach_with(&sandbox, &["sol", "--write", "--worktree", "go"], &env);
        let StartedWorktree { branch, path } = started.worktree.unwrap();
        let output = sandbox.brigade(&["wait", &started.id]);
        assert_eq!(output.status.code(), Some(code), "{}", stderr(&output));
        assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), "");
        let head = sandbox.git_in(&path, &["rev-parse", "--short=7", "HEAD"]);
        let head = head.trim();
        let reply = format!("{}{}", stdout(&output), stderr(&output));
        assert!(
            reply.contains(&format!(
                "[brigade] its changes are committed as {head} in worktree {}, but not on branch {branch}: the agent \
                 committed on a detached HEAD, which checking out {branch} would leave on no branch\n",
                path.display()
            )),
            "{reply}"
        );
        let view = json_of(&sandbox.brigade(&["wait", &started.id, "--json"]));
        assert_eq!(
            view["worktree"],
            serde_json::json!({ "state": "off_branch", "commit": head, "reason": "detached_commits" }),
            "{view}"
        );
    }
}

#[test]
fn work_that_uncommitted_changes_keep_off_the_runs_branch_is_reported_on_the_branch_it_is_on() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let (done, StartedWorktree { branch, path }) = left_after_committing(
        &sandbox,
        "own",
        &[("FAKE_OTHER_COMMIT", "other.txt"), ("FAKE_DIRTY", "self.txt")],
    );
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), "own");
    let head = sandbox.git_in(&path, &["rev-parse", "--short=7", "HEAD"]);
    let head = head.trim();
    let out = stdout(&done);
    assert!(
        out.contains(&format!(
            "[brigade] its changes are in worktree {}, at {head} on branch own, but not on branch {branch}: \
             checking out {branch} would overwrite what the agent left uncommitted there\n",
            path.display()
        )),
        "{out}"
    );
    assert!(!out.contains("the agent also made branch own"), "{out}");
    let id = branch.trim_start_matches("brigade/");
    let view = json_of(&sandbox.brigade(&["wait", id, "--json"]));
    assert_eq!(
        view["worktree"],
        serde_json::json!({
            "state": "off_branch",
            "commit": head,
            "on_branch": "own",
            "reason": "uncommitted_in_the_way",
        }),
        "{view}"
    );
}

#[test]
fn a_follow_up_on_a_detached_head_commits_there_and_says_its_not_on_the_runs_branch() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["sol", "--write", "--worktree", "go"],
        &[
            ("FAKE_COMMIT", "self.txt"),
            ("FAKE_DETACH", "1"),
            ("FAKE_OTHER_COMMIT", "other.txt"),
        ],
    );
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    assert!(sandbox.brigade(&["wait", &started.id]).status.success());

    let follow_up = sandbox
        .command(&["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "more"])
        .env("FAKE_WRITE", "more.txt")
        .output()
        .unwrap();
    assert!(follow_up.status.success(), "{}", stderr(&follow_up));
    assert!(sandbox.git_in(&path, &["status", "--porcelain"]).is_empty());
    assert_eq!(
        sandbox.git_in(&path, &["log", "--format=%s", &format!("{branch}..HEAD")]),
        "more\nagent's other commit\n"
    );
    let head = sandbox.git_in(&path, &["rev-parse", "--short=7", "HEAD"]);
    let out = stdout(&follow_up);
    assert!(
        out.contains(&format!(
            "[brigade] its changes are committed as {} in worktree {}, but not on branch {branch}: ",
            head.trim(),
            path.display()
        )),
        "{out}"
    );
}

#[test]
fn a_follow_up_goes_back_on_the_runs_branch_once_nothing_is_in_the_way() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let (done, StartedWorktree { branch, path }) = left_after_committing(
        &sandbox,
        "own",
        &[("FAKE_OTHER_COMMIT", "other.txt"), ("FAKE_DIRTY", "self.txt")],
    );
    assert!(done.status.success(), "{}", stderr(&done));
    fs::remove_file(path.join("self.txt")).unwrap();

    let follow_up = sandbox
        .command(&["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "more"])
        .env("FAKE_WRITE", "more.txt")
        .output()
        .unwrap();
    assert!(follow_up.status.success(), "{}", stderr(&follow_up));
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);
    assert_eq!(
        sandbox.git_in(&work, &["log", "--format=%s", &format!("main..{branch}")]),
        "more\nagent's own commit\n"
    );
}

#[test]
fn a_follow_up_whose_runs_branch_is_gone_makes_it_again_and_commits_there() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let renamed: &[&[&str]] = &[&["branch", "-m", "feature"]];
    let deleted: &[&[&str]] = &[
        &["checkout", "-q", "-b", "feature"],
        &["checkout", "-q", "--detach"],
        &["branch", "-q", "-D"],
    ];
    for (user_does, on_branch) in [(renamed, "feature"), (deleted, "")] {
        let first = sandbox
            .command(&["run", "neon", "--write", "--worktree", "--json", "build"])
            .env("FAKE_WRITE", "one.txt")
            .output()
            .unwrap();
        let StartedWorktree { branch, path } = run_from_json(&first).worktree.unwrap();
        for args in user_does {
            let mut args = args.to_vec();
            if args.contains(&"-D") {
                args.push(&branch);
            }
            sandbox.git_in(&path, &args);
        }
        assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), on_branch);

        let follow_up = sandbox
            .command(&["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "more"])
            .env("FAKE_WRITE", "two.txt")
            .output()
            .unwrap();
        assert!(follow_up.status.success(), "{}", stderr(&follow_up));
        let log = |range: String| sandbox.git_in(&work, &["log", "--format=%s", &range]);
        let commit = sandbox.git_in(&path, &["rev-parse", "--short=7", "HEAD"]);
        let out = stdout(&follow_up);
        assert!(
            out.contains(&format!(
                "[brigade] its changes are committed as {} on branch {branch}, in worktree {}\n",
                commit.trim(),
                path.display()
            )),
            "{out}"
        );
        assert_eq!(log(format!("main..{branch}")), "more\nbuild\n");
        assert_eq!(log("main..feature".into()), "build\n", "the user's branch moved");
        assert!(!out.contains("feature"), "it isn't the agent's to report: {out}");
        sandbox.git_in(&work, &["branch", "-q", "-D", "feature"]);
    }
}

#[test]
fn a_worktree_run_without_git_says_git_cant_run() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let output = sandbox
        .command(&["run", "sol", "--write", "--worktree", "go"])
        .env("PATH", sandbox.root().join("bin"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains("can't run git") && !err.contains("isn't in one"), "{err}");
}

#[test]
fn pruning_keeps_a_branch_with_commits_when_its_worktree_was_left_off_it() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    // Detached at the commit the run started from, with its commit on the branch.
    let started = detach_with(
        &sandbox,
        &["sol", "--write", "--worktree", "go"],
        &[
            ("FAKE_COMMIT", "self.txt"),
            ("FAKE_DETACH", "1"),
            ("FAKE_DIRTY", "self.txt"),
        ],
    );
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    assert!(sandbox.brigade(&["wait", &started.id]).status.success());
    fs::remove_file(path.join("self.txt")).unwrap();
    age_run(&sandbox, &started.id, 8);
    sandbox.brigade(&["runs", "--prune"]);
    assert_eq!(
        sandbox.git_in(&work, &["log", "--format=%s", &format!("main..{branch}")]),
        "agent's own commit\n"
    );
}

#[test]
fn a_follow_up_that_changes_nothing_in_a_reused_worktree_reports_no_commit() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let first = sandbox
        .command(&["run", "neon", "--write", "--worktree", "--json", "build"])
        .env("FAKE_WRITE", "made.txt")
        .output()
        .unwrap();
    let path = run_from_json(&first).worktree.unwrap().path;
    let follow_up = sandbox.brigade(&["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "look"]);
    assert!(follow_up.status.success(), "{}", stderr(&follow_up));
    let out = stdout(&follow_up);
    assert!(out.contains("[brigade] it changed nothing; its worktree "), "{out}");
    assert!(!out.contains("committed as"), "{out}");
}

#[test]
fn a_worktree_run_from_a_subdirectory_runs_in_that_subdirectory_with_no_trailing_slash() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let output = sandbox
        .command(&["run", "helium", "--write", "--worktree", "go"])
        .current_dir(work.join("pkg"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    let cwd = sandbox.call("agy", "cwd");
    let cwd = cwd.trim();
    assert!(cwd.ends_with("/pkg"), "{cwd}");
    assert!(out.contains(&format!(" --cwd {cwd} --write")), "{out}");
}

#[test]
fn install_agents_gives_each_user_agent_a_subagent_in_every_harness() {
    let sandbox = Sandbox::new();
    let roster = r#"
[[catalog]]
name = "sol"
description = "uses an overridden model"
models = { codex = "example-model" }

[[account]]
name = "local"

[[account.agent]]
name = "lab-claude"
harness = "claude"
model = "local"
description = "The local model"
env = { ANTHROPIC_BASE_URL = "$MY_MODEL_SERVER" }
"#;
    sandbox.user_roster(roster);
    let home = sandbox.root();
    let theirs = home.join(".claude/agents/mine.md");
    fs::create_dir_all(theirs.parent().unwrap()).unwrap();
    fs::write(&theirs, "---\nname: mine\n---\n").unwrap();

    let installed = sandbox.brigade(&["install-agents"]);
    assert!(installed.status.success(), "{}", stderr(&installed));
    let files = [
        ".claude/agents/lab-claude.md",
        ".codex/agents/lab-claude.toml",
        ".gemini/config/agents/lab-claude.md",
    ];
    for file in files {
        let text = fs::read_to_string(home.join(file)).unwrap();
        assert!(text.contains("brigade run lab-claude"), "{file}: {text}");
    }
    let claude = fs::read_to_string(home.join(files[0])).unwrap();
    assert!(
        claude.starts_with("---\n# Written by `brigade install-agents`"),
        "{claude}"
    );
    assert!(claude.contains("\nname: lab-claude\n"), "{claude}");
    let codex: toml::Value = toml::from_str(&fs::read_to_string(home.join(files[1])).unwrap()).unwrap();
    assert_eq!(codex["name"].as_str(), Some("lab-claude"));
    assert!(
        !home.join(".claude/agents/sol.md").exists(),
        "a replaced built-in keeps the plugin's forwarder"
    );

    let again = sandbox.brigade(&["install-agents"]);
    assert_eq!(
        stdout(&again),
        "the subagents for your roster's agents are up to date\n"
    );

    sandbox.user_roster("");
    let removed = sandbox.brigade(&["install-agents"]);
    assert_eq!(stdout(&removed).matches("removed ").count(), 3, "{}", stdout(&removed));
    assert!(files.iter().all(|file| !home.join(file).exists()));
    assert!(theirs.exists(), "the user's own agents stay");
    assert_eq!(
        stdout(&sandbox.brigade(&["install-agents"])),
        "your roster has no agents of its own, so there are no subagents to install\n"
    );
    sandbox.user_roster(&roster.replace("name = \"local\"\n", "name = \"local\"\nenabled = false\n"));
    assert_eq!(
        stdout(&sandbox.brigade(&["install-agents"])),
        "your roster's own agents are all turned off, so there are no subagents to install\n"
    );

    fs::write(home.join(files[0]), "someone else's").unwrap();
    sandbox.user_roster(roster);
    let kept = sandbox.brigade(&["install-agents"]);
    assert!(stderr(&kept).contains("brigade didn't write it"), "{}", stderr(&kept));
    assert_eq!(fs::read_to_string(home.join(files[0])).unwrap(), "someone else's");
}

#[test]
fn install_agents_writes_nothing_when_a_hosts_directory_needs_an_unset_variable() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(&MUSE_ROSTER.replace("~/.muse/agents", "$MUSE_HOME/agents"));
    let output = sandbox.brigade(&["install-agents"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("needs $MUSE_HOME, which isn't set"),
        "{}",
        stderr(&output)
    );
    for dir in [".claude", ".codex", ".gemini"] {
        assert!(!sandbox.root().join(dir).exists(), "{dir}");
    }
}

#[test]
fn install_agents_reports_what_it_wrote_before_a_write_failed() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "local"

[[account.agent]]
name = "lab-claude"
harness = "claude"
model = "local"
description = "The local model"
env = { ANTHROPIC_BASE_URL = "$MY_MODEL_SERVER" }
"#,
    );
    let home = sandbox.root();
    let blocked = home.join(".codex/agents/lab-claude.toml");
    fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(home.join("gone/lab-claude.toml"), &blocked).unwrap();

    let output = sandbox.brigade(&["install-agents"]);
    assert!(!output.status.success());
    assert_eq!(
        stdout(&output),
        format!("wrote {}\n", home.join(".claude/agents/lab-claude.md").display())
    );
    assert!(
        stderr(&output).contains(&format!("can't write {}", blocked.display())),
        "{}",
        stderr(&output)
    );
}

#[test]
fn install_agents_leaves_alone_a_file_that_isnt_utf_8() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(&MUSE_ROSTER.replace("\nname = \"muse\"\nmodel", "\nname = \"lab\"\nmodel"));
    let theirs = sandbox.root().join(".claude/agents/lab.md");
    fs::create_dir_all(theirs.parent().unwrap()).unwrap();
    let latin_1 = b"---\nname: lab\n---\nR\xe9sum\xe9s\n";
    fs::write(&theirs, latin_1).unwrap();

    let output = sandbox.brigade(&["install-agents"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        format!("left {} alone: brigade didn't write it\n", theirs.display())
    );
    assert_eq!(fs::read(&theirs).unwrap(), latin_1);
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

#[test]
fn a_custom_harness_runs_agents_from_its_roster_declaration() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(MUSE_ROSTER);

    let output = sandbox.brigade(&["run", "muse", "--effort", "high", "go"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        out.starts_with("muse reply\n\n[brigade] muse ran in Muse Code"),
        "{out}"
    );
    assert!(
        out.contains("continue it with: brigade run muse --account muse --resume muse-session"),
        "{out}"
    );
    assert_eq!(
        sandbox.args("muse-code"),
        ["exec", "--json", "--model", "muse-2", "--effort", "high", "--read-only"]
    );
    assert!(
        sandbox
            .call("muse-code", "stdin")
            .starts_with("This is a read-only run")
    );

    let resumed = sandbox.brigade(&["run", "muse", "--write", "--resume", "muse-prior", "again"]);
    assert!(resumed.status.success(), "{}", stderr(&resumed));
    assert_eq!(
        sandbox.args("muse-code"),
        [
            "exec",
            "--json",
            "--model",
            "muse-2",
            "--yolo",
            "--resume",
            "muse-prior"
        ]
    );

    let effort = sandbox.brigade(&["run", "muse", "--effort", "ultra", "go"]);
    assert!(
        stderr(&effort).contains("muse takes effort low, high in Muse Code"),
        "{}",
        stderr(&effort)
    );

    let limited = sandbox
        .command(&["run", "muse", "go"])
        .env("FAKE_LIMIT", "muse-code")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    assert!(
        stderr(&limited).contains("[brigade] muse hit a usage limit in Muse Code: you hit your usage limit until 5pm"),
        "{}",
        stderr(&limited)
    );
}

#[test]
fn a_reply_that_isnt_all_utf8_still_comes_back() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[harness]]
name = "plain"
program = "muse-code"
args = ["--model", "{model}"]

[harness.output]
format = "text"

[[account]]
name = "plain"
harness = "plain"

[[account.agent]]
name = "plain"
model = "muse-2"
description = "Plain text"
"#,
    );
    let output = sandbox
        .command(&["run", "plain", "go"])
        .env("FAKE_CASE", "not-utf8-reply")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.starts_with("caf\u{fffd} reply\n"), "{out}");
}

#[test]
fn a_custom_harness_with_a_host_section_gets_forwarders_for_every_other_agent() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(MUSE_ROSTER);
    let installed = sandbox.brigade(&["install-agents"]);
    assert!(installed.status.success(), "{}", stderr(&installed));

    let dir = sandbox.root().join(".muse/agents");
    for agent in Roster::built_in().agents() {
        let name = &agent.name;
        let forwarder = fs::read_to_string(dir.join(format!("{name}.md"))).unwrap();
        assert!(
            forwarder.starts_with("---\n# Written by `brigade install-agents`"),
            "{forwarder}"
        );
        assert!(forwarder.contains(&format!("\nname: {name}\n")), "{forwarder}");
        assert!(
            forwarder.contains(&format!("description: \"{} in ", agent.description)),
            "{forwarder}"
        );
        assert!(forwarder.contains(&format!("brigade run {name}")), "{forwarder}");
    }
    assert!(!dir.join("muse.md").exists(), "a host runs its own agents itself");
    let forward = fs::read_to_string(dir.join("forward.md")).unwrap();
    assert!(
        forward.contains("Also for muse when this session runs on another model"),
        "{forward}"
    );
    assert!(
        sandbox.root().join(".claude/agents/muse.md").exists(),
        "the built-in hosts get muse"
    );

    let bad = MUSE_ROSTER.replace("\"{model}\"]", "\"{modle}\"]");
    sandbox.user_roster(&bad);
    let rejected = sandbox.brigade(&["agents"]);
    assert!(
        stderr(&rejected).contains("harness `muse` has `{modle}` in args, which takes `{model}`, `{prompt}`, `{cwd}`"),
        "{}",
        stderr(&rejected)
    );
}

fn calls(sandbox: &Sandbox, cli: &str) -> usize {
    fs::read_to_string(sandbox.root().join("calls").join(cli).join("calls"))
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

fn built_in_account_agents(account: &str) -> String {
    Roster::built_in()
        .routes_on(account)
        .iter()
        .map(|route| route.agent.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
fn a_limited_account_is_remembered_so_the_next_run_spends_no_call() {
    let sandbox = Sandbox::new();
    let limited = sandbox
        .command(&["run", "sol", "--json", "go"])
        .env("FAKE_LIMIT", "codex")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    let limited = json_of(&limited);
    assert_eq!(limited["ran"], true, "{limited}");
    assert_eq!(limited["until"].as_u64(), stored_reset(&sandbox, "codex"));

    // A ChatGPT plan's limit covers every model on it.
    let again = sandbox.brigade(&["run", "astra", "--json", "go"]);
    assert_eq!(again.status.code(), Some(4));
    let again = json_of(&again);
    assert_eq!(again["ran"], false, "{again}");
    assert_eq!(
        (&again["error"], &again["until"]),
        (&limited["error"], &limited["until"]),
        "{again}"
    );
    assert_eq!(calls(&sandbox, "codex"), 1, "the second run never called codex");

    let codex = &account_json(&sandbox, "codex");
    assert_eq!(codex["state"], "limited");
    assert_eq!(codex["limit"]["until"].as_u64(), stored_reset(&sandbox, "codex"));

    let cleared = sandbox.brigade(&["capacity", "--clear", "codex"]);
    assert_eq!(stdout(&cleared), "forgot 1 limit on the codex account\n");
    assert!(sandbox.brigade(&["run", "sol", "go"]).status.success());
    assert_eq!(calls(&sandbox, "codex"), 2);

    let traversal = sandbox.brigade(&["capacity", "--clear", "../../victim"]);
    assert!(
        stderr(&traversal).contains("there's no account `../../victim`"),
        "{}",
        stderr(&traversal)
    );
    assert!(!sandbox.root().join("state/victim.json").exists());
}

#[test]
fn wait_and_cancel_refuse_an_id_that_points_outside_the_runs_directory() {
    let sandbox = Sandbox::new();
    let done = sandbox.brigade(&["run", "neon", "--json", "go"]);
    let id = json_of(&done)["run"]["id"].as_str().unwrap().to_string();
    // A run directory outside the runs directory, that a reaper would write to.
    let elsewhere = sandbox.root().join("elsewhere/copy");
    fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
    let copied = Command::new("cp")
        .arg("-r")
        .arg(sandbox.run_dir(&id))
        .arg(&elsewhere)
        .status()
        .unwrap();
    assert!(copied.success());
    fs::remove_file(elsewhere.join("result.json")).unwrap();
    let relative = "../../../elsewhere/copy".to_string();
    let absolute = elsewhere.display().to_string();

    for args in [
        ["wait", relative.as_str()],
        ["wait", absolute.as_str()],
        ["cancel", relative.as_str()],
    ] {
        let refused = sandbox.brigade(&args);
        assert_eq!(refused.status.code(), Some(2), "{args:?}");
        assert!(stderr(&refused).contains("isn't a run id"), "{}", stderr(&refused));
    }
    let mut mcp = Mcp::start(sandbox.command(&[]));
    for tool in ["wait", "cancel"] {
        let (refused, failed) = mcp.call(tool, serde_json::json!({ "run": relative }));
        assert!(failed, "{refused}");
        assert_eq!(refused["error"]["kind"], "invalid_arguments", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("`run`: "), "{message}");
        assert!(
            message.ends_with(
                "isn't a run id: one is an agent's name, a hyphen and 6 hex digits, as `run` or `runs` gave it"
            ),
            "{message}"
        );
    }
    assert!(!elsewhere.join("result.json").exists(), "nothing reaped the copy");
    assert!(!elsewhere.join("cancel").exists());
}

#[test]
fn an_agy_limit_is_on_its_model_alone() {
    let sandbox = Sandbox::new();
    let roster = sandbox.roster();
    let model = &roster.routes("neon")[0].model;
    let limited = sandbox
        .command(&["run", "neon", "go"])
        .env("FAKE_LIMIT", "agy")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    assert!(
        stderr(&limited).contains(&format!("lets one run try {model} on the agy account again after")),
        "{}",
        stderr(&limited)
    );
    assert!(
        sandbox.brigade(&["run", "helium", "go"]).status.success(),
        "helium's model isn't limited"
    );

    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    let names: Vec<&str> = roster
        .routes_on("agy")
        .iter()
        .map(|route| route.agent.as_str())
        .collect();
    let names = names.join(", ");
    assert!(
        capacity.contains(&format!("agy ({names}): free, 0 running")),
        "{capacity}"
    );
    assert!(
        capacity.contains(&format!("  neon ({model}): limited, tries again after ")),
        "{capacity}"
    );
    let agy = &account_json(&sandbox, "agy");
    let neon = agy["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "neon")
        .unwrap();
    assert_eq!((&agy["state"], &neon["state"]), (&"free".into(), &"limited".into()));
}

#[test]
fn an_agy_limit_with_no_reset_time_holds_until_the_used_up_quota_covering_its_model_resets() {
    let sandbox = Sandbox::new();
    let model = sandbox.roster().routes("neon")[0].model.clone();
    let limited = sandbox
        .command(&["run", "neon", "--no-fallback", "--json", "go"])
        .env("FAKE_LIMIT", "agy")
        .env("FAKE_USED_UP", "agy")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4), "{}", stderr(&limited));
    let limited = json_of(&limited);
    assert_eq!(
        (&limited["error"], &limited["model"], &limited["until"]),
        (
            &"Your AI credits balance is too low to continue.".into(),
            &model.as_str().into(),
            &1_900_000_000.into()
        ),
        "{limited}"
    );
    assert!(limited.get("retry_at").is_none(), "{limited}");

    // The quota covers helium's model too, so helium is held without a call.
    let held = sandbox.brigade(&["run", "helium", "--no-fallback", "go"]);
    assert_eq!(held.status.code(), Some(4), "{}", stderr(&held));
    assert!(
        stderr(&held).contains("on the agy account is limited until 2030-03-17 13:46 EDT"),
        "{}",
        stderr(&held)
    );
    assert_eq!(calls(&sandbox, "agy"), 1);
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(&format!(
            "  neon ({model}): limited until 2030-03-17 13:46 EDT: Gemini Models, weekly is used up"
        )),
        "{capacity}"
    );

    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 5 }));
    let hit = next["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "limit_hit" && e["data"]["model"] == model.as_str())
        .unwrap_or_else(|| panic!("no limit_hit on {model}: {next}"));
    assert_eq!(hit["data"]["until"], 1_900_000_000, "{hit}");
    assert_eq!(hit["data"]["quota"]["name"], "Gemini Models", "{hit}");
}

#[test]
fn a_run_waiting_on_an_agy_limit_with_no_reset_time_waits_for_the_used_up_quotas_reset() {
    let sandbox = Sandbox::new();
    let run = detach_with(
        &sandbox,
        &["neon", "--no-fallback", "--wait", "go"],
        &[("FAKE_LIMIT", "agy"), ("FAKE_USED_UP", "agy")],
    )
    .id;
    assert!(
        eventually(Duration::from_secs(10), || {
            calls(&sandbox, "agy") == 1 && run_state(&sandbox, &run) == "waiting"
        }),
        "the run never went back to waiting on its limit"
    );
    let view = json_of(&sandbox.brigade(&["wait", &run, "--json", "--timeout", "1"]));
    assert_eq!(view["status"], "waiting", "{view}");
    assert_eq!(view["waiting_for"]["limit"]["until"], 1_900_000_000, "{view}");
    let waited = sandbox.brigade(&["wait", &run, "--timeout", "1"]);
    assert!(
        stdout(&waited).contains("on the agy account, which is limited until 2030-03-17 13:46 EDT;"),
        "{}",
        stdout(&waited)
    );
    assert!(sandbox.brigade(&["cancel", &run]).status.success());
}

#[test]
fn a_claude_limit_with_no_reset_time_it_can_use_holds_until_a_used_up_quota_resets() {
    let sandbox = Sandbox::new();
    // The message's reset names a zone other than the machine's, so brigade can't use it.
    let limited = sandbox
        .command(&["run", "opus", "--no-fallback", "--json", "go"])
        .env("TZ", "Europe/London")
        .env("FAKE_CASE", "message-limited")
        .env("FAKE_USED_UP", "claude")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4), "{}", stderr(&limited));
    let limited = json_of(&limited);
    let claude = account_json(&sandbox, "claude");
    let weekly = &claude["quotas"][0];
    assert_eq!(weekly["name"], "Current week (all models)", "{claude}");
    assert!(weekly["resets_at"].is_u64(), "{claude}");
    assert_eq!(limited["until"], weekly["resets_at"], "{limited}");
    assert!(
        limited.get("model").is_none(),
        "the quota covers every model: {limited}"
    );
    assert_eq!(claude["limit"]["until"], weekly["resets_at"], "{claude}");
}

#[test]
fn an_agy_limit_under_an_effort_suffixed_model_id_holds_the_model_at_every_effort() {
    let sandbox = Sandbox::new();
    let model = sandbox.roster().routes("helium")[0].model.clone();
    let low = format!("{model}-low");
    let limited = sandbox
        .command(&["run", "helium", "--model", &low, "go"])
        .env("FAKE_LIMIT", "agy")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4), "{}", stderr(&limited));
    let high = format!("{model}-high");
    for asked in [&[][..], &["--model", high.as_str()][..]] {
        let args = [&["run", "helium", "--no-fallback"][..], asked, &["go"]].concat();
        let held = sandbox.brigade(&args);
        assert_eq!(held.status.code(), Some(4), "{asked:?}: {}", stderr(&held));
    }
    assert_eq!(calls(&sandbox, "agy"), 1, "only the first run called agy");
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(&format!("  helium ({model}): limited, tries again after ")),
        "{capacity}"
    );
    assert!(!capacity.contains(&low), "{capacity}");
}

#[test]
fn a_models_own_limit_outlasts_a_shorter_account_limit_in_capacity_agents_and_the_run() {
    let sandbox = Sandbox::new();
    let roster = Roster::built_in();
    let model = &roster.routes("opus")[0].model;
    let on_opus = sandbox
        .command(&["run", "opus", "go"])
        .env("FAKE_CASE", "model-limited")
        .output()
        .unwrap();
    assert_eq!(on_opus.status.code(), Some(4), "{}", stderr(&on_opus));
    let account_reset = now() + 3600;
    let on_account = sandbox
        .command(&["run", "sonnet", "go"])
        .env("FAKE_LIMIT", "claude")
        .env("FAKE_RESETS_AT", account_reset.to_string())
        .output()
        .unwrap();
    assert_eq!(on_account.status.code(), Some(4), "{}", stderr(&on_account));
    let Reset::At(opus_reset) = account_state(&sandbox, "claude").models[model].reset else {
        panic!("Claude Code said when the model's limit resets")
    };
    assert!(opus_reset > account_reset);

    let claude = account_json(&sandbox, "claude");
    let limit_on = |agent: &str| {
        let agents = claude["agents"].as_array().unwrap();
        agents.iter().find(|a| a["name"] == agent).unwrap()["limit"].clone()
    };
    assert_eq!(claude["limit"]["until"], account_reset, "{claude}");
    assert_eq!(limit_on("sonnet")["until"], account_reset, "{claude}");
    assert_eq!(limit_on("opus")["until"], opus_reset, "{claude}");
    assert_eq!(limit_on("opus")["model"], model.as_str(), "{claude}");
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(&format!("  opus ({model}): limited until 2030-03-17 13:46 EDT: ")),
        "{capacity}"
    );

    let route = &agent_json(&sandbox, "opus")["routes"][0];
    assert_eq!(route["limit"]["until"], opus_reset, "{route}");
    let run = json_of(&sandbox.brigade(&["run", "opus", "--json", "go"]));
    assert_eq!((&run["status"], &run["ran"]), (&"limited".into(), &false.into()));
    assert_eq!(run["until"], opus_reset, "{run}");
    assert_eq!(run["model"], model.as_str(), "{run}");
}

#[test]
fn a_limited_reply_says_other_models_may_be_free_only_while_the_account_isnt_limited() {
    let sandbox = Sandbox::new();
    let model = Roster::built_in().routes("opus")[0].model.clone();
    let on_opus = sandbox
        .command(&["run", "opus", "go"])
        .env("FAKE_CASE", "model-limited")
        .output()
        .unwrap();
    assert!(
        stderr(&on_opus).contains(&format!(
            "[brigade] runs on {model} share this limit, though other models on the claude account may not, so "
        )),
        "{}",
        stderr(&on_opus)
    );
    let on_account = sandbox
        .command(&["run", "sonnet", "go"])
        .env("FAKE_LIMIT", "claude")
        .env("FAKE_RESETS_AT", (now() + 3600).to_string())
        .output()
        .unwrap();
    assert_eq!(on_account.status.code(), Some(4), "{}", stderr(&on_account));

    let held = stderr(&sandbox.brigade(&["run", "opus", "go"]));
    assert!(
        held.contains(&format!(
            "[brigade] runs on {model} share this limit, and the whole claude account is limited too, so "
        )),
        "{held}"
    );
}

/// The account's state, as brigade stored it.
fn account_state(sandbox: &Sandbox, account: &str) -> AccountState {
    let path = sandbox.root().join(format!("state/brigade/accounts/{account}.json"));
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// The reset time stored with the limit on the whole account.
fn stored_reset(sandbox: &Sandbox, account: &str) -> Option<u64> {
    match account_state(sandbox, account).limit?.reset {
        Reset::At(at) => Some(at),
        Reset::Backoff { .. } => None,
    }
}

#[test]
fn a_codex_limit_for_one_model_holds_that_model_alone() {
    let sandbox = Sandbox::new();
    let roster = Roster::built_in();
    let model = &roster.routes("sol")[0].model;
    let limited = sandbox
        .command(&["run", "sol", "go"])
        .env("FAKE_CASE", "model-limited")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    assert!(
        stderr(&limited).contains(&format!(
            "[brigade] {model} on the codex account is limited until 2030-11-14 07:50"
        )),
        "{}",
        stderr(&limited)
    );

    assert!(
        sandbox.brigade(&["run", "astra", "go"]).status.success(),
        "astra's model isn't limited"
    );
    let again = sandbox.brigade(&["run", "sol", "go"]);
    assert_eq!(again.status.code(), Some(4));
    assert_eq!(calls(&sandbox, "codex"), 2, "sol's second run never called codex");
}

#[test]
fn a_run_whose_harness_succeeds_without_a_reply_fails() {
    let sandbox = Sandbox::new();
    for (agent, says) in [
        ("opus", "Claude Code's result had no reply"),
        ("sol", "Codex finished the turn without a final message"),
        ("neon", "Antigravity's result had no response"),
    ] {
        let output = sandbox
            .command(&["run", agent, "go"])
            .env("FAKE_CASE", "no-reply")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{agent}: {}", stderr(&output));
        assert!(stderr(&output).contains(says), "{agent}: {}", stderr(&output));
    }
}

#[test]
fn a_cancelled_run_keeps_the_session_its_harness_reported() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["opus", "job"],
        &[("FAKE_FIRST", "cut-short"), ("FAKE_SLEEP", "30")],
    )
    .id;
    let log = sandbox.run_dir(&id).join("stdout.log");
    assert!(
        eventually(Duration::from_secs(5), || fs::read_to_string(&log)
            .is_ok_and(|text| text.contains("session_id"))),
        "the harness never named its session"
    );
    assert!(sandbox.brigade(&["cancel", &id]).status.success());

    let view = json_of(&sandbox.brigade(&["wait", &id, "--json"]));
    assert_eq!(view["status"], "cancelled", "{view}");
    assert_eq!(
        view["run"]["harness_session"],
        serde_json::json!({ "id": "claude-session", "agent": "opus", "account": "claude" }),
        "{view}"
    );
    let text = stderr(&sandbox.brigade(&["wait", &id]));
    assert!(
        text.contains("[brigade] its Claude Code session is claude-session\n"),
        "{text}"
    );
}

#[test]
fn a_known_limited_account_falls_back_at_once() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[fallbacks]\nsol = \"opus\"\n");
    let first = sandbox
        .command(&["run", "sol", "go"])
        .env("FAKE_LIMIT", "codex")
        .output()
        .unwrap();
    assert!(first.status.success(), "{}", stderr(&first));

    let second = sandbox.brigade(&["run", "sol", "--json", "go"]);
    assert!(second.status.success(), "{}", stderr(&second));
    let view = json_of(&second);
    assert_eq!(view["message"], "claude reply", "{view}");
    assert_eq!(left_behind(&view), [("codex", "limited")]);
    assert_eq!(calls(&sandbox, "codex"), 1, "the known limit skipped codex");
}

#[test]
fn claude_reports_usage_and_the_reset_in_its_stream() {
    let sandbox = Sandbox::new();
    assert!(sandbox.brigade(&["run", "opus", "go"]).status.success());
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    let names = built_in_account_agents("claude");
    assert!(
        capacity.contains(&format!("claude ({names}): free, 0 running")),
        "{capacity}"
    );
    assert!(
        capacity.contains("  weekly window: 82% used, resets 2030-03-17"),
        "{capacity}"
    );

    let limited = sandbox
        .command(&["run", "opus", "go"])
        .env("FAKE_LIMIT", "claude")
        .env("FAKE_RESETS_AT", "1900000000")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    assert!(
        stderr(&limited).contains("[brigade] the claude account is limited until 2030-03-17"),
        "{}",
        stderr(&limited)
    );
}

#[test]
fn a_run_that_started_before_a_limit_leaves_the_limit_and_its_usage_reading() {
    let sandbox = Sandbox::new();
    let early = detach_with(&sandbox, &["opus", "go"], &[("FAKE_HOLD", "1")]).id;
    sandbox.harness_pid("claude");
    let limited = sandbox
        .command(&["run", "sonnet", "go"])
        .env("FAKE_LIMIT", "claude")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4), "{}", stderr(&limited));
    let hit = account_state(&sandbox, "claude");
    assert!(hit.limit.is_some(), "{hit:?}");

    // The opus run was let through before the limit hit, and gets through.
    sandbox.release("claude");
    let done = sandbox.brigade(&["wait", &early]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(
        account_state(&sandbox, "claude"),
        hit,
        "it says nothing about a limit that hit after it started, and its usage reading is the older one"
    );
}

#[test]
fn wait_holds_a_run_until_its_accounts_limit_resets() {
    let sandbox = Sandbox::new();
    let reset = now() + 4;
    let limited = sandbox
        .command(&["run", "opus", "go"])
        .env("FAKE_LIMIT", "claude")
        .env("FAKE_RESETS_AT", reset.to_string())
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));

    let refused = sandbox.brigade(&["run", "opus", "go"]);
    assert_eq!(refused.status.code(), Some(4), "without --wait it ends at once");

    let started = Instant::now();
    let waited = sandbox.brigade(&["run", "opus", "--wait", "--json", "go"]);
    assert!(waited.status.success(), "{}", stderr(&waited));
    assert!(started.elapsed() >= Duration::from_secs(2), "it waited for the reset");
    let view = json_of(&waited);
    assert_eq!(view["run"]["waited"]["on"], "limit_reset", "{view}");
    assert_eq!(calls(&sandbox, "claude"), 2);
}

#[test]
fn a_full_account_holds_runs_until_a_slot_frees() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"codex\"\nharness = \"codex\"\nagents = [\"sol\", \"astra\"]\nmax_runs = 1\n",
    );
    let first = detach_with(&sandbox, &["sol", "go"], &[("FAKE_HOLD", "1")]).id;
    sandbox.harness_pid("codex");
    let second = detach(&sandbox, &["astra", "go"]).id;

    let early = sandbox.brigade(&["wait", &second, "--timeout", "1"]);
    assert_eq!(early.status.code(), Some(3));
    assert!(
        stdout(&early).contains(&format!(
            "run {second} is still waiting for the codex account, which is already running as many as it takes (1)"
        )),
        "{}",
        stdout(&early)
    );
    let waiting = stdout(&sandbox.brigade(&["runs", "--state", "waiting"]));
    assert!(
        waiting.lines().any(|row| row
            .split_whitespace()
            .take(4)
            .eq([second.as_str(), "astra", "codex", "waiting"])),
        "{waiting}"
    );
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains("codex (sol, astra): full, 1 of 1 runs going, 1 waiting"),
        "{capacity}"
    );
    let agents = stdout(&sandbox.brigade(&["agents"]));
    let roster = Roster::built_in();
    let (sol, route) = (roster.agent("sol").unwrap(), roster.routes("sol")[0]);
    assert!(
        agents.contains(&format!(
            "sol: {}. Best for {}.",
            sol.description,
            sol.best_for.as_deref().unwrap()
        )) && agents.contains(&format!(
            "  codex account: Codex ({}, the harness's default effort, from ",
            route.model
        )),
        "{agents}"
    );
    assert!(agents.contains("): full, 1 of 1 runs going\n"), "{agents}");
    let sol = agent_json(&sandbox, "sol");
    assert_eq!(sol["free"], false);
    assert_eq!(sol["routes"][0]["state"], "full");
    assert_eq!(sol["routes"][0]["running"], 1);

    sandbox.release("codex");
    assert!(sandbox.brigade(&["wait", &first]).status.success());
    let done = sandbox.brigade(&["wait", &second]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(calls(&sandbox, "codex"), 2);
}

#[test]
fn a_run_waiting_for_a_slot_is_cancelled_once_the_roster_turns_off_all_it_could_run_on() {
    let sandbox = Sandbox::new();
    let roster = "[[account]]\nname = \"codex\"\nharness = \"codex\"\nagents = [\"sol\", \"astra\"]\nmax_runs = 1\n";
    sandbox.user_roster(roster);
    let first = detach_with(&sandbox, &["sol", "go"], &[("FAKE_HOLD", "1")]).id;
    sandbox.harness_pid("codex");
    let second = detach(&sandbox, &["astra", "go"]).id;
    view_once(&sandbox, &second, |view| view["waiting_for"]["state"] == "full");
    sandbox.user_roster(&format!("{roster}disabled_agents = [\"astra\"]\n"));

    let view = json_of(&sandbox.brigade(&["wait", &second, "--json"]));
    let file = sandbox.user_roster_file();
    assert_eq!(view["status"], "cancelled", "{view}");
    assert_eq!(
        view["reason"],
        serde_json::json!({
            "kind": "turned_off",
            "routes": [{ "agent": "astra", "account": "codex", "key": "disabled_agents", "file": file }],
        }),
        "{view}"
    );
    let waited = stderr(&sandbox.brigade(&["wait", &second]));
    assert!(
        waited.contains(&format!(
            "[brigade] run {second} was cancelled because the roster turned off astra on the codex account, all it \
             could run on, by `disabled_agents` on account `codex` in {}\n",
            file.display()
        )),
        "{waited}"
    );
    sandbox.release("codex");
    let done = sandbox.brigade(&["wait", &first]);
    assert!(
        done.status.success(),
        "a run already going carries on: {}",
        stderr(&done)
    );
    assert_eq!(calls(&sandbox, "codex"), 1, "astra never ran");
}

#[test]
fn a_foreground_run_that_waits_says_what_holds_it() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"codex\"\nharness = \"codex\"\nagents = [\"sol\", \"astra\"]\nmax_runs = 1\n",
    );
    // sol takes the only slot, then hits a limit on the account.
    detach_with(&sandbox, &["sol", "go"], &[("FAKE_HOLD", "1"), ("FAKE_LIMIT", "codex")]);
    sandbox.harness_pid("codex");
    let mut child = sandbox
        .command(&["run", "astra", "--wait", "go"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (send, lines) = mpsc::channel();
    let err = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        use std::io::BufRead;
        let mut all = Vec::new();
        for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
            let _ = send.send(line.clone());
            all.push(line);
        }
        all
    });
    for _ in 0..2 {
        lines
            .recv_timeout(Duration::from_secs(15))
            .expect("a line on what holds the run");
        sandbox.release("codex");
    }
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    assert_eq!(child.wait().unwrap().code(), Some(130));
    let said = reader.join().unwrap();
    let id = said[0].split(' ').nth(2).unwrap();
    assert_eq!(
        said[..2],
        [
            format!(
                "[brigade] run {id} is waiting for the codex account, which is already running as many as it takes (1)"
            ),
            format!("[brigade] run {id} is waiting for the codex account, which is limited until 2030-11-14 07:50 EST"),
        ],
        "once for what holds it, and again when that changes: {said:?}"
    );
    assert!(
        said[2].starts_with(&format!("[brigade] run {id} was cancelled")),
        "{said:?}"
    );
}

#[test]
fn an_agent_on_two_accounts_runs_on_whichever_has_capacity() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[catalog]]
name = "opus"
description = "Test agent offered through two harnesses"
models = { claude = "example-claude-model", agy = "example-agy-model" }

[[account]]
name = "agy"
harness = "agy"
agents = ["neon", "helium", "opus"]
"#,
    );

    let first = sandbox
        .command(&["run", "opus", "--json", "go"])
        .env("FAKE_LIMIT", "claude")
        .output()
        .unwrap();
    assert!(first.status.success(), "{}", stderr(&first));
    let view = json_of(&first);
    assert_eq!(view["message"], "agy reply", "{view}");
    assert_eq!(view["session"], "agy-conversation", "{view}");
    assert_eq!(ran_on(&view), ("opus", "agy"));
    assert_eq!(left_behind(&view), [("claude", "limited")]);
    let args = sandbox.args("agy");
    assert!(
        args.windows(2).any(|pair| pair == ["--model", "example-agy-model"]),
        "{args:?}"
    );

    let opus = agent_json(&sandbox, "opus");
    assert_eq!(opus["free"], true, "{opus}");
    assert_eq!(opus["routes"][0]["account"], "claude");
    assert_eq!(opus["routes"][0]["state"], "limited");
    assert!(
        opus["routes"][0]["limit"]["message"]
            .as_str()
            .unwrap()
            .contains("limit"),
        "{opus}"
    );
    assert_eq!(opus["routes"][1]["account"], "agy");
    assert_eq!(opus["routes"][1]["state"], "free");

    let second = sandbox.brigade(&["run", "opus", "go"]);
    assert!(stdout(&second).starts_with("agy reply\n"), "{}", stdout(&second));
    assert_eq!(calls(&sandbox, "claude"), 1, "the known limit skipped the claude route");

    let pinned = sandbox.brigade(&["run", "opus", "--account", "claude", "go"]);
    assert_eq!(pinned.status.code(), Some(4), "a pinned route doesn't move");
    let unknown = sandbox.brigade(&["run", "opus", "--account", "codex", "go"]);
    assert!(
        stderr(&unknown).contains("the codex account doesn't offer opus"),
        "{}",
        stderr(&unknown)
    );
}

#[test]
fn agents_json_has_the_description_on_the_agent_and_the_product_on_the_route() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[catalog]]
name = "opus"
description = "Test agent offered through two harnesses"
models = { claude = "example-claude-model", agy = "example-agy-model" }

[[account]]
name = "agy"
harness = "agy"
agents = ["neon", "helium", "opus"]
"#,
    );

    let opus = agent_json(&sandbox, "opus");
    assert_eq!(opus["description"], "Test agent offered through two harnesses");
    let routes = opus["routes"].as_array().unwrap();
    let products: Vec<_> = routes
        .iter()
        .map(|route| (route["account"].as_str().unwrap(), route["product"].as_str().unwrap()))
        .collect();
    assert_eq!(products, [("claude", "Claude Code"), ("agy", "Antigravity")]);
    assert!(
        routes.iter().all(|route| route.get("description").is_none()),
        "a route has no description of its own: {opus}"
    );

    let listed = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        listed.contains(
            "opus: Test agent offered through two harnesses.\n  claude account: Claude Code (example-claude-model, "
        ) && listed.contains("\n  agy account: Antigravity (example-agy-model, "),
        "{listed}"
    );
}

#[test]
fn capacity_and_agents_show_a_probed_route_as_probing() {
    let sandbox = Sandbox::new();
    let roster = sandbox.roster();
    let model = &roster.routes("neon")[0].model;
    let limited = sandbox
        .command(&["run", "neon", "go"])
        .env("FAKE_LIMIT", "agy")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    run_out_backoffs(&sandbox, "agy", None);

    let probe = detach_with(&sandbox, &["neon", "go"], &[("FAKE_SLEEP", "30")]).id;
    assert!(
        eventually(Duration::from_secs(10), || run_state(&sandbox, &probe) == "running"),
        "the probe never took its slot"
    );

    let neon = agent_json(&sandbox, "neon");
    let route = &neon["routes"][0];
    assert_eq!(route["account"], "agy");
    assert_eq!(route["state"], "probing", "{neon}");
    assert_eq!(
        (&route["limit"]["probe"], &route["limit"]["model"]),
        (&probe.as_str().into(), &model.as_str().into()),
        "{neon}"
    );
    assert_eq!(neon["free"], false, "{neon}");
    let agents = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        agents.contains(&format!("): probing, run {probe} is trying it now: ")),
        "{agents}"
    );
    let agy = &account_json(&sandbox, "agy");
    let agent = agy["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "neon")
        .unwrap();
    assert_eq!(
        (&agent["state"], &agent["limit"]["probe"]),
        (&"probing".into(), &probe.as_str().into()),
        "{agy}"
    );
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(&format!("  neon ({model}): probing, run {probe} is trying it now: ")),
        "{capacity}"
    );

    let held = sandbox.brigade(&["run", "neon", "--json", "go"]);
    assert_eq!(held.status.code(), Some(4));
    let held: serde_json::Value = serde_json::from_slice(&held.stdout).unwrap();
    assert_eq!(
        (&held["status"], &held["ran"]),
        (&"limited".into(), &false.into()),
        "{held}"
    );
    assert_eq!(held["probe"], probe.as_str(), "{held}");
    assert_eq!(
        held["retry_at"],
        serde_json::Value::Null,
        "its retry time is already past: {held}"
    );
    let held = sandbox.brigade(&["run", "neon", "go"]);
    assert!(
        stderr(&held).contains(&format!(
            "[brigade] run {probe} is trying {model} on the agy account now, and brigade holds other runs until it \
             ends\n"
        )),
        "{}",
        stderr(&held)
    );

    let waiting = detach(&sandbox, &["neon", "--wait", "go"]).id;
    let waited = sandbox.brigade(&["wait", &waiting, "--timeout", "0"]);
    assert_eq!(waited.status.code(), Some(3));
    assert!(
        stdout(&waited).contains(&format!(
            "is still waiting for {model} on the agy account, which is probing while run {probe} tries its limit"
        )),
        "{}",
        stdout(&waited)
    );
    assert_eq!(calls(&sandbox, "agy"), 2, "only the probe called agy");
    assert!(sandbox.brigade(&["cancel", &waiting]).status.success());
    assert!(sandbox.brigade(&["cancel", &probe]).status.success());
}

#[test]
fn capacity_json_has_no_backoff_internals() {
    let sandbox = Sandbox::new();
    let roster = sandbox.roster();
    let model = &roster.routes("neon")[0].model;
    let limited = sandbox
        .command(&["run", "neon", "go"])
        .env("FAKE_LIMIT", "agy")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    let Reset::Backoff { retry_at, .. } = account_state(&sandbox, "agy").models[model].reset else {
        panic!("agy gives no reset time, so brigade backs off")
    };

    let agy = &account_json(&sandbox, "agy");
    assert_eq!(agy["state"], "free", "its other models take runs: {agy}");
    assert!(agy.get("limit").is_none(), "{agy}");
    let agent = agy["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "neon")
        .unwrap();
    let route = &agent_json(&sandbox, "neon")["routes"][0];
    for held in [agent, route] {
        assert_eq!(held["state"], "limited", "{held}");
        assert_eq!(
            keys(&held["limit"]),
            BTreeSet::from(["model", "since", "message", "retry_at"]),
            "{held}"
        );
        assert_eq!(
            (&held["limit"]["model"], &held["limit"]["retry_at"]),
            (&model.as_str().into(), &retry_at.into()),
            "{held}"
        );
    }
}

#[test]
fn capacity_lists_the_rosters_accounts_in_account_order() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "a-second-claude"
harness = "claude"
agents = ["opus"]
"#,
    );
    let order = ["claude", "codex", "agy", "a-second-claude"];
    let report = json_of(&sandbox.brigade(&["capacity", "--json"]));
    let listed: Vec<&str> = report["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|account| account["account"].as_str().unwrap())
        .collect();
    assert_eq!(listed, order, "the order runs try them, the user's own last");

    let text = stdout(&sandbox.brigade(&["capacity"]));
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with(' '))
        .map(|line| line.split(' ').next().unwrap())
        .collect();
    assert_eq!(lines, order, "{text}");
}

#[test]
fn an_account_the_roster_turned_off_is_listed_as_turned_off_while_runs_are_going_on_it() {
    let sandbox = Sandbox::new();
    let roster = "[[account]]\nname = \"codex\"\nharness = \"codex\"\nagents = [\"sol\", \"astra\"]\nmax_runs = 1\n";
    sandbox.user_roster(roster);
    let running = detach_with(&sandbox, &["sol", "go"], &[("FAKE_HOLD", "1")]).id;
    sandbox.harness_pid("codex");
    sandbox.user_roster(&format!("{roster}enabled = false\n"));

    let file = sandbox.user_roster_file();
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(&format!(
            "codex: turned off by `enabled = false` in {}, 1 running\n",
            file.display()
        )),
        "{capacity}"
    );
    let codex = account_json(&sandbox, "codex");
    assert_eq!(codex["state"], "turned_off", "{codex}");
    assert_eq!(codex["file"], file.to_str().unwrap(), "{codex}");
    assert_eq!(codex["running"], 1, "{codex}");

    sandbox.release("codex");
    assert!(sandbox.brigade(&["wait", &running]).status.success());
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(!capacity.contains("codex"), "gone once nothing is on it: {capacity}");
}

#[test]
fn an_account_the_roster_dropped_is_not_listed_and_logs_no_limit_events() {
    let sandbox = Sandbox::new();
    let second = r#"
[[account]]
name = "a-second-claude"
harness = "claude"
agents = ["opus"]
"#;
    sandbox.user_roster(second);
    let limited = sandbox
        .command(&["run", "opus", "--account", "a-second-claude", "go"])
        .env("FAKE_LIMIT", "claude")
        .env("FAKE_RESETS_AT", "1900000000")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    assert_eq!(account_json(&sandbox, "a-second-claude")["state"], "limited");

    sandbox.user_roster("");
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(!capacity.contains("a-second-claude"), "{capacity}");
    let cleared = sandbox.brigade(&["capacity", "--clear", "a-second-claude"]);
    assert!(
        stderr(&cleared).contains("there's no account `a-second-claude`"),
        "{}",
        stderr(&cleared)
    );

    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 3 }));
    let names: Vec<&str> = next["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["run_finished"],
        "no limit_hit for an account runs can't take: {next}"
    );
    mcp.close();

    sandbox.user_roster(second);
    assert_eq!(
        account_json(&sandbox, "a-second-claude")["state"],
        "limited",
        "its state is kept for when the roster has it again"
    );
}

#[test]
fn clearing_an_unknown_account_names_the_accounts_there_are() {
    let sandbox = Sandbox::new();
    let cleared = sandbox.brigade(&["capacity", "--clear", ""]);
    assert!(!cleared.status.success());
    assert_eq!(
        stderr(&cleared),
        "brigade: there's no account ``; the accounts are claude, codex and agy\n"
    );
}

#[test]
fn a_usage_report_is_gone_once_its_window_resets_or_the_account_is_cleared() {
    let sandbox = Sandbox::new();
    let limit = |resets_at: u64| {
        let limited = sandbox
            .command(&["run", "opus", "go"])
            .env("FAKE_LIMIT", "claude")
            .env("FAKE_RESETS_AT", resets_at.to_string())
            .output()
            .unwrap();
        assert_eq!(limited.status.code(), Some(4));
    };
    limit(1_900_000_000);
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(capacity.contains(" window: used up, resets 2030-03-17"), "{capacity}");
    let cleared = sandbox.brigade(&["capacity", "--clear", "claude"]);
    assert_eq!(
        stdout(&cleared),
        "forgot 1 limit and the used-up usage window on the claude account\n"
    );
    let claude = account_json(&sandbox, "claude");
    assert_eq!(claude["state"], "free");
    assert!(claude.get("usage").is_none(), "{claude}");

    limit(1_900_000_000);
    edit_account(&sandbox, "claude", |state| {
        state.usage.as_mut().expect("the usage the run reported").resets_at = Some(now() - 1);
    });
    pass_reset(&sandbox, "claude");
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(!capacity.contains("used up"), "{capacity}");
    assert!(account_json(&sandbox, "claude").get("usage").is_none());
    let cleared = sandbox.brigade(&["capacity", "--clear", "claude"]);
    assert_eq!(
        stdout(&cleared),
        "the claude account had no limit or used-up quota to forget\n",
        "its limit and its usage window had both reset"
    );
}

#[test]
fn a_route_that_needs_an_unset_variable_is_listed_as_unable_to_start() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "lab"

[[account.agent]]
name = "lab-codex"
harness = "codex"
model = "$LAB_MODEL"
description = "Codex on a lab model"

[[account]]
name = "a-second-codex"
harness = "codex"
agents = ["sol"]
env = { CODEX_HOME = "$SECOND_CODEX_HOME" }
"#,
    );
    let unset = |var: &str| serde_json::json!({ "state": "unset_var", "var": var });
    let state = |view: &serde_json::Value| {
        let mut state = serde_json::json!({ "state": view["state"] });
        if let Some(var) = view.get("var") {
            state["var"] = var.clone();
        }
        state
    };

    let lab_codex = agent_json(&sandbox, "lab-codex");
    assert_eq!(state(&lab_codex["routes"][0]), unset("LAB_MODEL"), "{lab_codex}");
    assert_eq!(lab_codex["free"], false);
    let sol = agent_json(&sandbox, "sol");
    assert_eq!(sol["routes"][0]["state"], "free", "{sol}");
    assert_eq!(state(&sol["routes"][1]), unset("SECOND_CODEX_HOME"), "{sol}");
    assert_eq!(sol["free"], false, "a run on sol plans both routes: {sol}");
    let refused = sandbox.brigade(&["run", "sol", "go"]);
    assert!(
        stderr(&refused).contains("`sol` on the a-second-codex account needs $SECOND_CODEX_HOME, which isn't set"),
        "{}",
        stderr(&refused)
    );

    let lab = account_json(&sandbox, "lab");
    assert_eq!(lab["state"], "every_agent_unset_var", "{lab}");
    assert_eq!(state(&lab["agents"][0]), unset("LAB_MODEL"), "{lab}");

    let agents = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        agents.contains(
            "  lab account: Codex ($LAB_MODEL, the harness's default effort, from your roster): needs $LAB_MODEL, \
             which isn't set\n"
        ),
        "{agents}"
    );
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(
            "lab (lab-codex): every agent needs a variable that isn't set or is blank, 0 running\n  lab-codex ($LAB_MODEL): \
             needs $LAB_MODEL, which isn't set\n"
        ),
        "{capacity}"
    );

    let set = sandbox
        .command(&["agents", "--json"])
        .env("LAB_MODEL", "example-model-30b")
        .env("SECOND_CODEX_HOME", "/tmp")
        .output()
        .unwrap();
    let free: Vec<bool> = json_of(&set)["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|agent| agent["name"] == "sol" || agent["name"] == "lab-codex")
        .map(|agent| agent["free"].as_bool().unwrap())
        .collect();
    assert_eq!(free, [true, true]);
}

#[test]
fn a_model_its_variable_leaves_blank_is_listed_and_refused_as_unable_to_start() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "lab"

[[account.agent]]
name = "lab-codex"
harness = "codex"
model = "$LAB_MODEL"
description = "Codex on a lab model"
"#,
    );
    let blank = |args: &[&str]| sandbox.command(args).env("LAB_MODEL", "").output().unwrap();
    let listed = json_of(&blank(&["agents", "--json"]));
    let route = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["name"] == "lab-codex")
        .unwrap()["routes"][0]
        .clone();
    assert_eq!(route["state"], "unset_var", "{route}");
    assert_eq!(route["var"], "LAB_MODEL", "{route}");
    let agents = stdout(&blank(&["agents"]));
    assert!(
        agents.contains("lab account: Codex ($LAB_MODEL, the harness's default effort, from your roster): needs $LAB_MODEL, which is blank\n"),
        "{agents}"
    );

    let refused = blank(&["run", "lab-codex", "go"]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("`lab-codex` on the lab account needs $LAB_MODEL, which is blank"),
        "{}",
        stderr(&refused)
    );
    assert!(!sandbox.root().join("calls/codex").exists(), "codex never ran");
}

#[test]
fn a_limit_on_a_model_no_route_uses_is_listed_under_its_account() {
    let sandbox = Sandbox::new();
    let limited = sandbox
        .command(&["run", "neon", "--model", "example-model", "go"])
        .env("FAKE_LIMIT", "agy")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));

    let agy = account_json(&sandbox, "agy");
    assert_eq!(agy["state"], "free", "its agents' own models take runs: {agy}");
    let other = agy["other_limits"].as_array().expect("the limit on example-model");
    assert_eq!(other.len(), 1, "{agy}");
    assert_eq!(
        (&other[0]["state"], &other[0]["limit"]["model"]),
        (&"limited".into(), &"example-model".into()),
        "{agy}"
    );
    assert_eq!(
        keys(&other[0]["limit"]),
        BTreeSet::from(["model", "since", "message", "retry_at"]),
        "as an agent's limit reads: {agy}"
    );
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains("\n  example-model (no agent on this account uses it): limited, tries again after "),
        "{capacity}"
    );

    assert!(sandbox.brigade(&["capacity", "--clear", "agy"]).status.success());
    assert!(account_json(&sandbox, "agy").get("other_limits").is_none());
}

#[test]
fn a_used_up_quota_on_a_model_no_route_uses_is_listed_under_its_account() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[[account]]\nname = \"agy\"\ndisabled_agents = [\"carbon\"]\n");
    let refreshed = sandbox
        .command(&["capacity", "--refresh"])
        .env("FAKE_USED_UP", "agy")
        .output()
        .unwrap();
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    // agy's Gemini group, used up, names a model none of its agents run on.
    let held = sandbox.brigade(&["run", "neon", "--model", "gemini-4-carbon", "--no-fallback", "go"]);
    assert_eq!(held.status.code(), Some(4));
    assert!(
        stderr(&held).contains("gemini-4-carbon on the agy account is still limited"),
        "{}",
        stderr(&held)
    );

    let agy = account_json(&sandbox, "agy");
    let other: Vec<_> = agy["other_limits"]
        .as_array()
        .expect("what holds the models no agent uses")
        .iter()
        .filter(|held| held["limit"]["model"] == "gemini-4-carbon")
        .collect();
    assert_eq!(other.len(), 1, "{agy}");
    assert_eq!(
        (&other[0]["state"], &other[0]["limit"]["quota"]["name"]),
        (&"limited".into(), &"Gemini Models".into()),
        "{agy}"
    );
    assert!(
        !agy["other_limits"].to_string().contains("gemini-4-neon"),
        "neon's model is neon's to show: {agy}"
    );
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(
            "
  gemini-4-carbon (no agent on this account uses it): limited until 2030-03-17"
        ),
        "{capacity}"
    );
}

#[test]
fn a_used_up_quota_names_a_model_no_route_uses_as_a_run_on_it_does() {
    let sandbox = Sandbox::new();
    let refreshed = sandbox
        .command(&["capacity", "--refresh"])
        .env("FAKE_USED_UP", "agy")
        .output()
        .unwrap();
    assert!(stderr(&refreshed).is_empty(), "{}", stderr(&refreshed));
    // agy's usage lists "Claude Opus 5.5", the model runs name claude-opus-5-5.
    let held = sandbox.brigade(&["run", "neon", "--model", "claude-opus-5-5", "--no-fallback", "go"]);
    assert!(
        stderr(&held).contains("claude-opus-5-5 on the agy account is still limited"),
        "{}",
        stderr(&held)
    );

    let agy = account_json(&sandbox, "agy");
    let other: Vec<_> = agy["other_limits"]
        .as_array()
        .expect("what holds the models no agent uses")
        .iter()
        .map(|held| held["limit"]["model"].clone())
        .collect();
    assert_eq!(other, ["claude-opus-5-5"], "{agy}");
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains("\n  claude-opus-5-5 (no agent on this account uses it): limited until 2030-03-17"),
        "{capacity}"
    );
}

#[test]
fn a_quota_on_an_own_agent_with_a_variable_model_names_the_expanded_model_id() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[catalog]]
name = "opus"
description = "Claude Opus"
models = { claude = "opus" }

[[account]]
name = "agy"
harness = "agy"
agents = ["neon"]
[[account.agent]]
name = "custom"
model = "$LAB_MODEL"
description = "Custom Opus"
"#,
    );
    let refreshed = sandbox
        .command(&["capacity", "--refresh", "--json"])
        .env("LAB_MODEL", "claude-opus-5-5")
        .output()
        .unwrap();
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    let report = json_of(&refreshed);
    let agy = report["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["account"] == "agy")
        .unwrap();
    let claude_quota = agy["quotas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|quota| quota["name"] == "Claude and GPT models")
        .unwrap();
    assert_eq!(claude_quota["models"], serde_json::json!(["claude-opus-5-5"]), "{agy}");
}

#[test]
fn a_run_held_by_a_probe_says_it_waited_for_that_run() {
    let sandbox = Sandbox::new();
    let limited = sandbox
        .command(&["run", "neon", "go"])
        .env("FAKE_LIMIT", "agy")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    run_out_backoffs(&sandbox, "agy", None);
    let probe = detach_with(&sandbox, &["neon", "go"], &[("FAKE_SLEEP", "30")]).id;
    assert!(
        eventually(Duration::from_secs(10), || run_state(&sandbox, &probe) == "running"),
        "the probe never took its slot"
    );

    let held = detach(&sandbox, &["neon", "--wait", "go"]).id;
    let view = json_of(&sandbox.brigade(&["wait", &held, "--json", "--timeout", "1"]));
    assert_eq!(view["status"], "waiting", "{view}");
    assert_eq!(view["waiting_for"]["state"], "probing", "{view}");
    assert_eq!(view["waiting_for"]["limit"]["probe"], probe.as_str(), "{view}");

    assert!(sandbox.brigade(&["cancel", &probe]).status.success());
    let ran = sandbox.brigade(&["wait", &held]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    assert!(
        stdout(&ran).contains(&format!("for run {probe} to try a usage limit before it ran\n")),
        "{}",
        stdout(&ran)
    );
}

#[test]
fn a_probe_that_hits_a_model_limit_lets_the_next_run_try_the_account_limit() {
    let sandbox = Sandbox::new();
    // An account-wide limit whose backoff has run out, so the next run probes it.
    edit_account(&sandbox, "agy", |state| {
        state.limit = Some(Limit {
            since: now() - 3600,
            last_hit: now() - 3600,
            message: "credits too low".into(),
            reset: Reset::Backoff {
                retry_at: now() - 1,
                secs: 1800,
                probe: None,
            },
        });
    });

    // agy's limits are on the model alone, so neon's attempt doesn't settle the account's.
    let neon = detach_with(&sandbox, &["neon", "--wait", "go"], &[("FAKE_LIMIT", "agy")]).id;
    assert!(
        eventually(Duration::from_secs(10), || {
            calls(&sandbox, "agy") == 1 && run_state(&sandbox, &neon) == "waiting"
        }),
        "neon never went back to waiting on its model's limit"
    );
    let helium = agent_json(&sandbox, "helium");
    assert_eq!(
        helium["routes"][0]["state"], "free",
        "nothing is trying the account's limit: {helium}"
    );
    let ran = sandbox.brigade(&["run", "helium", "go"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    assert!(sandbox.brigade(&["cancel", &neon]).status.success());
}

#[test]
fn agys_quotas_are_read_with_its_usage_command_or_in_print_mode_before_it_had_one() {
    let usage_reads =
        |sandbox: &Sandbox| fs::read_to_string(sandbox.root().join("calls/agy/usage-reads")).unwrap_or_default();
    for (without_usage, reads) in [
        (false, "usage --output-format json\n"),
        (
            true,
            "usage --output-format json\n--print=/usage --output-format json\n",
        ),
    ] {
        let sandbox = Sandbox::new();
        let mut command = sandbox.command(&["capacity", "--refresh"]);
        command.env("FAKE_USED_UP", "agy");
        if without_usage {
            command.env("FAKE_AGY_WITHOUT_USAGE", "1");
        }
        let refreshed = command.output().unwrap();
        assert!(refreshed.status.success(), "{}", stderr(&refreshed));
        assert!(
            stdout(&refreshed).contains("  neon (gemini-4-neon): limited until 2030-03-17"),
            "{}",
            stdout(&refreshed)
        );
        assert_eq!(
            usage_reads(&sandbox),
            reads,
            "agy without a usage command: {without_usage}"
        );
        assert_eq!(calls(&sandbox, "agy"), 0, "a usage read isn't a run");
    }
}

#[test]
fn refresh_reads_quotas_and_a_used_up_one_holds_runs_back() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[catalog]]
name = "neon"
description = "Test agent covered by the Gemini Models quota"
models = { agy = "gemini-4-neon" }
"#,
    );
    let refreshed = sandbox
        .command(&["capacity", "--refresh"])
        .env("FAKE_USED_UP", "agy")
        .output()
        .unwrap();
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    let out = stdout(&refreshed);
    let names = built_in_account_agents("codex");
    assert!(
        out.contains(&format!("codex ({names}): limited until 2030-03-17")),
        "{out}"
    );
    assert!(out.contains("  codex, 5-hour: 100% used, resets 2030-03-17"), "{out}");
    assert!(out.contains("  Current week (all models): 37% used, resets "), "{out}");
    assert!(
        out.contains("  neon (gemini-4-neon): limited until 2030-03-17"),
        "{out}"
    );

    let codex_calls = calls(&sandbox, "codex");
    let held = sandbox.brigade(&["run", "sol", "go"]);
    assert_eq!(held.status.code(), Some(4));
    assert_eq!(calls(&sandbox, "codex"), codex_calls, "the used-up quota spent no call");

    let agents = stdout(&sandbox.brigade(&["agents"]));
    let roster = Roster::built_in();
    let sol_model = &roster.routes("sol")[0].model;
    let opus_model = &roster.routes("opus")[0].model;
    assert!(
        agents.contains(&format!(
            "({sol_model}, the harness's default effort): limited until 2030-03-17"
        )),
        "{agents}"
    );
    let opus_route = agents
        .lines()
        .find(|line| line.contains(&format!("({opus_model}, ")))
        .expect("opus's route");
    let (listed, read) = opus_route.rsplit_once(" (read ").expect("when the quotas were read");
    assert!(
        listed.ends_with("the harness's default effort): free; Current week (all models): 37% used"),
        "only the quotas covering opus: {agents}"
    );
    assert!(read.ends_with("s ago)"), "{agents}");
    let sol = agent_json(&sandbox, "sol");
    assert_eq!(sol["routes"][0]["state"], "limited");
    let quota = &sol["routes"][0]["quotas"][0];
    assert_eq!(
        (&quota["name"], &quota["window"]["minutes"]),
        (&"codex".into(), &300.into()),
        "{sol}"
    );
    // What holds the route and the run is that quota, as data rather than words.
    let five_hour = serde_json::json!({"name": "codex", "window": {"minutes": 300}});
    let limit = &sol["routes"][0]["limit"];
    assert_eq!(limit["quota"], five_hour, "{sol}");
    assert!(limit.get("message").is_none(), "{sol}");
    let held = json_of(&sandbox.brigade(&["run", "sol", "--json", "go"]));
    assert_eq!(
        (&held["status"], &held["ran"], &held["quota"]),
        (&"limited".into(), &false.into(), &five_hour),
        "{held}"
    );
    assert!(held.get("error").is_none(), "{held}");

    // Once a quota resets, what was read before says nothing about now.
    edit_account(&sandbox, "codex", |state| {
        let read = &mut state.quotas.as_mut().expect("the quotas the refresh read").quotas;
        let five_hour = read.iter_mut().find(|q| q.window == Window::Minutes(300));
        five_hour.expect("codex's five-hour quota").resets_at = Some(now() - 1);
    });
    let sol = agent_json(&sandbox, "sol");
    assert_eq!(sol["routes"][0]["state"], "free", "{sol}");
    assert!(!sol.to_string().contains("300"), "{sol}");
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(!capacity.contains("codex, 5-hour"), "{capacity}");
}

#[test]
fn clear_after_a_refresh_lets_the_run_start() {
    let sandbox = Sandbox::new();
    let refreshed = sandbox
        .command(&["capacity", "--refresh"])
        .env("FAKE_USED_UP", "agy")
        .output()
        .unwrap();
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    let held = sandbox.brigade(&["run", "neon", "go"]);
    assert_eq!(held.status.code(), Some(4), "agy's Gemini group is used up");

    let cleared = sandbox.brigade(&["capacity", "--clear", "agy"]);
    assert_eq!(stdout(&cleared), "forgot 2 used-up quotas on the agy account\n");
    let ran = sandbox.brigade(&["run", "neon", "go"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    assert!(stdout(&ran).starts_with("agy reply\n"), "{}", stdout(&ran));
}

#[test]
fn clear_replaces_a_state_file_brigade_cant_read() {
    let sandbox = Sandbox::new();
    let file = sandbox.root().join("state/brigade/accounts/agy.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    // This version's state, with a limit missing most of its fields.
    let state = serde_json::json!({"version": AccountState::default().version, "limit": {"since": 1}});
    fs::write(&file, state.to_string()).unwrap();

    let unreadable = format!("can't read the agy account's state in {}: ", file.display());
    let capacity = sandbox.brigade(&["capacity"]);
    assert!(!capacity.status.success());
    assert!(stderr(&capacity).contains(&unreadable), "{}", stderr(&capacity));
    assert!(
        stderr(&capacity).contains("`brigade capacity --clear agy` replaces it"),
        "the error names the way out: {}",
        stderr(&capacity)
    );
    let held = sandbox.brigade(&["run", "neon", "go"]);
    assert!(stderr(&held).contains(&unreadable), "{}", stderr(&held));
    assert_eq!(
        calls(&sandbox, "agy"),
        0,
        "a run doesn't start on state brigade can't read"
    );

    let cleared = sandbox.brigade(&["capacity", "--clear", "agy"]);
    assert!(cleared.status.success(), "{}", stderr(&cleared));
    let said = stdout(&cleared);
    assert!(
        said.starts_with(&format!(
            "replaced the agy account's state in {}, which brigade couldn't read (",
            file.display()
        )),
        "{said}"
    );
    let ran = sandbox.brigade(&["run", "neon", "go"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    assert!(sandbox.brigade(&["capacity"]).status.success());
}

#[test]
fn the_mcp_clear_limits_tool_is_the_way_out_of_a_state_file_brigade_cant_read() {
    let sandbox = Sandbox::new();
    let file = sandbox.root().join("state/brigade/accounts/agy.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let break_state = || {
        let state = serde_json::json!({"version": AccountState::default().version, "limit": {"since": 1}});
        fs::write(&file, state.to_string()).unwrap();
    };
    break_state();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.request(
        "initialize",
        serde_json::json!({ "protocolVersion": "2025-06-18", "clientInfo": { "name": "codex-mcp-client", "title": "Codex" } }),
    );

    let (unreadable, failed) = mcp.call("agents", serde_json::json!({}));
    assert!(failed, "{unreadable}");
    assert_eq!(unreadable["error"]["kind"], "state");
    let message = unreadable["error"]["message"].as_str().unwrap();
    assert!(
        message.ends_with(
            "The `clear_limits` tool with `\"account\": \"agy\"` replaces it, forgetting the account's limits"
        ),
        "the error names the way out a tool call can take: {message}"
    );
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "neon", "task": "go", "cwd": sandbox.work() }),
    );
    assert!(!failed, "{started}");
    let run = started["run"]["id"].as_str().unwrap();
    let (ended, failed) = mcp.call("wait", serde_json::json!({ "run": run }));
    assert!(!failed, "{ended}");
    assert_eq!(ended["status"], "failed");
    assert_eq!(ended["error"], message, "so does the error of a run it stopped");
    let by_command = sandbox.brigade(&["wait", run, "--json"]);
    let by_command: serde_json::Value = serde_json::from_slice(&by_command.stdout).unwrap();
    assert_eq!(
        by_command["error"],
        message.replace(
            "The `clear_limits` tool with `\"account\": \"agy\"`",
            "`brigade capacity --clear agy`"
        ),
        "the same run read on the command line names the command"
    );
    assert_eq!(
        by_command["unreadable"],
        serde_json::Value::Null,
        "how the run's directory keeps the cause isn't part of the reply"
    );

    let (unknown, failed) = mcp.call("clear_limits", serde_json::json!({ "account": "nope" }));
    assert!(failed, "{unknown}");
    assert_eq!(unknown["error"]["kind"], "no_such_account");
    assert_eq!(
        format!("brigade: {}\n", unknown["error"]["message"].as_str().unwrap()),
        stderr(&sandbox.brigade(&["capacity", "--clear", "nope"])),
        "the tool refuses an unknown account as the command does"
    );

    let (cleared, failed) = mcp.call("clear_limits", serde_json::json!({ "account": "agy" }));
    assert!(!failed, "{cleared}");
    assert_eq!(cleared["cleared"]["outcome"], "replaced");
    assert_eq!(cleared["cleared"]["file"], file.to_str().unwrap());
    let (agents, failed) = mcp.call("agents", serde_json::json!({}));
    assert!(!failed, "{agents}");

    break_state();
    let by_command = sandbox.brigade(&["capacity", "--clear", "agy", "--json"]);
    assert!(by_command.status.success(), "{}", stderr(&by_command));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&by_command.stdout).unwrap(),
        cleared,
        "the command's --json is what the tool returns"
    );
}

#[test]
fn json_is_refused_with_prune() {
    let sandbox = Sandbox::new();
    assert!(sandbox.brigade(&["run", "sol", "go"]).status.success());
    let refused = sandbox.brigade(&["runs", "--prune", "--json"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        stderr(&refused).contains("cannot be used with '--json'"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(run_rows(&sandbox).len(), 1, "the refused prune deleted nothing");
    assert_eq!(
        stdout(&sandbox.brigade(&["runs", "--prune"])),
        "deleted 1 finished run\n"
    );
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

fn account_json(sandbox: &Sandbox, name: &str) -> serde_json::Value {
    let report = json_of(&sandbox.brigade(&["capacity", "--json"]));
    let accounts = report["accounts"].as_array().unwrap();
    accounts
        .iter()
        .find(|a| a["account"] == name)
        .unwrap_or_else(|| panic!("no {name} in {report}"))
        .clone()
}

#[test]
fn a_local_agent_takes_what_the_roster_says_of_the_model_its_server_serves() {
    let sandbox = Sandbox::new();
    let models = sandbox.root().join("models.json");
    fs::write(&models, r#"{"data":[{"id":"lab-model-a","object":"model"}]}"#).unwrap();
    sandbox.user_roster(&format!(
        r#"
[benchmark_sources.aa-local]
name = "Artificial Analysis, full-precision weights"
url = "https://artificialanalysis.ai/models/lab-model-a"
read = "2026-11-27"

[[served_model]]
id = "lab-model-a"
description = "Lab Model A"
best_for = "private, simple or high-volume work"
benchmark = {{ source = "aa-local", intelligence = 28 }}

[[account]]
name = "local"
models_url = "file://{}"

[[account.agent]]
name = "lab-claude"
harness = "claude"
model = "local"
description = "The local model"
"#,
        models.display()
    ));

    let before = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        before.contains("lab-claude: The local model.\n  local account:"),
        "nothing known before a refresh: {before}"
    );

    let refreshed = sandbox.brigade(&["capacity", "--refresh"]);
    assert!(
        stdout(&refreshed).contains("local (lab-claude): free, 0 running, serving lab-model-a"),
        "{}",
        stdout(&refreshed)
    );
    let listed = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        listed.contains("Scores (aa-local): Artificial Analysis, full-precision weights (https://"),
        "{listed}"
    );
    assert!(
        listed
            .contains("lab-claude: Lab Model A. Best for private, simple or high-volume work. Scores 28 (aa-local).\n"),
        "{listed}"
    );
    assert!(
        listed.contains("(local, the harness's default effort, from your roster, serving lab-model-a): free\n"),
        "{listed}"
    );
    let local = agent_json(&sandbox, "lab-claude");
    assert_eq!(local["served_model"], "lab-model-a");
    assert_eq!(local["description"], "Lab Model A");
    assert_eq!(local["benchmark"]["intelligence"], 28.0);
    assert_eq!(local["benchmark"]["source"]["key"], "aa-local");
    assert_eq!(local["routes"][0]["serving"][0], "lab-model-a");

    fs::write(&models, r#"{"data":[{"id":"lab-model-b"}]}"#).unwrap();
    sandbox.brigade(&["capacity", "--refresh"]);
    let switched = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        switched.contains("lab-claude: The local model.\n"),
        "a model with no entry leaves the agent as the roster has it: {switched}"
    );
    assert!(switched.contains(", serving lab-model-b)"), "{switched}");

    // A server listing several models doesn't say which one runs.
    fs::write(&models, r#"{"data":[{"id":"lab-model-b"},{"id":"lab-model-a"}]}"#).unwrap();
    sandbox.brigade(&["capacity", "--refresh"]);
    let several = stdout(&sandbox.brigade(&["agents"]));
    assert!(several.contains("lab-claude: The local model.\n"), "{several}");
    assert!(several.contains(", serving lab-model-b, lab-model-a)"), "{several}");

    // A failed read forgets what the server served before.
    fs::write(&models, r#"{"data":[{"id":"lab-model-a"}]}"#).unwrap();
    sandbox.brigade(&["capacity", "--refresh"]);
    fs::remove_file(&models).unwrap();
    let failed = sandbox.brigade(&["capacity", "--refresh"]);
    assert!(
        stderr(&failed).contains("couldn't read which models the local account serves"),
        "{}",
        stderr(&failed)
    );
    let forgotten = stdout(&sandbox.brigade(&["agents"]));
    assert!(forgotten.contains("lab-claude: The local model.\n"), "{forgotten}");
    assert!(!forgotten.contains("serving"), "{forgotten}");
}

#[test]
fn a_refresh_names_the_account_an_unset_variable_stops_once() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
        [[account]]
        name = "lab"
        harness = "claude"
        models_url = "${LAB_SERVER}/v1/models"
        env = { ANTHROPIC_BASE_URL = "$LAB_SERVER" }
        "#,
    );
    let refreshed = stderr(&sandbox.brigade(&["capacity", "--refresh"]));
    let failures: Vec<&str> = refreshed.lines().filter(|line| line.contains("lab account")).collect();
    assert_eq!(
        failures,
        [
            "brigade: couldn't read which models the lab account serves: the lab account's models_url needs \
             $LAB_SERVER, which isn't set",
            "brigade: couldn't read the lab account's usage: the lab account needs $LAB_SERVER, which isn't set",
        ],
        "each line says what the refresh left unread"
    );
}

#[test]
fn refresh_reads_only_accounts_whose_harness_reports_usage() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(MUSE_ROSTER);
    let refreshed = sandbox.brigade(&["capacity", "--refresh"]);
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    assert_eq!(stderr(&refreshed), "", "a custom harness has no usage to read");
    assert_eq!(calls(&sandbox, "muse-code"), 0);
    assert!(
        stdout(&refreshed).contains("  Current week (all models): 37% used"),
        "the built-in accounts are still read: {}",
        stdout(&refreshed)
    );
}

/// Puts `script` on the sandbox's PATH as `program`, in place of any fake there.
fn stand_in(sandbox: &Sandbox, program: &str, script: &str) {
    let path = sandbox.root().join("bin").join(program);
    if path.exists() {
        fs::remove_file(&path).unwrap();
    }
    fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// What `capacity --refresh` couldn't read: each account, with its message.
fn refresh_failures(sandbox: &Sandbox) -> Vec<(String, String)> {
    let report = json_of(&sandbox.brigade(&["capacity", "--refresh", "--json"]));
    let text = |value: &serde_json::Value| value.as_str().unwrap().to_string();
    report["refresh_failures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|failure| (text(&failure["account"]), text(&failure["message"])))
        .collect()
}

#[test]
fn a_usage_read_that_fails_says_what_the_harness_said() {
    let sandbox = Sandbox::new();
    for harness in ["claude", "codex", "agy"] {
        stand_in(
            &sandbox,
            harness,
            &format!("echo 'Error: not logged in, run {harness} login' >&2; exit 1\n"),
        );
    }
    let said = |harness: &str| {
        (
            harness.to_string(),
            format!(
                "couldn't read the {harness} account's usage: `{harness}` failed: Error: not logged in, run \
                 {harness} login"
            ),
        )
    };
    assert_eq!(refresh_failures(&sandbox), ["claude", "codex", "agy"].map(said));
}

#[test]
fn an_agy_group_that_doesnt_say_its_models_is_a_refresh_failure_and_holds_no_run() {
    let sandbox = Sandbox::new();
    let used_up = include_str!("fixtures/agy/used-up-usage.stdout");
    let unnamed = used_up.replace(
        "Models within this group: Claude Opus 5.5",
        "Models within this group - Claude Opus 5.5",
    );
    assert_ne!(unnamed, used_up);
    fs::write(sandbox.root().join("usage"), unnamed).unwrap();
    stand_in(&sandbox, "agy", "cat \"$HOME/usage\"\n");

    let failures = refresh_failures(&sandbox);
    let agy = account_json(&sandbox, "agy");
    assert_eq!(agy["state"], "free", "{agy}");
    let failed: Vec<&str> = failures.iter().map(|(account, _)| account.as_str()).collect();
    assert_eq!(failed, ["agy"]);
    assert!(failures[0].1.contains("Claude and GPT models"), "{failures:?}");
}

#[test]
fn a_refresh_reads_usage_and_model_servers_at_the_same_time() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"claude\"\nharness = \"claude\"\nagents = [\"opus\"]\n\
         models_url = \"http://models.invalid/v1/models\"\n",
    );
    // Each read finishes only once the other has started, and gives up on it
    // in the end.
    let meet = |own: &str, other: &str, print: &str| {
        format!(
            "touch \"$HOME/{own}\"\n\
             left=400\n\
             until [ -e \"$HOME/{other}\" ]; do\n\
             left=$((left - 1))\n\
             if [ $left = 0 ]; then echo 'no {other}' >&2; exit 1; fi\n\
             sleep 0.05\n\
             done\n\
             echo '{print}'\n"
        )
    };
    let usage = "Current week (all models): 37% used · resets Dec 2, 2am";
    stand_in(&sandbox, "claude", &meet("usage-read", "models-read", usage));
    let models = r#"{"data":[{"id":"example-model-30b"}]}"#;
    stand_in(&sandbox, "curl", &meet("models-read", "usage-read", models));

    assert_eq!(refresh_failures(&sandbox), []);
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
time.sleep(60)
' > /dev/null 2>&1 &
until [ -e "$HOME/away" ]; do sleep 0.05; done
"#;

fn away_is_gone(sandbox: &Sandbox) -> bool {
    let away = await_pid(&sandbox.root().join("away"));
    eventually(Duration::from_secs(10), || !is_alive(away))
}

#[test]
fn a_usage_read_stops_a_child_its_harness_started_in_a_session_of_its_own() {
    let sandbox = Sandbox::new();
    // An app server goes on running after its reply.
    stand_in(
        &sandbox,
        "codex",
        &format!(
            "{START_AWAY}head -n 3 > /dev/null\necho '{{\"id\":2,\"result\":{{\"rateLimitsByLimitId\":{{}}}}}}'\nwait\n"
        ),
    );
    assert_eq!(refresh_failures(&sandbox), []);
    assert!(away_is_gone(&sandbox), "it outlived the read");
}

#[test]
fn a_usage_read_stops_a_child_left_in_its_own_session_by_a_harness_that_exits() {
    let sandbox = Sandbox::new();
    // Only claude is read, so every listing is of its processes.
    sandbox.user_roster(
        "[[account]]\nname = \"codex\"\nenabled = false\n\n[[account]]\nname = \"agy\"\nenabled = false\n",
    );
    stand_in(
        &sandbox,
        "ps",
        "PATH=${PATH#*:} ps \"$@\"\ncode=$?\necho >> \"$HOME/listed\"\nexit $code\n",
    );
    // The first listing to finish from here on may have begun before the child
    // was there; the one after it didn't.
    stand_in(
        &sandbox,
        "claude",
        &format!(
            "touch \"$HOME/listed\"\n{START_AWAY}\
             listed() {{ wc -l < \"$HOME/listed\"; }}\n\
             enough=$(($(listed) + 2))\n\
             left=400\n\
             while [ $(listed) -lt $enough ] && [ $left -gt 0 ]; do left=$((left - 1)); sleep 0.05; done\n\
             echo 'Current week (all models): 37% used · resets Dec 2, 2am'\n"
        ),
    );
    assert_eq!(refresh_failures(&sandbox), []);
    assert!(away_is_gone(&sandbox), "it outlived the read");
}

#[test]
fn every_route_a_run_leaves_behind_is_listed() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n\n[fallbacks]\nopus = \"sol\"\n",
    );
    let output = sandbox
        .command(&["run", "opus", "--json", "go"])
        .env("FAKE_LIMIT", "claude agy")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(ran_on(&view), ("sol", "codex"));
    assert_eq!(left_behind(&view), [("claude", "limited"), ("agy", "limited")]);
    let said = |hop: usize| view["run"]["fell_back_from"][hop]["message"].as_str().unwrap();
    assert!(said(0).starts_with("You've hit your session limit"), "{view}");
    assert!(said(1).starts_with("Your AI credits"), "{view}");

    let resume = sandbox.brigade(&["run", "opus", "--resume", "s-1", "go"]);
    assert!(
        stderr(&resume)
            .contains("opus is offered by the claude and agy accounts; say which one the session is on with --account"),
        "{}",
        stderr(&resume)
    );
}

/// opus on claude, which takes one run at a time, then on agy.
const OPUS_ON_FULL_CLAUDE_THEN_AGY: &str = r#"
[[account]]
name = "claude"
harness = "claude"
agents = ["fable", "opus", "sonnet"]
max_runs = 1

[[account]]
name = "agy"
harness = "agy"
agents = ["neon", "helium", "opus"]
"#;

/// The run's view once `ready` holds for it.
/// Waits until `cli` has been called `times` times, so that what's read next
/// isn't from before the last call.
fn await_calls(sandbox: &Sandbox, cli: &str, times: usize) {
    assert!(
        eventually(Duration::from_secs(15), || calls(sandbox, cli) == times),
        "{cli} was called {} times",
        calls(sandbox, cli)
    );
}

fn view_once(sandbox: &Sandbox, run: &str, ready: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
    let mut view = serde_json::Value::Null;
    assert!(
        eventually(Duration::from_secs(15), || {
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
        eventually(Duration::from_secs(15), || {
            fs::read_to_string(&log).is_ok_and(|text| text.contains("waiting: none of the run's routes has capacity"))
        }),
        "its worker never looked"
    );
}

/// The agent and account the run took last.
fn ran_on(view: &serde_json::Value) -> (&str, &str) {
    let named = |key: &str| view["run"][key].as_str().unwrap_or_else(|| panic!("{view}"));
    (named("agent"), named("account"))
}

fn left_behind(view: &serde_json::Value) -> Vec<(&str, &str)> {
    view["run"]["fell_back_from"]
        .as_array()
        .map(|left| {
            left.iter()
                .map(|hop| (hop["account"].as_str().unwrap(), hop["why"].as_str().unwrap()))
                .collect()
        })
        .unwrap_or_default()
}

/// Changes an account's stored state the way brigade writes it, in one step.
fn edit_account(sandbox: &Sandbox, account: &str, edit: impl FnOnce(&mut AccountState)) {
    let path = sandbox.root().join(format!("state/brigade/accounts/{account}.json"));
    let mut state = match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap(),
        Err(_) => AccountState::default(),
    };
    edit(&mut state);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let staged = path.with_extension("edit");
    fs::write(&staged, serde_json::to_string(&state).unwrap()).unwrap();
    fs::rename(staged, path).unwrap();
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

#[test]
fn a_run_that_passes_a_limited_and_a_full_route_records_both_and_waits_for_the_full_one() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "agy"
harness = "agy"
agents = ["neon", "helium", "opus"]
max_runs = 1

[[account]]
name = "claude-work"
harness = "claude"
agents = ["opus"]
"#,
    );
    let limited = sandbox
        .command(&["run", "sonnet", "go"])
        .env("FAKE_LIMIT", "claude")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4), "{}", stderr(&limited));
    let filler = detach_with(&sandbox, &["neon", "go"], &[("FAKE_SLEEP", "30")]).id;
    sandbox.harness_pid("agy");

    // claude is limited and agy full, so opus runs on claude-work, which hits
    // a limit too.
    let run = detach_with(&sandbox, &["opus", "go"], &[("FAKE_LIMIT", "claude")]).id;
    let view = view_once(&sandbox, &run, |view| {
        calls(&sandbox, "claude") == 2 && view["status"] == "waiting"
    });
    assert_eq!(
        left_behind(&view),
        [("claude", "limited"), ("agy", "full"), ("claude-work", "limited")],
        "{view}"
    );
    assert_eq!(view["waiting_for"]["account"], "agy", "{view}");
    assert_eq!(view["waiting_for"]["state"], "full", "{view}");
    let text = stdout(&sandbox.brigade(&["wait", &run, "--timeout", "0"]));
    assert!(
        text.contains(&format!(
            "run {run} is still waiting for the agy account, which is already running as many as it takes (1)"
        )),
        "{text}"
    );
    assert_eq!(calls(&sandbox, "claude"), 2, "sonnet's limit, then opus on claude-work");

    // It counts and lists where it waits, not where it ran last.
    let waiting = stdout(&sandbox.brigade(&["runs", "--state", "waiting"]));
    assert!(
        waiting.lines().any(|row| row
            .split_whitespace()
            .take(4)
            .eq([run.as_str(), "opus", "agy", "waiting"])),
        "{waiting}"
    );
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains("agy (neon, helium, opus): full, 1 of 1 runs going, 1 waiting\n"),
        "{capacity}"
    );
    assert!(
        capacity
            .lines()
            .any(|line| line.starts_with("claude-work (opus): ") && !line.contains("waiting")),
        "{capacity}"
    );

    assert!(sandbox.brigade(&["cancel", &run]).status.success());
    assert!(sandbox.brigade(&["cancel", &filler]).status.success());
}

#[test]
fn a_route_passed_over_while_full_is_taken_once_it_has_a_slot() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(OPUS_ON_FULL_CLAUDE_THEN_AGY);
    let filler = detach_with(&sandbox, &["sonnet", "go"], &[("FAKE_SLEEP", "60")]).id;
    sandbox.harness_pid("claude");

    // claude is full, so opus runs on agy, hits its limit there, and waits
    // for claude's slot.
    let run = detach_with(&sandbox, &["opus", "go"], &[("FAKE_LIMIT", "agy")]).id;
    await_calls(&sandbox, "agy", 1);
    let view = view_once(&sandbox, &run, |view| view["status"] == "waiting");
    assert_eq!(left_behind(&view), [("claude", "full"), ("agy", "limited")]);

    assert!(sandbox.brigade(&["cancel", &filler]).status.success());
    let output = sandbox.brigade(&["wait", &run, "--json", "--timeout", "30"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(view["message"], "claude reply", "{view}");
    assert_eq!(left_behind(&view), [("claude", "full"), ("agy", "limited")]);
    assert_eq!(view["run"]["waited"]["on"], "slot", "{view}");
    assert_eq!(ran_on(&view), ("opus", "claude"));
    assert_eq!((calls(&sandbox, "claude"), calls(&sandbox, "agy")), (2, 1));
}

#[test]
fn a_route_passed_over_while_limited_is_taken_once_its_limit_resets() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n");
    let limited = sandbox
        .command(&["run", "sonnet", "go"])
        .env("FAKE_LIMIT", "claude")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4), "{}", stderr(&limited));

    // claude is limited, so opus runs on agy, hits its limit there too, and
    // waits them out.
    let run = detach_with(&sandbox, &["opus", "--wait", "go"], &[("FAKE_LIMIT", "agy")]).id;
    await_calls(&sandbox, "agy", 1);
    let view = view_once(&sandbox, &run, |view| view["status"] == "waiting");
    assert_eq!(left_behind(&view), [("claude", "limited"), ("agy", "limited")]);
    assert_eq!(
        (&view["waiting_for"]["account"], &view["waiting_for"]["state"]),
        (&"claude".into(), &"limited".into()),
        "{view}"
    );

    // Its reset time comes, once its worker has looked and found it limited.
    await_look(&sandbox, &run);
    pass_reset(&sandbox, "claude");
    let output = sandbox.brigade(&["wait", &run, "--json", "--timeout", "30"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(view["message"], "claude reply", "{view}");
    assert_eq!(view["run"]["waited"]["on"], "limit_reset", "{view}");
    assert_eq!(ran_on(&view), ("opus", "claude"));
    assert_eq!((calls(&sandbox, "claude"), calls(&sandbox, "agy")), (2, 1));
}

#[test]
fn a_run_that_hits_a_limit_with_every_other_route_limited_names_them() {
    let sandbox = Sandbox::new();
    let limited = sandbox
        .command(&["run", "sonnet", "go"])
        .env("FAKE_LIMIT", "claude")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4), "{}", stderr(&limited));

    let hit = sandbox
        .command(&["run", "sol", "--fallback", "opus", "--json", "go"])
        .env("FAKE_LIMIT", "codex")
        .output()
        .unwrap();
    assert_eq!(hit.status.code(), Some(4), "{}", stderr(&hit));
    let view = json_of(&hit);
    assert_eq!(
        (&view["run"]["account"], &view["ran"]),
        (&"codex".into(), &true.into()),
        "{view}"
    );
    assert_eq!(left_behind(&view), [("claude", "limited")]);
    assert_eq!(view["run"]["fell_back_from"][0]["agent"], "opus", "{view}");

    // Known to be limited now, so it doesn't run at all.
    let known = sandbox.brigade(&["run", "sol", "--fallback", "opus", "--json", "go"]);
    assert_eq!(known.status.code(), Some(4));
    let view = json_of(&known);
    assert_eq!(ran_on(&view), ("sol", "codex"));
    assert_eq!(view["ran"], false, "{view}");
    assert_eq!(left_behind(&view), [("claude", "limited")]);
    assert_eq!(calls(&sandbox, "codex"), 1);
}

#[test]
fn a_run_that_ends_limited_after_waiting_says_how_its_route_stands_then() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(OPUS_ON_FULL_CLAUDE_THEN_AGY);
    let filler = detach_with(&sandbox, &["sonnet", "go"], &[("FAKE_SLEEP", "60")]).id;
    sandbox.harness_pid("claude");
    let run = detach_with(&sandbox, &["opus", "go"], &[("FAKE_LIMIT", "agy")]).id;
    await_look(&sandbox, &run);

    // Later, agy's backoff has run out and another run is trying it, and
    // claude is limited too, so the run ends.
    run_out_backoffs(&sandbox, "agy", Some(&filler));
    edit_account(&sandbox, "claude", |state| {
        state.limit = Some(Limit {
            since: now(),
            last_hit: now(),
            message: "You've hit your session limit".into(),
            reset: Reset::At(now() + 3600),
        });
    });
    let ended = sandbox.brigade(&["wait", &run, "--json", "--timeout", "30"]);
    let view = json_of(&ended);
    assert_eq!(
        (&view["status"], &view["ran"]),
        (&"limited".into(), &true.into()),
        "{view}"
    );
    assert_eq!(view["probe"], filler.as_str(), "{view}");
    assert!(view.get("retry_at").is_none(), "its backoff ran out: {view}");
    let text = stderr(&sandbox.brigade(&["wait", &run]));
    assert!(text.contains(&format!("[brigade] run {filler} is trying ")), "{text}");
    assert!(sandbox.brigade(&["cancel", &filler]).status.success());
}

#[test]
fn a_route_the_run_hits_a_limit_on_twice_is_listed_once() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "agy"
harness = "agy"
agents = ["neon", "helium", "opus"]

[[account]]
name = "claude-work"
harness = "claude"
agents = ["opus"]
max_runs = 1
"#,
    );
    let filler = detach_with(
        &sandbox,
        &["opus", "--account", "claude-work", "go"],
        &[("FAKE_HOLD", "1")],
    )
    .id;
    sandbox.harness_pid("claude");

    // opus hits a limit on claude, then on agy, and waits for claude-work.
    let run = detach_with(&sandbox, &["opus", "go"], &[("FAKE_LIMIT", "claude agy")]).id;
    await_look(&sandbox, &run);
    // claude's limit resets, and opus hits it there again.
    pass_reset(&sandbox, "claude");
    await_calls(&sandbox, "claude", 3);
    let view = view_once(&sandbox, &run, |view| view["status"] == "waiting");
    assert_eq!(left_behind(&view), [("claude", "limited"), ("agy", "limited")]);
    assert_eq!(view["run"]["waited"]["on"], "limit_reset", "{view}");

    assert!(sandbox.brigade(&["cancel", &run]).status.success());
    let view = json_of(&sandbox.brigade(&["wait", &run, "--json"]));
    assert_eq!(left_behind(&view), [("claude", "limited"), ("agy", "limited")]);
    assert!(sandbox.brigade(&["cancel", &filler]).status.success());
}

#[test]
fn rosters_that_cant_work_are_refused() {
    let sandbox = Sandbox::new();
    for (roster, problem) in [
        (
            "[[account]]\nname = \"a\"\n[[account]]\nname = \"a\"\n",
            "account `a` is defined twice",
        ),
        (
            "[[account]]\nname = \"x\"\nharness = \"codex\"\n[[account.agent]]\nname = \"opus\"\nmodel = \"m\"\ndescription = \"imposter\"\n",
            "agent `opus` has a catalog agent's name",
        ),
        (
            "[[catalog]]\nname = \"z\"\ndescription = \"z\"\nmodels = { agy = \"m\" }\nefforts = { agy = [\"ultra\"] }\n",
            "agent `z` takes effort `ultra` in agy",
        ),
        (
            "[[catalog]]\nname = \"z\"\ndescription = \"z\"\nmodels = { agy = \"m\" }\nbenchmark = { source = \"aa\", intelligence = 1000 }\n",
            "agent `z` scores 1000, outside 0 to 100",
        ),
        (
            "[[catalog]]\nname = \"z\"\ndescription = \"z\"\nmodels = { agy = \"m\" }\nbenchmark = { source = \"nope\", intelligence = 1 }\n",
            "has a benchmark from `nope`, which isn't a benchmark source",
        ),
        (
            "[benchmark_sources.mine]\nname = \"m\"\nurl = \"u\"\nread = \"yesterday\"\n",
            "benchmark source `mine` was read on `yesterday`",
        ),
        (
            "[benchmark_sources.mine]\nname = \"m\"\nurl = \"u\"\nread = \"2026-13-45\"\n",
            "benchmark source `mine` was read on `2026-13-45`",
        ),
        (
            "[benchmark_sources.mine]\nname = \"m\"\nurl = \"u\"\nread = \"2026-11-27\"\n\n[[served_model]]\nid = \"m-1\"\nbenchmark = { source = \"mine\", intelligence = 101 }\n",
            "served model `m-1` scores 101, outside 0 to 100",
        ),
    ] {
        sandbox.user_roster(roster);
        let listed = sandbox.brigade(&["agents"]);
        assert!(!listed.status.success(), "{roster}");
        assert!(stderr(&listed).contains(problem), "{}", stderr(&listed));
    }
}

#[test]
fn a_read_only_run_inside_a_worktree_leaves_its_changes_uncommitted() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let first = sandbox
        .command(&["run", "helium", "--write", "--worktree", "start"])
        .env("FAKE_WRITE", "made.txt")
        .output()
        .unwrap();
    assert!(first.status.success(), "{}", stderr(&first));
    let worktree = PathBuf::from(sandbox.call("agy", "cwd").trim());
    let head = sandbox.git_in(&worktree, &["rev-parse", "HEAD"]);
    fs::write(worktree.join("draft.txt"), "in progress\n").unwrap();

    let review = sandbox
        .command(&["run", "helium", "review", "it"])
        .current_dir(&worktree)
        .output()
        .unwrap();
    assert!(review.status.success(), "{}", stderr(&review));
    assert_eq!(sandbox.git_in(&worktree, &["rev-parse", "HEAD"]), head);
    assert!(
        sandbox
            .git_in(&worktree, &["status", "--porcelain"])
            .contains("draft.txt")
    );
}

#[test]
fn words_in_the_task_that_look_like_options_stay_words() {
    let sandbox = Sandbox::new();
    let output = sandbox.brigade(&["run", "sol", "explain", "the", "--write", "flag"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let args = sandbox.args("codex");
    assert!(args.windows(2).any(|w| w == ["-s", "read-only"]), "{args:?}");
    assert!(sandbox.call("codex", "stdin").ends_with("explain the --write flag"));
}

#[test]
fn resuming_a_run_keeps_the_requested_session() {
    for agent in ["opus", "sol", "neon"] {
        let sandbox = Sandbox::new();
        let output = sandbox.brigade(&["run", agent, "--resume", "prior-session", "--json", "carry on"]);
        assert!(output.status.success(), "{agent}: {}", stderr(&output));
        let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["session"], "prior-session", "{agent}: {reply}");
    }
}

#[test]
fn a_resume_that_comes_back_as_a_new_session_fails() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "neon", "--resume", "conv-gone", "carry", "on"])
        .env("FAKE_NEW_SESSION", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("didn't continue session conv-gone; it started session new-agy-session instead"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn the_continue_line_quotes_a_cwd_with_spaces() {
    let sandbox = Sandbox::new();
    let dir = sandbox.work().join("my project");
    fs::create_dir_all(&dir).unwrap();
    let output = sandbox.brigade(&["run", "opus", "--cwd", dir.to_str().unwrap(), "look"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains(&format!("--cwd '{}'", dir.display())),
        "{}",
        stdout(&output)
    );
}

#[test]
fn a_cwd_that_is_a_file_is_refused_before_anything_runs() {
    let sandbox = Sandbox::new();
    let file = sandbox.work().join("notes.txt");
    fs::write(&file, "x").unwrap();
    let output = sandbox.brigade(&["run", "opus", "--cwd", file.to_str().unwrap(), "look"]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("it isn't a directory"), "{}", stderr(&output));
    assert!(!sandbox.root().join("calls/claude").exists());
}

#[test]
fn a_failed_run_still_names_the_session_its_harness_started() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "sol", "job"])
        .env("FAKE_LIMIT", "codex")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert!(
        stderr(&output).contains("[brigade] its Codex session is codex-thread"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_session_left_on_a_route_the_run_moved_on_from_names_that_route() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(&format!("{MUSE_ROSTER}\n[fallbacks]\nsol = \"muse\"\n"));
    // sol's limit leaves a Codex session; muse then fails without one.
    let output = sandbox
        .command(&["run", "sol", "--json", "job"])
        .env("FAKE_LIMIT", "codex")
        .env("FAKE_CASE", "no-such-case")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(
        (&view["status"], &view["run"]["account"]),
        (&"failed".into(), &"muse".into()),
        "{view}"
    );
    assert_eq!(
        view["run"]["harness_session"],
        serde_json::json!({ "id": "codex-thread", "agent": "sol", "account": "codex" }),
        "{view}"
    );
    let id = view["run"]["id"].as_str().unwrap();
    let text = stderr(&sandbox.brigade(&["wait", id]));
    assert!(
        text.contains("[brigade] its Codex session on the codex account is codex-thread\n"),
        "{text}"
    );
}

#[test]
fn a_run_that_falls_back_keeps_each_harnesss_logs() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n");
    let output = sandbox
        .command(&["run", "opus", "--json", "job"])
        .env("FAKE_LIMIT", "claude")
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "done", "{value}");
    let dir = sandbox
        .root()
        .join("state/brigade/runs")
        .join(value["run"]["id"].as_str().unwrap());
    assert!(
        fs::read_to_string(dir.join("stdout.1.log"))
            .unwrap()
            .contains("rate_limit")
    );
    assert!(
        fs::read_to_string(dir.join("stdout.log"))
            .unwrap()
            .contains("agy reply")
    );
}

#[test]
fn cancelling_a_finished_run_says_so_and_exits_with_its_outcome() {
    let sandbox = Sandbox::new();
    let done = sandbox.brigade(&["run", "opus", "--json", "job"]);
    let id = json_of(&done)["run"]["id"].as_str().unwrap().to_string();
    let output = sandbox.brigade(&["cancel", &id]);
    assert_eq!(output.status.code(), Some(0));
    assert!(
        stderr(&output).contains("had already finished, so there was nothing to cancel"),
        "{}",
        stderr(&output)
    );
    assert!(stdout(&output).starts_with("claude reply"));

    let limited = sandbox
        .command(&["run", "neon", "--json", "job"])
        .env("FAKE_LIMIT", "agy")
        .output()
        .unwrap();
    let id = json_of(&limited)["run"]["id"].as_str().unwrap().to_string();
    let output = sandbox.brigade(&["cancel", &id]);
    assert_eq!(output.status.code(), Some(4), "a limited run's own exit code");
    let view = json_of(&sandbox.brigade(&["cancel", &id, "--json"]));
    assert_eq!(
        (&view["cancel"], &view["status"]),
        (&"already_finished".into(), &"limited".into()),
        "{view}"
    );
}

#[test]
fn prune_deletes_finished_runs_and_run_dirs_are_private() {
    let sandbox = Sandbox::new();
    assert!(sandbox.brigade(&["run", "opus", "job"]).status.success());
    let runs = sandbox.root().join("state/brigade/runs");
    let dir = fs::read_dir(&runs).unwrap().next().unwrap().unwrap().path();
    assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);

    assert_eq!(pruned_runs(&sandbox), 1);
    assert_eq!(fs::read_dir(&runs).unwrap().count(), 0);
}

#[test]
fn a_sigterm_or_a_closed_terminal_cancels_a_foreground_run() {
    for (signal, reason) in [
        (libc::SIGTERM, "because brigade was told to stop (SIGTERM)"),
        (libc::SIGHUP, "because its terminal closed (SIGHUP)"),
    ] {
        let sandbox = Sandbox::new();
        let child = sandbox
            .command(&["run", "opus", "job"])
            .env("FAKE_SLEEP", "30")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let harness = sandbox.harness_pid("claude");
        unsafe {
            libc::kill(child.id() as i32, signal);
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            stderr(&output).contains(&format!("was cancelled {reason}")),
            "{}",
            stderr(&output)
        );
        assert_eq!(output.status.code(), Some(128 + signal));
        assert!(!is_alive(harness), "the harness outlived signal {signal}");
    }
}

#[test]
fn a_run_whose_worker_died_has_what_it_left_running_stopped() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["astra", "job"],
        &[("FAKE_SLEEP", "30"), ("FAKE_DETACHED_CHILD", "1")],
    )
    .id;
    let detached = await_pid(&sandbox.root().join("calls/codex/detached-child"));
    await_in_saved_tree(&sandbox, &id, detached);
    kill_worker(&sandbox, &id);
    assert!(is_alive(detached));

    let waited = sandbox.brigade(&["wait", &id]);
    assert!(
        stderr(&waited).contains("brigade's worker process died before the run finished"),
        "{}",
        stderr(&waited)
    );
    assert!(
        eventually(Duration::from_secs(5), || !is_alive(detached)),
        "a command the harness started outlived its dead worker"
    );
}

/// Waits until the run's worker has saved its harness's process tree with
/// `pid` in it.
fn await_in_saved_tree(sandbox: &Sandbox, id: &str, pid: i32) {
    let saved_tree = sandbox.run_dir(id).join("tree.json");
    assert!(
        eventually(Duration::from_secs(10), || {
            fs::read(&saved_tree)
                .ok()
                .and_then(|json| serde_json::from_slice::<Vec<(i32, String)>>(&json).ok())
                .is_some_and(|tree| tree.iter().any(|(saved, _)| *saved == pid))
        }),
        "the worker never saved process {pid} in its tree"
    );
}

#[test]
fn a_harness_that_is_killed_has_what_it_started_stopped() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["astra", "job"],
        &[("FAKE_SLEEP", "30"), ("FAKE_DETACHED_CHILD", "1")],
    )
    .id;
    let detached = await_pid(&sandbox.root().join("calls/codex/detached-child"));
    await_in_saved_tree(&sandbox, &id, detached);
    let harness = sandbox.harness_pid("codex");
    assert_eq!(unsafe { libc::kill(harness, libc::SIGKILL) }, 0);

    let waited = sandbox.brigade(&["wait", &id]);
    assert!(
        stderr(&waited).contains("astra failed on the codex account: `codex` was killed by SIGKILL: "),
        "{}",
        stderr(&waited)
    );
    assert!(
        eventually(Duration::from_secs(5), || group_is_gone(harness)),
        "the command the harness was running outlived it"
    );
    assert!(
        eventually(Duration::from_secs(5), || !is_alive(detached)),
        "a command in its own session outlived the killed harness"
    );
}

#[test]
fn a_harness_that_exits_by_itself_leaves_what_it_detached() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["astra", "job"],
        &[("FAKE_HOLD", "1"), ("FAKE_DETACHED_CHILD", "1")],
    )
    .id;
    let detached = await_pid(&sandbox.root().join("calls/codex/detached-child"));
    await_in_saved_tree(&sandbox, &id, detached);

    sandbox.release("codex");
    assert!(sandbox.brigade(&["wait", &id]).status.success());
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        is_alive(detached),
        "such as a server the task asked the agent to leave running"
    );
    unsafe { libc::kill(detached, libc::SIGKILL) };
}

#[test]
fn a_run_inside_codexs_sandbox_is_refused_with_how_to_get_out() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "opus", "job"])
        .env("CODEX_SANDBOX", "seatbelt")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("require_escalated"), "{}", stderr(&output));
    assert!(!sandbox.root().join("calls/claude").exists());

    // Codex keeps this one for a command the user approved to run outside the sandbox.
    let escalated = sandbox
        .command(&["run", "opus", "job"])
        .env("CODEX_SANDBOX_NETWORK_DISABLED", "1")
        .output()
        .unwrap();
    assert!(escalated.status.success(), "{}", stderr(&escalated));
}

#[test]
fn a_failed_worktree_leaves_no_branch_behind() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let parent = sandbox.root().join("state/brigade/worktrees/work");
    fs::create_dir_all(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
    let output = sandbox.brigade(&["run", "helium", "--write", "--worktree", "build"]);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!output.status.success());
    assert_eq!(sandbox.git_in(&work, &["branch", "--list", "brigade/*"]), "");
}

#[test]
fn pruning_a_run_removes_the_worktree_it_left_unchanged() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let unchanged = sandbox.brigade(&["run", "helium", "--write", "--worktree", "look"]);
    assert!(unchanged.status.success(), "{}", stderr(&unchanged));
    let changed = sandbox
        .command(&["run", "helium", "--write", "--worktree", "--json", "build"])
        .env("FAKE_WRITE", "made.txt")
        .output()
        .unwrap();
    let branch = run_from_json(&changed).worktree.unwrap().branch;
    assert_eq!(
        sandbox
            .git_in(&work, &["branch", "--list", "brigade/*"])
            .lines()
            .count(),
        2
    );

    assert_eq!(pruned_runs(&sandbox), 2);
    let left = sandbox.git_in(&work, &["branch", "--list", "brigade/*"]);
    assert_eq!(left.lines().count(), 1, "{left}");
    assert_eq!(
        sandbox
            .git_in(&work, &["log", "--format=%s", &format!("main..{branch}")])
            .trim(),
        "build"
    );
}

#[test]
fn the_continue_line_quotes_a_model_the_shell_would_expand() {
    let sandbox = Sandbox::new();
    let output = sandbox.brigade(&["run", "opus", "--model", "sonnet[1m]", "look"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains(" --model 'sonnet[1m]'"), "{}", stdout(&output));
}

#[test]
fn a_misspelled_option_is_refused_rather_than_taken_as_the_task() {
    let sandbox = Sandbox::new();
    let output = sandbox.brigade_with_stdin(&["run", "sol", "--write", "--worktre"], "Fix the race.\n");
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("unexpected argument '--worktre'"),
        "{}",
        stderr(&output)
    );
    assert!(!sandbox.root().join("calls/codex").exists());
}

#[test]
fn an_agy_transport_error_naming_resource_exhausted_is_a_limit() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "neon", "job"])
        .env("FAKE_CASE", "transport-error")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
}

fn group_is_gone(group: i32) -> bool {
    unsafe { libc::killpg(group, 0) == -1 }
}

/// Kills a run's worker once it has noted its harness's pid, which a reaper
/// needs to find the harness.
fn kill_worker(sandbox: &Sandbox, id: &str) {
    let worker = await_pid(&sandbox.run_dir(id).join("pid"));
    await_pid(&sandbox.run_dir(id).join("harness.pid"));
    assert_eq!(unsafe { libc::kill(worker, libc::SIGKILL) }, 0);
    assert!(
        eventually(Duration::from_secs(5), || !is_alive(worker)),
        "worker {worker} survived"
    );
}

/// A detached run whose worker is killed once its harness has started the
/// sleep that outlives it.
fn lose_worker(sandbox: &Sandbox) -> (String, i32) {
    let id = detach_with(sandbox, &["astra", "job"], &[("FAKE_SLEEP", "30")]).id;
    let harness = sandbox.harness_pid("codex");
    await_pid(&sandbox.root().join("calls/codex/sleep"));
    kill_worker(sandbox, &id);
    assert!(!group_is_gone(harness), "the harness's sleep should outlive its worker");
    (id, harness)
}

#[test]
fn reaping_a_lost_run_stops_its_harnesss_whole_process_group() {
    let sandbox = Sandbox::new();
    let (id, harness) = lose_worker(&sandbox);
    sandbox.brigade(&["wait", &id]);
    assert!(
        eventually(Duration::from_secs(5), || group_is_gone(harness)),
        "a process in the harness's group outlived the reaping"
    );
}

/// As after a reboot, when pids are handed out again from the start.
#[test]
fn a_lost_run_whose_workers_pid_went_to_another_process_is_reaped() {
    let sandbox = Sandbox::new();
    let (id, _) = lose_worker(&sandbox);
    fs::write(sandbox.run_dir(&id).join("pid"), std::process::id().to_string()).unwrap();
    let waited = sandbox.brigade(&["wait", &id, "--timeout", "5"]);
    assert!(
        stderr(&waited).contains("brigade's worker process died before the run finished"),
        "{}",
        stderr(&waited)
    );
}

#[test]
fn concurrent_reapers_of_a_lost_worktree_run_record_one_outcome() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["astra", "--write", "--worktree", "job"],
        &[("FAKE_SLEEP", "30")],
    );
    let worktree = started.worktree.unwrap().path;
    let harness = sandbox.harness_pid("codex");
    // The harness itself dies with the worker, so what's left to stop is its child.
    await_pid(&sandbox.root().join("calls/codex/sleep"));
    kill_worker(&sandbox, &started.id);

    let reapers: Vec<Child> = (0..6)
        .map(|n| match n {
            0 => sandbox.command(&["cancel", &started.id]),
            _ => sandbox.command(&["wait", &started.id]),
        })
        .map(|mut reaper| reaper.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap())
        .collect();
    for mut reaper in reapers {
        reaper.wait().unwrap();
    }

    let view = json_of(&sandbox.brigade(&["wait", &started.id, "--json"]));
    assert_eq!(view["worktree"]["state"], "removed", "{view}");
    assert!(!worktree.exists());
    let error = view["error"].as_str().unwrap();
    assert!(error.contains("brigade stopped the"), "a later reaper's count: {error}");
    assert!(eventually(Duration::from_secs(5), || group_is_gone(harness)));
}

#[test]
fn a_lost_run_whose_directory_cant_be_written_still_has_its_harness_stopped() {
    let sandbox = Sandbox::new();
    let (id, harness) = lose_worker(&sandbox);
    let dir = sandbox.run_dir(&id);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    let waited = sandbox.brigade(&["wait", &id]);
    let stopped = eventually(Duration::from_secs(5), || group_is_gone(harness));
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(stopped, "the harness outlived the reaping: {}", stderr(&waited));
}

#[test]
fn an_outcome_that_cant_be_written_is_logged_and_the_reply_still_names_the_commit() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["helium", "--write", "--worktree", "job"],
        &[("FAKE_HOLD", "1"), ("FAKE_WRITE", "made.txt")],
    );
    let run_dir = sandbox.run_dir(&started.id);
    sandbox.harness_pid("agy");
    fs::create_dir_all(run_dir.join("result.json")).unwrap();
    sandbox.release("agy");

    let log = || fs::read_to_string(run_dir.join("worker.log")).unwrap();
    assert!(
        eventually(Duration::from_secs(20), || log()
            .contains("couldn't record the run's outcome: can't write")),
        "{}",
        log()
    );
    let waited = sandbox.brigade(&["wait", &started.id]);
    let err = stderr(&waited);
    let result = run_dir.join("result.json");
    assert!(err.contains(&format!("can't read {}: ", result.display())), "{err}");
    assert!(err.contains("[brigade] its changes are committed as "), "{err}");
}

#[test]
fn pruning_reaps_a_lost_run_nobody_waits_on() {
    let sandbox = Sandbox::new();
    let (_, harness) = lose_worker(&sandbox);
    assert_eq!(pruned_runs(&sandbox), 1);
    assert!(
        eventually(Duration::from_secs(5), || group_is_gone(harness)),
        "a process in the harness's group outlived pruning"
    );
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

fn json_of(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("not JSON ({e}): {}{}", stdout(output), stderr(output)))
}

#[test]
fn no_run_output_carries_a_routes_env_or_args() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(SECRET_ROSTER);

    let fell_back = sandbox
        .command(&["run", "sol", "--json", "go"])
        .env("FAKE_LIMIT", "codex")
        .output()
        .unwrap();
    assert!(fell_back.status.success(), "{}", stderr(&fell_back));
    let view = json_of(&fell_back);
    assert_eq!(view["status"], "done", "{view}");
    assert_eq!(view["run"]["agent"], "local-claude", "it took the fallback: {view}");
    assert_eq!(view["run"]["fell_back_from"][0]["agent"], "sol", "{view}");
    carries_no_secret("run --json on the fallback", &stdout(&fell_back));
    let finished = view["run"]["id"].as_str().unwrap().to_string();

    let waited = sandbox.brigade(&["wait", &finished, "--json"]);
    assert!(waited.status.success(), "{}", stderr(&waited));
    let view = json_of(&waited);
    assert_eq!(
        (&view["run"]["id"], &view["status"]),
        (&finished.as_str().into(), &"done".into())
    );
    carries_no_secret("wait --json", &stdout(&waited));

    let cancelled = sandbox.brigade(&["cancel", &finished, "--json"]);
    assert!(cancelled.status.success(), "{}", stderr(&cancelled));
    let view = json_of(&cancelled);
    assert_eq!(view["run"]["id"], finished.as_str(), "{view}");
    assert_eq!(
        (&view["status"], &view["cancel"]),
        (&"done".into(), &"already_finished".into())
    );
    carries_no_secret("cancel --json on a finished run", &stdout(&cancelled));

    // A run going on sol still has its fallback among its routes.
    let detached = sandbox
        .command(&["run", "--detach", "--json", "sol", "go"])
        .env("FAKE_SLEEP", "30")
        .output()
        .unwrap();
    assert!(detached.status.success(), "{}", stderr(&detached));
    let view = json_of(&detached);
    assert_eq!(
        (&view["run"]["agent"], &view["status"]),
        (&"sol".into(), &"running".into())
    );
    carries_no_secret("run --detach --json", &stdout(&detached));
    let going = view["run"]["id"].as_str().unwrap().to_string();

    let waited = sandbox.brigade(&["wait", &going, "--json", "--timeout", "0"]);
    assert_eq!(waited.status.code(), Some(3), "{}", stderr(&waited));
    let view = json_of(&waited);
    assert_eq!(view["run"]["id"], going.as_str(), "{view}");
    assert!(
        ["running", "waiting"].contains(&view["status"].as_str().unwrap()),
        "{view}"
    );
    carries_no_secret("wait --json on a run going", &stdout(&waited));

    let cancelled = sandbox.brigade(&["cancel", &going, "--json"]);
    assert!(cancelled.status.success(), "{}", stderr(&cancelled));
    let view = json_of(&cancelled);
    assert_eq!(view["run"]["id"], going.as_str(), "{view}");
    assert_eq!(
        (&view["status"], &view["cancel"]),
        (&"cancelled".into(), &"stopped".into())
    );
    carries_no_secret("cancel --json", &stdout(&cancelled));

    let listed = sandbox.brigade(&["runs", "--json"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let rows = json_of(&listed);
    let ids: BTreeSet<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, BTreeSet::from([finished.as_str(), going.as_str()]));
    carries_no_secret("runs --json", &stdout(&listed));
}

#[test]
fn no_mcp_result_or_event_carries_a_routes_env_or_args() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(SECRET_ROSTER);
    let mut server = sandbox.command(&[]);
    server.env("FAKE_LIMIT", "codex").env("FAKE_HOLD", "1");
    let mut mcp = Mcp::start(server);

    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(!failed, "{started}");
    assert_eq!(
        (&started["run"]["agent"], &started["status"]),
        (&"sol".into(), &"running".into())
    );
    carries_no_secret("the run tool", &started.to_string());
    let fell_back = started["run"]["id"].as_str().unwrap().to_string();
    let cursor = started["cursor"].as_str().unwrap().to_string();

    sandbox.release("codex");
    sandbox.release("claude");
    let (reply, failed) = mcp.call("wait", serde_json::json!({ "run": fell_back, "timeout": 30 }));
    assert!(!failed, "{reply}");
    assert_eq!(
        (&reply["run"]["id"], &reply["status"]),
        (&fell_back.as_str().into(), &"done".into())
    );
    assert_eq!(reply["run"]["agent"], "local-claude", "it took the fallback: {reply}");
    carries_no_secret("the wait tool", &reply.to_string());
    sandbox.hold_again("codex");
    sandbox.hold_again("claude");

    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(!failed, "{started}");
    let stopped = started["run"]["id"].as_str().unwrap().to_string();
    let (cancelled, failed) = mcp.call("cancel", serde_json::json!({ "run": stopped }));
    assert!(!failed, "{cancelled}");
    assert_eq!(cancelled["run"]["id"], stopped.as_str(), "{cancelled}");
    assert_eq!(
        (&cancelled["status"], &cancelled["cancel"]),
        (&"cancelled".into(), &"stopped".into())
    );
    carries_no_secret("the cancel tool", &cancelled.to_string());

    let (rows, failed) = mcp.call("runs", serde_json::json!({}));
    assert!(!failed, "{rows}");
    let ids: BTreeSet<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, BTreeSet::from([fell_back.as_str(), stopped.as_str()]));
    carries_no_secret("the runs tool", &rows.to_string());

    let mut cursor = cursor;
    let mut finished = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    while finished.len() < 2 && Instant::now() < deadline {
        let (next, failed) = mcp.call("next_event", serde_json::json!({ "cursor": cursor, "timeout": 10 }));
        assert!(!failed, "{next}");
        for event in next["events"].as_array().unwrap() {
            if event["name"] == "run_finished" {
                carries_no_secret("a run_finished event", &event.to_string());
                finished.push((event["data"]["run"].clone(), event["data"]["state"].clone()));
            }
        }
        cursor = next["cursor"].as_str().unwrap().to_string();
    }
    assert_eq!(
        finished,
        [
            (fell_back.as_str().into(), "done".into()),
            (stopped.as_str().into(), "cancelled".into())
        ]
    );
}

fn keys(value: &serde_json::Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("not an object: {value}"))
        .keys()
        .map(String::as_str)
        .collect()
}

#[test]
fn a_run_view_has_exactly_its_documented_fields() {
    let documented = BTreeSet::from([
        "id",
        "agent",
        "account",
        "harness",
        "model",
        "effort",
        "access",
        "cwd",
        "worktree",
        "started_at",
        "fell_back_from",
        "waited",
        "harness_session",
    ]);
    let sandbox = Sandbox::new();
    let started = sandbox.brigade(&["run", "--detach", "--json", "sol", "--effort", "high", "go"]);
    assert!(started.status.success(), "{}", stderr(&started));
    let started: serde_json::Value = serde_json::from_slice(&started.stdout).unwrap();
    assert_eq!(keys(&started), BTreeSet::from(["run", "status", "logs"]));
    assert_eq!(
        keys(&started["run"]),
        BTreeSet::from([
            "id",
            "agent",
            "account",
            "harness",
            "model",
            "effort",
            "access",
            "cwd",
            "started_at"
        ])
    );

    // A run in a worktree that moved to another route has the rest.
    sandbox.repo();
    sandbox.user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n");
    let moved = sandbox
        .command(&["run", "opus", "--write", "--worktree", "--json", "build"])
        .env("FAKE_LIMIT", "claude")
        .output()
        .unwrap();
    assert!(moved.status.success(), "{}", stderr(&moved));
    let moved: serde_json::Value = serde_json::from_slice(&moved.stdout).unwrap();
    let run = keys(&moved["run"]);
    assert!(run.is_subset(&documented), "{run:?}");
    assert_eq!(keys(&moved["run"]["worktree"]), BTreeSet::from(["path", "branch"]));
    assert_eq!(
        keys(&moved["run"]["fell_back_from"][0]),
        BTreeSet::from(["agent", "account", "harness", "why", "message"])
    );
    assert_eq!(moved["run"]["fell_back_from"][0]["harness"], "claude");
    assert_eq!(
        keys(&moved),
        BTreeSet::from(["run", "status", "session", "message", "logs", "worktree"])
    );
}

#[test]
fn a_limited_runs_view_has_the_fields_its_result_file_has() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "neon", "--json", "go"])
        .env("FAKE_LIMIT", "agy")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    let mut view: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let run_dir = sandbox.run_dir(view["run"]["id"].as_str().unwrap());
    let result: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run_dir.join("result.json")).unwrap()).unwrap();
    assert!(result["retry_at"].is_u64(), "{result}");
    assert!(result.get("until").is_none(), "agy gave no reset time: {result}");

    let view = view.as_object_mut().unwrap();
    view.remove("run");
    assert_eq!(view.remove("logs"), Some(run_dir.to_str().unwrap().into()));
    assert_eq!(serde_json::Value::Object(view.clone()), result);
}

#[test]
fn a_reply_without_a_session_leaves_the_session_out() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
        [[harness]]
        name = "plain"
        program = "muse-code"
        args = ["--model", "{model}"]

        [harness.output]
        format = "text"

        [[account]]
        name = "plain"
        harness = "plain"

        [[account.agent]]
        name = "plain"
        model = "plain-1"
        description = "A CLI that prints only its reply"
        "#,
    );
    let output = sandbox.brigade(&["run", "plain", "--json", "go"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let mut view = json_of(&output);
    assert_eq!(view["status"], "done", "{view}");
    let result_file = sandbox.run_dir(view["run"]["id"].as_str().unwrap()).join("result.json");
    let result: serde_json::Value = serde_json::from_str(&fs::read_to_string(result_file).unwrap()).unwrap();
    assert_eq!(keys(&result), BTreeSet::from(["status", "message"]));

    let view = view.as_object_mut().unwrap();
    view.remove("run");
    view.remove("logs");
    assert_eq!(serde_json::Value::Object(view.clone()), result);
}

/// A finished worktree run that changed nothing, and its worktree.
fn unchanged_worktree_run(sandbox: &Sandbox) -> (String, PathBuf) {
    let output = sandbox.brigade(&["run", "helium", "--write", "--worktree", "--json", "look"]);
    let run = run_from_json(&output);
    let path = run.worktree.unwrap().path;
    assert!(path.is_dir());
    (run.id, path)
}

#[test]
fn pruning_keeps_a_worktree_a_running_run_uses() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let (_, worktree) = unchanged_worktree_run(&sandbox);
    let id = detach_with(
        &sandbox,
        &["helium", "--write", "--cwd", worktree.to_str().unwrap(), "more"],
        &[("FAKE_SLEEP", "30")],
    )
    .id;
    assert!(
        eventually(Duration::from_secs(5), || run_state(&sandbox, &id) == "running"),
        "the follow-up run never started"
    );

    sandbox.brigade(&["runs", "--prune"]);
    assert!(worktree.is_dir(), "prune removed a worktree a running run is in");
    sandbox.brigade(&["cancel", &id]);
}

#[test]
fn continuing_a_run_past_its_week_keeps_the_worktree_it_runs_in() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let (id, worktree) = unchanged_worktree_run(&sandbox);
    age_run(&sandbox, &id, 8);

    let output = sandbox.brigade(&["run", "helium", "--write", "--cwd", worktree.to_str().unwrap(), "more"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(worktree.is_dir());
    assert!(
        !sandbox.root().join("state/brigade/runs").join(&id).exists(),
        "the old run is pruned"
    );
}

fn age_run(sandbox: &Sandbox, id: &str, days: u64) {
    let record = sandbox.run_dir(id).join("run.json");
    let mut value: serde_json::Value = serde_json::from_str(&fs::read_to_string(&record).unwrap()).unwrap();
    value["started_at"] = serde_json::json!(value["started_at"].as_u64().unwrap() - days * 24 * 60 * 60);
    fs::write(&record, value.to_string()).unwrap();
}

#[test]
fn a_worktree_left_unchanged_by_a_run_and_its_follow_up_goes_with_the_last_of_them() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let (id, worktree) = unchanged_worktree_run(&sandbox);
    let follow_up = sandbox.brigade(&["run", "helium", "--write", "--cwd", worktree.to_str().unwrap(), "more"]);
    assert!(follow_up.status.success(), "{}", stderr(&follow_up));
    age_run(&sandbox, &id, 8);
    sandbox.brigade(&["run", "opus", "unrelated"]);
    assert!(worktree.is_dir(), "the follow-up still uses it");

    sandbox.brigade(&["runs", "--prune"]);
    assert!(!worktree.exists());
    assert_eq!(sandbox.git_in(&work, &["branch", "--list", "brigade/*"]), "");
}

#[test]
fn pruning_keeps_a_worktree_whose_first_run_committed() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let first = sandbox
        .command(&["run", "helium", "--write", "--worktree", "--json", "build"])
        .env("FAKE_WRITE", "made.txt")
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    let worktree = PathBuf::from(value["run"]["worktree"]["path"].as_str().unwrap());
    sandbox.brigade(&["run", "helium", "--write", "--cwd", worktree.to_str().unwrap(), "look"]);
    sandbox.brigade(&["runs", "--prune"]);
    assert!(worktree.join("made.txt").exists(), "pruning deleted committed work");
}

#[test]
fn a_symlinked_state_dir_still_knows_its_worktrees() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let real = sandbox.root().join("state");
    fs::create_dir_all(&real).unwrap();
    let link = sandbox.root().join("state-link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let first = sandbox
        .command(&["run", "helium", "--write", "--worktree", "--json", "start"])
        .env("XDG_STATE_HOME", &link)
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    let branch = value["run"]["worktree"]["branch"].as_str().unwrap().to_string();
    let via_link = link
        .join("brigade/worktrees/work")
        .join(branch.trim_start_matches("brigade/"));

    let edit = sandbox
        .command(&["run", "helium", "--write", "--cwd", via_link.to_str().unwrap(), "edit"])
        .env("XDG_STATE_HOME", &link)
        .env("FAKE_WRITE", "edit.txt")
        .output()
        .unwrap();
    assert!(
        stdout(&edit).contains("its changes are committed as "),
        "{}",
        stdout(&edit)
    );
    assert_eq!(
        sandbox.git_in(&work, &["log", "--format=%s", "-1", &branch]).trim(),
        "edit"
    );
}

/// A `brigade mcp` session: requests go to its stdin, and each line it prints
/// is a response or a notification.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<serde_json::Value>,
    unread: Vec<serde_json::Value>,
    next_id: u64,
    /// The `_meta` every request carries, as a 2026-07-28 host sends it.
    meta: Option<serde_json::Value>,
}

/// How a host offers its roots.
#[derive(Clone, Copy)]
enum RootsOffer {
    Initialize,
    Meta,
}

/// How a host answers the server's `roots/list`.
enum RootsAnswer<'a> {
    Roots(&'a [&'a Path]),
    Error,
    Silence,
}

impl Mcp {
    fn start(mut command: Command) -> Mcp {
        let mut child = command
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if send.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        Mcp {
            child,
            stdin,
            lines,
            unread: Vec::new(),
            next_id: 1,
            meta: None,
        }
    }

    fn send(&mut self, message: serde_json::Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    /// The first unread message `wanted` picks, waiting up to `within`.
    fn next(&mut self, within: Duration, wanted: impl Fn(&serde_json::Value) -> bool) -> Option<serde_json::Value> {
        if let Some(at) = self.unread.iter().position(&wanted) {
            return Some(self.unread.remove(at));
        }
        let deadline = Instant::now() + within;
        while let Ok(message) = self
            .lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if wanted(&message) {
                return Some(message);
            }
            self.unread.push(message);
        }
        None
    }

    fn request(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let id = self.ask(method, params);
        self.next(Duration::from_secs(70), |m| m["id"] == id)
            .unwrap_or_else(|| panic!("no reply to {method}"))
    }

    /// Sends a request and returns its id.
    fn ask(&mut self, method: &str, mut params: serde_json::Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        if let Some(meta) = &self.meta {
            params["_meta"] = meta.clone();
        }
        self.send(serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    /// A tool's result, parsed from its text, and whether it's an error.
    fn call(&mut self, tool: &str, arguments: serde_json::Value) -> (serde_json::Value, bool) {
        let reply = self.request(
            "tools/call",
            serde_json::json!({ "name": tool, "arguments": arguments }),
        );
        Mcp::tool_result(&reply)
    }

    /// Opens the session as a host that offers its roots: in `initialize`
    /// before 2026-07-28, in each request's `_meta` since, as agy does.
    fn offer_roots(&mut self, offer: RootsOffer) {
        let capabilities = serde_json::json!({ "roots": { "listChanged": true } });
        let opened = match offer {
            RootsOffer::Initialize => {
                let initialized = self.request(
                    "initialize",
                    serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": capabilities,
                        "clientInfo": { "name": "example-host" },
                    }),
                );
                self.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
                initialized
            }
            RootsOffer::Meta => {
                self.meta = Some(serde_json::json!({
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": capabilities,
                    "io.modelcontextprotocol/clientInfo": { "name": "example-host" },
                }));
                self.request("server/discover", serde_json::json!({}))
            }
        };
        assert!(opened["result"].is_object(), "{opened}");
    }

    /// Calls `run`, answering the server's `roots/list` as `answer` says, and
    /// says whether the server asked.
    fn run_in_roots(&mut self, arguments: serde_json::Value, answer: RootsAnswer) -> (serde_json::Value, bool, bool) {
        let id = self.ask(
            "tools/call",
            serde_json::json!({ "name": "run", "arguments": arguments }),
        );
        let reply_or_ask = |m: &serde_json::Value| m["id"] == id || m["method"] == "roots/list";
        let mut message = self
            .next(Duration::from_secs(10), reply_or_ask)
            .expect("no reply to run");
        let asked = message["method"] == "roots/list";
        if asked {
            let reply = match answer {
                RootsAnswer::Roots(roots) => {
                    let roots: Vec<serde_json::Value> = roots
                        .iter()
                        .map(|root| serde_json::json!({ "uri": format!("file://{}", root.display()) }))
                        .collect();
                    Some(serde_json::json!({ "result": { "roots": roots } }))
                }
                RootsAnswer::Error => Some(serde_json::json!({ "error": { "code": -32603, "message": "no" } })),
                RootsAnswer::Silence => None,
            };
            if let Some(mut reply) = reply {
                reply["jsonrpc"] = serde_json::json!("2.0");
                reply["id"] = message["id"].clone();
                self.send(reply);
            }
            message = self
                .next(Duration::from_secs(10), |m| m["id"] == id)
                .expect("no reply to run");
        }
        let (result, failed) = Mcp::tool_result(&message);
        (result, failed, asked)
    }

    fn tool_result(reply: &serde_json::Value) -> (serde_json::Value, bool) {
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{reply}"));
        let value = serde_json::from_str(text).unwrap_or_else(|_| serde_json::json!(text));
        (value, reply["result"]["isError"] == true)
    }

    fn notification(&mut self, method: &str, within: Duration) -> Option<serde_json::Value> {
        self.next(within, |m| m["method"] == method)
    }

    /// Closes the server's stdin, as a host does when its session ends.
    fn close(&mut self) {
        self.stdin = None;
        let _ = self.child.wait();
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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

#[test]
fn a_roster_that_stops_loading_is_logged_by_the_server() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("");
    let log = sandbox.root().join("server.stderr");
    let mut command = sandbox.command(&[]);
    command.stderr(fs::File::create(&log).unwrap());
    let mut mcp = Mcp::start(command);
    let (listed, failed) = mcp.call("agents", serde_json::json!({}));
    assert!(!failed, "{listed}");

    sandbox.user_roster("[[broken");
    // next_event reconciles on each poll until its timeout.
    let (reply, failed) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 2 }));
    assert!(!failed, "{reply}");
    mcp.close();
    let stderr = fs::read_to_string(log).unwrap();
    assert_eq!(stderr.matches("config/brigade/roster.toml").count(), 1, "{stderr}");
}

#[test]
fn an_mcp_run_lives_while_its_server_does_and_its_end_comes_as_an_event() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server.env("BRIGADE_LEASE_SECS", "2").env("FAKE_HOLD", "1");
    let mut mcp = Mcp::start(server);
    let discovered = mcp.request(
        "server/discover",
        serde_json::json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } }),
    );
    assert_eq!(
        discovered["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/events"],
        serde_json::json!({})
    );

    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(!failed, "{started}");
    let run = started["run"]["id"].as_str().unwrap().to_string();
    let cursor = started["cursor"].as_str().unwrap().to_string();
    // Nobody waits on the run, yet it outlives its 2s lease: the server holds it.
    std::thread::sleep(Duration::from_secs(4));
    sandbox.release("codex");
    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": cursor, "timeout": 20 }));
    let event = &next["events"][0];
    assert_eq!(event["name"], "run_finished", "{next}");
    assert_eq!(event["data"]["run"], run.as_str());
    assert_eq!(event["data"]["state"], "done", "{next}");
    assert!(event["timestamp"].as_str().unwrap().ends_with('Z'), "{event}");
    let (reply, _) = mcp.call("wait", serde_json::json!({ "run": run }));
    assert_eq!(reply["status"], "done");
    assert_eq!(reply["message"], "codex reply");

    sandbox.hold_again("codex");
    let (later, _) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "task": "go", "cwd": sandbox.work().display().to_string() }),
    );
    let later = later["run"]["id"].as_str().unwrap().to_string();
    assert!(
        eventually(Duration::from_secs(15), || run_state(&sandbox, &later) == "running"),
        "the second run never started"
    );
    mcp.close();
    assert!(
        eventually(Duration::from_secs(10), || run_state(&sandbox, &later) == "cancelled"),
        "a run outlived the session that started it"
    );
}

#[test]
fn an_mcp_run_without_a_cwd_starts_in_the_one_root_its_host_offers() {
    for offer in [RootsOffer::Initialize, RootsOffer::Meta] {
        let sandbox = Sandbox::new();
        let plugin = sandbox.root().join("plugin");
        fs::create_dir_all(&plugin).unwrap();
        let mut server = sandbox.command(&[]);
        server.current_dir(&plugin);
        let mut mcp = Mcp::start(server);
        mcp.offer_roots(offer);

        let go = serde_json::json!({ "agent": "sol", "task": "go" });
        let work = sandbox.work();
        let (started, failed, asked) = mcp.run_in_roots(go.clone(), RootsAnswer::Roots(&[&work]));
        assert!(!failed && asked, "{started}");
        let (ended, _) = mcp.call("wait", serde_json::json!({ "run": started["run"]["id"] }));
        assert_eq!(ended["status"], "done", "{ended}");
        assert_eq!(sandbox.call("codex", "cwd").trim(), work.to_str().unwrap());

        let other = sandbox.root().join("other");
        let (refused, failed, _) = mcp.run_in_roots(go, RootsAnswer::Roots(&[&work, &other]));
        assert!(failed, "{refused}");
        assert_eq!(refused["error"]["kind"], "invalid_arguments", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("`cwd`: ") && message.contains(other.to_str().unwrap()),
            "{message}"
        );
    }
}

#[test]
fn an_absolute_cwd_wins_over_the_hosts_roots_and_a_relative_one_is_refused() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.offer_roots(RootsOffer::Meta);
    let (elsewhere, work) = (sandbox.root().join("elsewhere"), sandbox.work());
    fs::create_dir_all(&elsewhere).unwrap();

    let given = serde_json::json!({ "agent": "sol", "task": "go", "cwd": elsewhere });
    let (started, failed, asked) = mcp.run_in_roots(given, RootsAnswer::Roots(&[&work]));
    assert!(!failed, "{started}");
    assert!(!asked, "the server asked for roots it didn't need");
    let (ended, _) = mcp.call("wait", serde_json::json!({ "run": started["run"]["id"] }));
    assert_eq!(ended["status"], "done", "{ended}");
    assert_eq!(sandbox.call("codex", "cwd").trim(), elsewhere.to_str().unwrap());

    let relative = serde_json::json!({ "agent": "sol", "task": "go", "cwd": "work" });
    let (refused, failed, asked) = mcp.run_in_roots(relative, RootsAnswer::Roots(&[&work]));
    assert!(failed && !asked, "{refused}");
    assert_eq!(refused["error"]["kind"], "invalid_arguments", "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("`cwd`: `work` isn't an absolute path"),
        "{refused}"
    );
}

#[test]
fn an_mcp_run_without_a_cwd_is_refused_when_its_host_offers_no_roots() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    for cwd in [None, Some("")] {
        let mut arguments = serde_json::json!({ "agent": "sol", "task": "go" });
        if let Some(cwd) = cwd {
            arguments["cwd"] = serde_json::json!(cwd);
        }
        let (refused, failed) = mcp.call("run", arguments);
        assert!(failed, "a run started in the server's own directory: {refused}");
        assert_eq!(refused["error"]["kind"], "invalid_arguments", "{refused}");
        assert_eq!(
            refused["error"]["message"],
            "`cwd`: give the absolute path of the directory to run in; without one, brigade runs in the one \
             directory the MCP host names as an MCP root, and it doesn't offer roots"
        );
    }
    assert_eq!(run_rows(&sandbox).len(), 0);
}

#[test]
fn a_host_that_offers_roots_and_doesnt_list_them_is_told_to_pass_a_cwd() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.offer_roots(RootsOffer::Meta);
    for answer in [RootsAnswer::Error, RootsAnswer::Silence] {
        let go = serde_json::json!({ "agent": "sol", "task": "go" });
        let (refused, failed, asked) = mcp.run_in_roots(go, answer);
        assert!(failed && asked, "{refused}");
        assert_eq!(
            refused["error"]["message"],
            "`cwd`: give the absolute path of the directory to run in; without one, brigade runs in the one \
             directory example-host names as an MCP root, and it didn't list them when asked"
        );
    }
    assert_eq!(run_rows(&sandbox).len(), 0);
}

#[test]
fn limits_come_as_events_when_they_hit_and_when_they_lift() {
    let sandbox = Sandbox::new();
    let limited = sandbox
        .command(&["run", "neon", "--model", "example-model", "--json", "go"])
        .env("FAKE_LIMIT", "agy")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    let limited: serde_json::Value = serde_json::from_slice(&limited.stdout).unwrap();
    let mut mcp = Mcp::start(sandbox.command(&[]));

    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 5 }));
    let events = next["events"].as_array().unwrap();
    let names: Vec<&str> = events.iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["run_finished", "limit_hit"], "{next}");
    assert_eq!(events[0]["data"]["state"], "limited");
    assert!(limited["retry_at"].is_u64(), "{limited}");
    assert_eq!(
        events[1]["data"],
        serde_json::json!({ "account": "agy", "model": "example-model", "message": limited["error"],
            "retry_at": limited["retry_at"] })
    );
    let cursor = next["cursor"].as_str().unwrap().to_string();

    assert!(sandbox.brigade(&["capacity", "--clear", "agy"]).status.success());
    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": cursor, "timeout": 10 }));
    assert_eq!(next["events"][0]["name"], "limit_lifted", "{next}");
    assert_eq!(
        next["events"][0]["data"],
        serde_json::json!({ "account": "agy", "model": "example-model" })
    );

    let polled = mcp.request("events/poll", serde_json::json!({ "name": "limit_hit", "cursor": "0" }));
    assert_eq!(polled["result"]["events"].as_array().unwrap().len(), 1, "{polled}");
    assert_eq!(
        polled["result"]["cursor"], next["cursor"],
        "the cursor passes the other events too"
    );
    let fresh = mcp.request(
        "events/poll",
        serde_json::json!({ "name": "limit_hit", "cursor": null }),
    );
    assert_eq!(fresh["result"]["events"], serde_json::json!([]));
    let unknown = mcp.request("events/poll", serde_json::json!({ "name": "nope", "cursor": null }));
    assert_eq!(unknown["error"]["code"], -32023);
}

#[test]
fn a_used_up_quota_on_a_model_no_route_uses_comes_as_a_limit_event() {
    let sandbox = Sandbox::new();
    let refreshed = sandbox
        .command(&["capacity", "--refresh"])
        .env("FAKE_USED_UP", "agy")
        .output()
        .unwrap();
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));

    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (next, failed) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 1 }));
    assert!(!failed, "{next}");
    let events = next["events"].as_array().unwrap();
    let opus_hit = events
        .iter()
        .find(|e| e["name"] == "limit_hit" && e["data"]["account"] == "agy" && e["data"]["model"] == "claude-opus-5-5");
    let opus_hit = opus_hit.unwrap_or_else(|| panic!("no limit_hit for claude-opus-5-5 in {next}"));
    assert_eq!(opus_hit["data"]["quota"]["name"], "Claude and GPT models");
    assert_eq!(opus_hit["data"]["until"], 1_900_000_000);

    let cursor = next["cursor"].as_str().unwrap().to_string();
    assert!(sandbox.brigade(&["capacity", "--clear", "agy"]).status.success());
    let (lifted, failed) = mcp.call("next_event", serde_json::json!({ "cursor": cursor, "timeout": 5 }));
    assert!(!failed, "{lifted}");
    assert!(
        lifted["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "limit_lifted"
                && e["data"]["account"] == "agy"
                && e["data"]["model"] == "claude-opus-5-5"),
        "{lifted}"
    );
}

#[test]
fn an_unreadable_account_doesnt_stop_other_accounts_limit_events_and_is_reported() {
    let sandbox = Sandbox::new();
    let claude_state = sandbox.root().join("state/brigade/accounts/claude.json");
    fs::create_dir_all(claude_state.parent().unwrap()).unwrap();
    fs::write(&claude_state, "{broken").unwrap();

    let limited = sandbox
        .command(&["run", "sol", "--no-fallback", "go"])
        .env("FAKE_LIMIT", "codex")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));

    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (next, failed) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 1 }));
    assert!(!failed, "{next}");
    let events = next["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["name"] == "limit_hit" && e["data"]["account"] == "codex"),
        "codex limit_hit was blocked by unreadable claude state: {next}"
    );
    let unreadable = next["unreadable_accounts"]
        .as_array()
        .unwrap_or_else(|| panic!("expected unreadable_accounts in {next}"));
    assert_eq!(unreadable.len(), 1, "{next}");
    assert_eq!(unreadable[0]["account"], "claude");
    assert!(
        unreadable[0]["message"].as_str().unwrap().contains("clear_limits"),
        "{next}"
    );

    let (cleared, failed) = mcp.call("clear_limits", serde_json::json!({ "account": "claude" }));
    assert!(!failed, "{cleared}");
    let (after, failed) = mcp.call("next_event", serde_json::json!({}));
    assert!(!failed, "{after}");
    assert!(after.get("unreadable_accounts").is_none(), "{after}");
}

#[test]
fn a_request_for_events_sees_a_limit_that_changed_since_the_servers_last_look() {
    let sandbox = Sandbox::new();
    let used_up = |minutes: u64, resets_at: u64| Quota {
        name: "codex".into(),
        window: Window::Minutes(minutes),
        used: 1.0,
        resets_at: Some(resets_at),
        covers: Covers::All,
    };
    let (five_hour, weekly) = (used_up(300, now() + 3_600), used_up(10_080, now() + 86_400));
    let read = |quotas: &[&Quota]| {
        edit_account(&sandbox, "codex", |state| {
            state.record_quotas(quotas.iter().copied().cloned().collect(), now())
        });
    };
    let mut mcp = Mcp::start(sandbox.command(&[]));

    read(&[&five_hour]);
    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 0 }));
    assert_eq!(
        next["events"][0]["data"]["until"].as_u64(),
        five_hour.resets_at,
        "{next}"
    );
    // At once, before the server would look again for a request that waits.
    read(&[&five_hour, &weekly]);
    let (next, _) = mcp.call(
        "next_event",
        serde_json::json!({ "cursor": next["cursor"], "timeout": 0 }),
    );
    assert_eq!(next["events"][0]["name"], "limit_hit", "{next}");
    assert_eq!(
        next["events"][0]["data"]["until"].as_u64(),
        weekly.resets_at,
        "the weekly quota now holds the account longest: {next}"
    );

    read(&[]);
    let polled = mcp.request(
        "events/poll",
        serde_json::json!({ "name": "limit_lifted", "cursor": next["cursor"] }),
    );
    assert_eq!(polled["result"]["events"][0]["data"]["account"], "codex", "{polled}");
}

#[test]
fn an_event_stream_pushes_each_event_until_it_is_cancelled() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "events/stream",
        "params": { "name": "run_finished", "cursor": null, "heartbeatMs": 5000 },
    }));
    let active = mcp
        .notification("notifications/events/active", Duration::from_secs(5))
        .expect("the stream opened");
    assert_eq!(active["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], 99);

    let run = detach(&sandbox, &["sol", "go"]).id;
    assert!(sandbox.brigade(&["wait", &run]).status.success());
    let event = mcp
        .notification("notifications/events/event", Duration::from_secs(10))
        .expect("the run's end was pushed");
    assert_eq!(event["params"]["data"]["run"], run.as_str());
    assert_eq!(event["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], 99);

    mcp.send(serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 99 },
    }));
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(!failed, "{started}");
    let run = started["run"]["id"].as_str().unwrap();
    assert!(sandbox.brigade(&["wait", run]).status.success());
    assert!(
        mcp.notification("notifications/events/event", Duration::from_secs(3))
            .is_none(),
        "a cancelled stream kept pushing"
    );
    assert!(
        mcp.next(Duration::ZERO, |m| m["id"] == 99).is_none(),
        "a cancelled request got a reply"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_cancelled_next_event_stops_waiting() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let tasks = PathBuf::from(format!("/proc/{}/task", mcp.child.id()));
    let threads = || fs::read_dir(&tasks).unwrap().count();
    // One thread reads requests, one renews leases, and each request has its own.
    let idle = 2;
    let within = Duration::from_secs(20);

    let waiting = mcp.ask(
        "tools/call",
        serde_json::json!({ "name": "next_event", "arguments": { "cursor": "0", "timeout": 50 } }),
    );
    mcp.request("ping", serde_json::json!({}));
    assert!(eventually(within, || threads() == idle + 1), "{} threads", threads());
    mcp.send(serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": waiting },
    }));
    assert!(
        eventually(within, || threads() == idle),
        "the cancelled call still waits"
    );
    assert!(
        mcp.next(Duration::ZERO, |m| m["id"] == waiting).is_none(),
        "a cancelled request got a reply"
    );
}

#[test]
fn a_variable_an_mcp_host_held_back_is_named_as_missing_from_its_environment() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"lab\"\nmodels_url = \"$LAB_SERVER/v1/models\"\n\n[[account.agent]]\nname = \"lab-codex\"\nharness = \"codex\"\nmodel = \"$LAB_MODEL\"\ndescription = \"Codex on a lab model\"\n",
    );
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.request(
        "initialize",
        serde_json::json!({ "protocolVersion": "2025-06-18", "clientInfo": { "name": "codex-mcp-client", "title": "Codex" } }),
    );
    let (refused, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "lab-codex", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(failed);
    assert_eq!(
        refused["error"],
        serde_json::json!({
            "kind": "unset_var",
            "message": "`lab-codex` on the lab account needs $LAB_MODEL, which isn't set in the environment Codex \
                        gave brigade's MCP server, so write the value into the roster",
        })
    );
    let (agents, failed) = mcp.call("agents", serde_json::json!({ "refresh": true }));
    assert!(!failed, "{agents}");
    assert_eq!(
        agents["refresh_failures"],
        serde_json::json!([{
            "account": "lab",
            "what": "served_models",
            "kind": "unset_var",
            "message": "couldn't read which models the lab account serves: the lab account's models_url needs \
                        $LAB_SERVER, which isn't set in the environment Codex gave brigade's MCP server, so write \
                        the value into the roster",
        }])
    );
}

#[test]
fn an_mcp_run_takes_every_option_the_command_does() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n\n[fallbacks]\nopus = \"neon\"\n",
    );
    let repo = sandbox.repo();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let record = |started: &serde_json::Value| -> serde_json::Value {
        let dir = sandbox.run_dir(started["run"]["id"].as_str().unwrap());
        serde_json::from_str(&fs::read_to_string(dir.join("run.json")).unwrap()).unwrap()
    };
    let routes = |kept: &serde_json::Value| -> Vec<(String, String)> {
        let route = |route: &serde_json::Value| {
            let name = |key: &str| route[key].as_str().unwrap().to_string();
            (name("agent"), name("account"))
        };
        kept["routes"].as_array().unwrap().iter().map(route).collect()
    };
    let on = |agent: &str, account: &str| (agent.to_string(), account.to_string());

    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({
            "agent": "opus",
            "task": "  apply the fix\n",
            "cwd": repo.display().to_string(),
            "write": true,
            "worktree": true,
            "model": "example-model-30b",
            "effort": "high",
            "account": "agy",
            "fallback": "sol",
            "wait": true,
        }),
    );
    assert!(!failed, "{started}");
    let id = started["run"]["id"].as_str().unwrap();
    let kept = record(&started);
    assert_eq!(
        (
            &kept["asked_model"],
            &kept["asked_effort"],
            &kept["access"],
            &kept["wait"]
        ),
        (
            &"example-model-30b".into(),
            &"high".into(),
            &"write".into(),
            &true.into()
        ),
        "{kept}"
    );
    assert_eq!(kept["worktree"]["branch"], format!("brigade/{id}"), "{kept}");
    assert!(
        kept["cwd"].as_str().unwrap().ends_with(&format!("/{id}")),
        "the run is in its worktree: {kept}"
    );
    assert_eq!(
        routes(&kept),
        [on("opus", "agy"), on("sol", "codex")],
        "the account the call named, not opus's first, then the call's fallback, not the roster's"
    );
    assert_eq!(
        fs::read_to_string(sandbox.run_dir(id).join("task.txt")).unwrap(),
        "apply the fix"
    );

    // The options that can't go with the ones above.
    let (resumed, failed) = mcp.call(
        "run",
        serde_json::json!({
            "agent": "opus",
            "task": "go on",
            "cwd": sandbox.work(),
            "account": "claude",
            "resume": "claude-session",
            "no_fallback": true,
        }),
    );
    assert!(!failed, "{resumed}");
    let kept = record(&resumed);
    assert_eq!(kept["resume"], "claude-session", "{kept}");
    assert_eq!(routes(&kept), [on("opus", "claude")], "no fallback");
    assert_eq!(kept["cwd"], sandbox.work().display().to_string());

    for started in [&started, &resumed] {
        let (ended, _) = mcp.call("wait", serde_json::json!({ "run": started["run"]["id"] }));
        assert_eq!(ended["status"], "done", "{ended}");
    }
}

#[test]
fn a_tool_argument_the_tool_cant_take_is_refused_in_its_result() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let run_with = |extra: serde_json::Value| {
        let mut arguments = serde_json::json!({ "agent": "sol", "task": "go", "cwd": sandbox.work() });
        arguments
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        arguments
    };
    for (extra, named) in [
        (
            serde_json::json!({ "write": "yes" }),
            "invalid type: string \"yes\", expected a boolean",
        ),
        (serde_json::json!({ "bogus_key": 1 }), "unknown field `bogus_key`"),
        (serde_json::json!({ "effort": "extreme" }), "unknown variant `extreme`"),
    ] {
        let (refused, failed) = mcp.call("run", run_with(extra));
        assert!(failed, "{refused}");
        assert_eq!(refused["error"]["kind"], "invalid_arguments", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(named), "{message}");
    }
    let (refused, failed) = mcp.call("next_event", serde_json::json!({ "cursor": "soon" }));
    assert!(failed, "{refused}");
    assert_eq!(refused["error"]["kind"], "invalid_arguments", "{refused}");

    // Arguments that aren't an object aren't a tool call.
    for arguments in [serde_json::json!(["sol", "go", null, true]), serde_json::json!("sol")] {
        let refused = mcp.request(
            "tools/call",
            serde_json::json!({ "name": "run", "arguments": arguments }),
        );
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
    }
    assert_eq!(run_rows(&sandbox).len(), 0, "a refused call started a run");

    let (started, failed) = mcp.call("run", run_with(serde_json::json!({ "model": "", "effort": "" })));
    assert!(!failed, "an empty string is an option left out: {started}");
    let kept = fs::read_to_string(sandbox.run_dir(started["run"]["id"].as_str().unwrap()).join("run.json")).unwrap();
    let kept: serde_json::Value = serde_json::from_str(&kept).unwrap();
    assert_eq!(
        (kept.get("asked_model"), kept.get("asked_effort")),
        (None, None),
        "{kept}"
    );
    let (ended, _) = mcp.call("wait", serde_json::json!({ "run": started["run"]["id"] }));
    assert_eq!(ended["status"], "done", "{ended}");
}

#[test]
fn a_worker_the_mcp_server_started_reads_as_gone_once_it_dies() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server.env("FAKE_SLEEP", "30");
    let mut mcp = Mcp::start(server);
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "astra", "cwd": sandbox.work(), "task": "job" }),
    );
    assert!(!failed, "{started}");
    let id = started["run"]["id"].as_str().unwrap();
    let harness = sandbox.harness_pid("codex");
    let worker = await_pid(&sandbox.run_dir(id).join("pid"));
    await_pid(&sandbox.run_dir(id).join("harness.pid"));
    assert_eq!(unsafe { libc::kill(worker, libc::SIGKILL) }, 0);

    // The server is the worker's parent, so it's the one to reap it.
    let (ended, _) = mcp.call("wait", serde_json::json!({ "run": id, "timeout": 10 }));
    assert_eq!(
        ended["status"], "failed",
        "a killed worker still reads as going: {ended}"
    );
    assert!(
        ended["error"]
            .as_str()
            .unwrap()
            .contains("brigade's worker process died before the run finished"),
        "{ended}"
    );
    assert!(
        eventually(Duration::from_secs(5), || group_is_gone(harness)),
        "the harness outlived the reaping"
    );
}

#[test]
fn an_mcp_server_reaps_a_lost_run_and_logs_its_end_without_a_wait() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server.env("FAKE_SLEEP", "30").env("BRIGADE_LEASE_SECS", "3");
    let mut mcp = Mcp::start(server);
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "astra", "cwd": sandbox.work(), "task": "job" }),
    );
    assert!(!failed, "{started}");
    let (id, cursor) = (started["run"]["id"].clone(), started["cursor"].clone());
    let harness = sandbox.harness_pid("codex");
    kill_worker(&sandbox, id.as_str().unwrap());

    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": cursor, "timeout": 20 }));
    let finished = next["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["name"] == "run_finished")
        .unwrap_or_else(|| panic!("no run_finished: {next}"));
    assert_eq!(
        (&finished["data"]["run"], &finished["data"]["state"]),
        (&id, &"failed".into())
    );
    assert!(
        eventually(Duration::from_secs(5), || group_is_gone(harness)),
        "the harness outlived the server's reaping"
    );
}

#[test]
fn an_mcp_server_keeps_a_run_whose_lease_it_couldnt_write_once() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server.env("FAKE_SLEEP", "30").env("BRIGADE_LEASE_SECS", "4");
    let mut mcp = Mcp::start(server);
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "astra", "cwd": sandbox.work(), "task": "job" }),
    );
    assert!(!failed, "{started}");
    let id = started["run"]["id"].as_str().unwrap();
    let dir = sandbox.run_dir(id);
    await_pid(&dir.join("harness.pid"));

    // Longer than the server goes between renewals, shorter than the lease.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    std::thread::sleep(Duration::from_millis(1_800));
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    std::thread::sleep(Duration::from_secs(6));
    let (view, _) = mcp.call("wait", serde_json::json!({ "run": id, "timeout": 1 }));
    assert_eq!(view["status"], "running", "{view}");
}

#[test]
fn a_slow_reap_doesnt_keep_the_server_from_renewing_its_other_runs() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server.env("FAKE_SLEEP", "30").env("BRIGADE_LEASE_SECS", "2");
    let mut mcp = Mcp::start(server);
    let mut start = |agent: &str| {
        let (started, failed) = mcp.call(
            "run",
            serde_json::json!({ "agent": agent, "cwd": sandbox.work(), "task": "job" }),
        );
        assert!(!failed, "{started}");
        started["run"]["id"].as_str().unwrap().to_string()
    };
    let (lost, kept) = (start("sol"), start("astra"));
    for run in [&lost, &kept] {
        await_pid(&sandbox.run_dir(run).join("harness.pid"));
    }

    // Another reaper holds the lost run's lock for longer than a lease.
    let reaping = fs::File::open(sandbox.run_dir(&lost)).unwrap();
    assert_eq!(
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&reaping), libc::LOCK_EX) },
        0
    );
    kill_worker(&sandbox, &lost);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(
        run_state(&sandbox, &kept),
        "running",
        "its lease lapsed during the reap"
    );
    drop(reaping);
    assert!(
        eventually(Duration::from_secs(10), || run_state(&sandbox, &lost) == "failed"),
        "the lost run was never reaped"
    );
    mcp.call("cancel", serde_json::json!({ "run": kept }));
}

#[test]
fn an_mcp_run_a_full_account_holds_starts_out_waiting_with_what_holds_it() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"codex\"\nharness = \"codex\"\nagents = [\"sol\", \"astra\"]\nmax_runs = 1\n",
    );
    let mut server = sandbox.command(&[]);
    server.env("FAKE_SLEEP", "30");
    let mut mcp = Mcp::start(server);
    let (first, _) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert_eq!(first["status"], "running", "{first}");
    sandbox.harness_pid("codex");

    let (second, _) = mcp.call(
        "run",
        serde_json::json!({ "agent": "astra", "cwd": sandbox.work(), "task": "go" }),
    );
    assert_eq!(second["status"], "waiting", "{second}");
    assert_eq!(
        second["waiting_for"],
        serde_json::json!({ "agent": "astra", "account": "codex", "model": second["run"]["model"], "state": "full", "max_runs": 1 })
    );
    for run in [&first, &second] {
        mcp.call("cancel", serde_json::json!({ "run": run["run"]["id"] }));
    }
}

#[test]
fn every_request_read_before_stdin_closes_is_answered() {
    let sandbox = Sandbox::new();
    let requests = [
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
        serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
        // Would wait 50 seconds, but a closed session ends the wait.
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "next_event", "arguments": { "cursor": "0", "timeout": 50 } },
        }),
    ];
    let input: String = requests.iter().map(|request| format!("{request}\n")).collect();
    let started = Instant::now();
    let output = sandbox.brigade_with_stdin(&["mcp"], &input);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the wait outlived the session"
    );
    let answered: BTreeSet<u64> = stdout(&output)
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["id"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(answered, BTreeSet::from([1, 2, 3]), "{}", stdout(&output));
}

#[test]
fn what_a_refresh_couldnt_read_comes_back_in_the_result() {
    let sandbox = Sandbox::new();
    let gone = sandbox.root().join("no-models.json");
    sandbox.user_roster(&format!(
        "[[account]]\nname = \"local\"\nmodels_url = \"file://{}\"\n",
        gone.display()
    ));

    let refreshed = sandbox.brigade(&["capacity", "--refresh", "--json"]);
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    let failures = json_of(&refreshed)["refresh_failures"].clone();
    let [failure] = failures.as_array().unwrap().as_slice() else {
        panic!("one failure: {failures}")
    };
    assert_eq!(
        (&failure["account"], &failure["what"], &failure["kind"]),
        (&"local".into(), &"served_models".into(), &"unread".into())
    );
    let message = failure["message"].as_str().unwrap();
    assert!(
        message.starts_with("couldn't read which models the local account serves: "),
        "{message}"
    );
    assert_eq!(stderr(&refreshed), "", "with --json the failures are in the data alone");
    assert_eq!(
        json_of(&sandbox.brigade(&["agents", "--refresh", "--json"]))["refresh_failures"],
        failures
    );
    assert_eq!(
        json_of(&sandbox.brigade(&["capacity", "--json"]))["refresh_failures"],
        serde_json::json!([]),
        "nothing was refreshed"
    );
    let text = sandbox.brigade(&["capacity", "--refresh"]);
    assert_eq!(stderr(&text), format!("brigade: {message}\n"));

    let mut mcp = Mcp::start(sandbox.command(&[]));
    for tool in ["capacity", "agents"] {
        let (report, failed) = mcp.call(tool, serde_json::json!({ "refresh": true }));
        assert!(!failed, "{report}");
        assert_eq!(report["refresh_failures"], failures, "the {tool} tool");
    }
}

#[test]
fn a_request_for_another_protocol_version_is_refused_with_the_one_supported() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let refused = mcp.request(
        "tools/list",
        serde_json::json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2027-01-01" } }),
    );
    assert_eq!(refused["error"]["code"], -32022, "{refused}");
    assert_eq!(
        refused["error"]["data"],
        serde_json::json!({ "supported": ["2026-07-28"], "requested": "2027-01-01" })
    );
    let listed = mcp.request(
        "tools/list",
        serde_json::json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } }),
    );
    assert!(listed["result"]["tools"].is_array(), "{listed}");
}

#[test]
fn a_tool_error_names_its_kind() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.request(
        "initialize",
        serde_json::json!({ "protocolVersion": "2025-06-18", "clientInfo": { "name": "example-host" } }),
    );
    let (not_offered, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "haiku", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(failed, "{not_offered}");
    assert_eq!(
        not_offered["error"],
        serde_json::json!({
            "kind": "not_offered",
            "message": "no account offers `haiku`; the catalog has it for claude, so declare an account in your \
                        roster with `harness = \"claude\"` and `agents = [\"haiku\"]`",
        })
    );
    let (unknown, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "gpt", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(failed, "{unknown}");
    assert_eq!(unknown["error"]["kind"], "no_such_agent");
    let names = Roster::built_in().names().join(", ");
    assert_eq!(
        unknown["error"]["message"],
        format!("no agent `gpt` in the roster; try one of: {names}")
    );

    let (no_run, failed) = mcp.call("wait", serde_json::json!({ "run": "sol-000000" }));
    assert!(failed, "{no_run}");
    assert_eq!(
        no_run["error"],
        serde_json::json!({
            "kind": "no_such_run",
            "message": "there's no run `sol-000000`; the `runs` tool lists them, and finished runs are deleted after 7 days",
        })
    );
    assert_eq!(
        stderr(&sandbox.brigade(&["wait", "sol-000000"])),
        "brigade: there's no run `sol-000000`; `brigade runs` lists them, and finished runs are deleted after 7 days\n"
    );

    sandbox.user_roster("[[account]]\nname = \"agy\"\ndisabled_agents = [\"carbon\"]\n");
    let (turned_off, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "carbon", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(failed, "{turned_off}");
    assert_eq!(
        turned_off["error"]["kind"], "turned_off",
        "not one an account could offer: {turned_off}"
    );

    sandbox.user_roster("[[broken");
    let (broken, failed) = mcp.call("agents", serde_json::json!({}));
    assert!(failed, "{broken}");
    assert_eq!(broken["error"]["kind"], "roster_not_toml");
}

#[test]
fn a_reader_that_stops_early_is_no_failure() {
    let sandbox = Sandbox::new();
    for args in [&["agents"][..], &["agents", "--json"], &["runs"], &["capacity"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = sandbox.command(args).stdout(writer).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert_eq!(stderr(&output), "", "{args:?}");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn an_answer_that_cant_be_written_is_a_failure_that_says_so() {
    let sandbox = Sandbox::new();
    let full = fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
    let output = sandbox.command(&["agents"]).stdout(full).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("brigade: can't write to stdout: "),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_harness_that_isnt_installed_is_named() {
    let sandbox = Sandbox::new();
    fs::remove_file(sandbox.root().join("bin/codex")).unwrap();
    // Only the sandbox's, or the machine's own codex would run.
    let output = sandbox
        .command(&["run", "sol", "job"])
        .env("PATH", sandbox.root().join("bin"))
        .output()
        .unwrap();
    assert!(stderr(&output).contains("`codex` isn't on PATH"), "{}", stderr(&output));
}

#[test]
fn a_follow_up_in_an_off_branch_worktree_is_told_so() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let (_, StartedWorktree { path, .. }) = left_after_committing(
        &sandbox,
        "own",
        &[("FAKE_OTHER_COMMIT", "other.txt"), ("FAKE_DIRTY", "self.txt")],
    );
    sandbox.brigade(&["run", "opus", "--write", "--cwd", path.to_str().unwrap(), "more"]);
    let prompt = sandbox.call("claude", "stdin");
    assert!(prompt.contains("but not checked out on its branch"), "{prompt}");
}

#[test]
fn starting_a_run_prunes_week_old_events() {
    let sandbox = Sandbox::new();
    let log = sandbox.root().join("state/brigade/events.jsonl");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let line =
        |id: u32| format!("{{\"id\":{id},\"at\":1000,\"name\":\"limit_lifted\",\"data\":{{\"account\":\"agy\"}}}}\n");
    fs::write(&log, line(1) + &line(2)).unwrap();
    sandbox.brigade(&["run", "sol", "job"]);
    assert!(!fs::read_to_string(&log).unwrap().contains("\"id\":1,"));
}

#[test]
fn events_go_on_after_a_log_line_cut_inside_a_character() {
    let sandbox = Sandbox::new();
    assert!(sandbox.brigade(&["run", "sol", "first"]).status.success());
    let log = sandbox.root().join("state/brigade/events.jsonl");
    let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
    file.write_all(b"{\"id\":2,\"at\":1000,\"name\":\"limit_hit\",\"data\":{\"message\":\"You\xe2\x80")
        .unwrap();

    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "second" }),
    );
    assert!(!failed, "{started}");
    assert_eq!(started["cursor"], "1", "{started}");
    let (next, _) = mcp.call(
        "next_event",
        serde_json::json!({ "cursor": started["cursor"], "timeout": 20 }),
    );
    let events = next["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "the first run's end was logged again: {next}");
    assert_eq!(events[0]["data"]["run"], started["run"]["id"], "{next}");
}

#[test]
fn a_run_starts_while_the_event_log_cant_be_read_and_next_event_says_why() {
    let sandbox = Sandbox::new();
    let log = sandbox.root().join("state/brigade/events.jsonl");
    fs::create_dir_all(&log).unwrap();
    let ran = sandbox.brigade(&["run", "sol", "job"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    let warnings = stderr(&ran);
    let warnings: Vec<&str> = warnings.lines().filter(|line| line.starts_with("brigade: ")).collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(log.to_str().unwrap()), "{warnings:?}");

    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(!failed, "{started}");
    assert!(started.get("cursor").is_none(), "no cursor is right: {started}");
    for arguments in [serde_json::json!({}), serde_json::json!({ "cursor": "0" })] {
        let (refused, failed) = mcp.call("next_event", arguments);
        assert!(failed, "{refused}");
        assert_eq!(refused["error"]["kind"], "state", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(log.to_str().unwrap()), "{message}");
    }
    let polled = mcp.request("events/poll", serde_json::json!({ "name": "limit_hit", "cursor": "0" }));
    assert_eq!(polled["error"]["code"], -32603, "{polled}");
}

#[test]
fn a_worktree_whose_start_isnt_known_keeps_its_commits() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["sol", "--write", "--worktree", "go"],
        &[("FAKE_COMMIT", "self.txt")],
    );
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    assert!(sandbox.brigade(&["wait", &started.id]).status.success());
    sandbox.brigade(&["run", "opus", "--write", "--cwd", path.to_str().unwrap(), "look"]);
    sandbox.git_in(&work, &["config", "--unset", &format!("branch.{branch}.brigadeBase")]);
    age_run(&sandbox, &started.id, 8);
    sandbox.brigade(&["run", "opus", "unrelated"]);
    sandbox.brigade(&["runs", "--prune"]);
    assert_eq!(
        sandbox.git_in(&work, &["log", "--format=%s", &format!("main..{branch}")]),
        "agent's own commit\n"
    );
}

#[test]
fn a_user_roster_that_cant_be_read_isnt_taken_for_none() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.user_roster_file()).unwrap();
    let output = sandbox.brigade(&["run", "sol", "job"]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("roster.toml"), "{}", stderr(&output));
}

#[test]
fn the_server_speaks_the_version_its_host_asked_for() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let reply = mcp.request("initialize", serde_json::json!({ "protocolVersion": "2025-06-18" }));
    assert_eq!(reply["result"]["protocolVersion"], "2025-06-18", "{reply}");
}

#[test]
fn events_list_names_each_event() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let reply = mcp.request("events/list", serde_json::json!({}));
    let names: Vec<&str> = reply["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["run_finished", "limit_hit", "limit_lifted"]);
}

#[test]
fn a_poll_leaves_out_old_events_only_when_asked() {
    let sandbox = Sandbox::new();
    let log = sandbox.root().join("state/brigade/events.jsonl");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let at = now() - 60;
    fs::write(
        &log,
        format!("{{\"id\":1,\"at\":{at},\"name\":\"limit_lifted\",\"data\":{{\"account\":\"agy\"}}}}\n"),
    )
    .unwrap();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let mut found = |params| {
        mcp.request("events/poll", params)["result"]["events"]
            .as_array()
            .unwrap()
            .len()
    };
    assert_eq!(found(serde_json::json!({ "name": "limit_lifted", "cursor": "0" })), 1);
    assert_eq!(
        found(serde_json::json!({ "name": "limit_lifted", "cursor": "0", "maxAgeMs": 1000 })),
        0
    );
}
