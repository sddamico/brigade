//! Drives brigade against the real Claude Code, Codex and agy, so a harness
//! update that changes its flags, output or plugin loading shows up here
//! rather than in someone's run. The CLIs talk to a mock model server from a
//! home directory of their own, which takes no login and spends no quota.
//!
//! Every test needs the CLIs on PATH, so each is ignored by default:
//! `cargo test --test harnesses -- --ignored --skip signed_in`. The `signed_in`
//! tests read the accounts the CLIs are logged in to, still without spending
//! a run.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::let_underscore_must_use,
    reason = "a test's fixtures and the processes it starts are its own, and it fails where brigade would have to cope"
)]

mod mock;

use brigade_backend::roster_file;
use brigade_domain::harness::BuiltIn;
use mock::{Mock, RESETS_IN, Step, TASK, now};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const REPO: &str = env!("CARGO_MANIFEST_DIR");
const PLUGIN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/plugin");
/// Cargo's directory for integration tests' files. A sandboxed harness may
/// write in the system's temporary directory even on a read-only run.
const SCRATCH: &str = env!("CARGO_TARGET_TMPDIR");
const TIMEOUT: Duration = Duration::from_secs(90);

/// The binary these tests drive: the one cargo just built, or the one `BRIGADE_BINARY` names.
fn brigade() -> String {
    std::env::var("BRIGADE_BINARY").unwrap_or_else(|_| env!("CARGO_BIN_EXE_brigade").into())
}

/// Where a harness is found on PATH. mise's shims are passed over, since they
/// need the home directory the tests take away.
fn installed(program: &str) -> PathBuf {
    let path = std::env::var_os("PATH").expect("tests need PATH");
    std::env::split_paths(&path)
        .filter_map(|dir| dir.join(program).canonicalize().ok())
        .find(|file| file.is_file() && file.file_name().is_some_and(|name| name != "mise"))
        .unwrap_or_else(|| panic!("`{program}` isn't on PATH; this suite runs the real CLIs"))
}

/// A home with the harnesses' logins and models pointed at a mock.
struct Sandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
    mock: Mock,
}

impl Sandbox {
    fn new(script: Vec<Step>) -> Sandbox {
        let dir = tempfile::tempdir().unwrap();
        // Canonical, since macOS temp dirs sit behind the /var -> /private/var link.
        let root = dir.path().canonicalize().unwrap();
        let mock = Mock::play(script);
        for made in ["bin", "work", ".codex", ".gemini/antigravity-cli", ".config/brigade"] {
            fs::create_dir_all(root.join(made)).unwrap();
        }
        for harness in BuiltIn::ALL {
            symlink(installed(harness.name()), root.join("bin").join(harness.name())).unwrap();
        }
        symlink(brigade(), root.join("bin/brigade")).unwrap();
        fs::write(
            root.join(".gemini/antigravity-cli/settings.json"),
            r#"{"modelProvider": "gemini"}"#,
        )
        .unwrap();
        fs::write(
            root.join(".codex/config.toml"),
            format!(
                "model_provider = \"mock\"\n[model_providers.mock]\nname = \"mock\"\nbase_url = \"{}/v1\"\n\
                 wire_api = \"responses\"\nrequest_max_retries = 0\n",
                mock.url
            ),
        )
        .unwrap();
        Sandbox { _dir: dir, root, mock }
    }

    fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    fn command(&self, program: &str) -> Command {
        let path = std::env::var_os("PATH").unwrap();
        let path = std::env::join_paths(std::iter::once(self.root.join("bin")).chain(std::env::split_paths(&path)));
        let mut command = Command::new(self.root.join("bin").join(program));
        command
            .current_dir(self.work())
            .env_clear()
            .env("PATH", path.unwrap())
            .env("HOME", &self.root)
            .env("TERM", "dumb")
            .env("ANTHROPIC_BASE_URL", &self.mock.url)
            // A subscription's token, so Claude Code reads the usage headers.
            .env("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-mock")
            .env("CLAUDE_CODE_MAX_RETRIES", "0")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("GOOGLE_GEMINI_BASE_URL", &self.mock.url)
            .env("GEMINI_API_KEY", "mock");
        command
    }

    /// `brigade run`, with its result.
    fn run(&self, agent: &str, options: &[&str]) -> Value {
        Sandbox::result(self.run_command(agent, options))
    }

    fn run_command(&self, agent: &str, options: &[&str]) -> Command {
        let mut command = self.command("brigade");
        command
            .args(["run", agent, "--json", "--effort", "low"])
            .args(options)
            .arg(TASK);
        command
    }

    fn result(run: Command) -> Value {
        let output = finish(run);
        let mut result: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("brigade printed no result: {}", text(&output)));
        // What the harness itself said, for a failed assertion to show.
        let logs = PathBuf::from(result["logs"].as_str().expect("a result names its logs"));
        result["harness_output"] = ["stdout.log", "stderr.log"]
            .map(|file| fs::read_to_string(logs.join(file)).unwrap_or_default())
            .into();
        result
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Runs `command` to its end, or fails the test when it hangs.
fn finish(mut command: Command) -> Output {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let (mut stdout, mut stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let read = std::thread::spawn(move || {
        let mut err = Vec::new();
        let errors = std::thread::spawn(move || {
            let _ = std::io::copy(&mut stderr, &mut err);
            err
        });
        let mut out = Vec::new();
        let _ = std::io::copy(&mut stdout, &mut out);
        (out, errors.join().unwrap())
    });
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            // SAFETY: only sends a signal, to a child not reaped yet. brigade
            // stops its harness on SIGTERM.
            unsafe { libc::kill(pid, libc::SIGTERM) };
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let Some(status) = status else {
        let _ = child.wait();
        let (stdout, stderr) = read.join().unwrap();
        panic!(
            "{command:?} still ran after {TIMEOUT:?}: {}\n{}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        );
    };
    let (stdout, stderr) = read.join().unwrap();
    Output { status, stdout, stderr }
}

/// What a harness is asked for, as its API's request has it.
struct Asked {
    model: String,
    effort: String,
}

/// One built-in harness: an agent it runs, and how the mock's model calls its
/// tools.
struct Case {
    agent: &'static str,
    /// Has the model write `written` to this file.
    write: fn(&Path) -> Step,
    asked: fn(&Value) -> Asked,
    /// How its interactive CLI takes a first prompt.
    prompt: &'static [&'static str],
}

fn string(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_lowercase()
}

const CLAUDE: Case = Case {
    agent: "opus",
    write: |file| Step::Call("Write", json!({"file_path": file, "content": "written"})),
    asked: |request| Asked {
        model: string(&request["model"]),
        effort: string(&request["output_config"]["effort"]),
    },
    prompt: &[TASK],
};

const CODEX: Case = Case {
    agent: "sol",
    write: |file| {
        let call = json!({"cmd": format!("printf written > '{}'", file.display())});
        Step::Codex(format!("text(JSON.stringify(await tools.exec_command({call})))"))
    },
    asked: |request| Asked {
        model: string(&request["model"]),
        effort: string(&request["reasoning"]["effort"]),
    },
    prompt: &[TASK],
};

const AGY: Case = Case {
    agent: "neon",
    write: |file| Step::Call("write_file", json!({"Path": file, "Content": "written"})),
    asked: |request| Asked {
        model: string(&request["model"]),
        effort: string(&request["generationConfig"]["thinkingConfig"]["thinkingLevel"]),
    },
    prompt: &["-i", TASK],
};

fn replies_and_resumes(case: &Case) {
    let sandbox = Sandbox::new(vec![Step::Say("first answer"), Step::Say("second answer")]);
    let first = sandbox.run(case.agent, &[]);
    assert_eq!(first["status"], "done", "{first:#}");
    assert_eq!(first["message"], "first answer", "{first:#}");
    let session = first["session"].as_str().expect("a session");

    let second = sandbox.run(case.agent, &["--resume", session]);
    assert_eq!(second["message"], "second answer", "{second:#}");
    assert_eq!(second["session"], session, "{second:#}");

    let requests = sandbox.mock.requests();
    let resumed = requests.last().unwrap().to_string();
    assert!(resumed.contains("first answer"), "the session was lost: {resumed}");
    let asked = (case.asked)(&requests[0]);
    assert_eq!(asked.effort, "low");
    assert!(asked.model.contains(case.agent), "asked for {}", asked.model);
}

fn writes_only_when_let(case: &Case) {
    for (options, writes) in [(&["--write"][..], true), (&[], false)] {
        // The file's path goes in the script, so the script comes second.
        let dir = tempfile::tempdir_in(SCRATCH).unwrap();
        let file = dir.path().canonicalize().unwrap().join("new.txt");
        let sandbox = Sandbox::new(vec![(case.write)(&file), Step::Say("finished")]);
        let cwd = file.parent().unwrap().to_str().unwrap();
        let run = sandbox.run(case.agent, &[&["--cwd", cwd], options].concat());
        assert_eq!(run["message"], "finished", "{run:#}");
        let last = sandbox.mock.requests().pop().unwrap();
        assert_eq!(
            fs::read_to_string(&file).ok().as_deref(),
            writes.then_some("written"),
            "with {options:?}, after: {last}"
        );
    }
}

fn reports_a_refused_request(case: &Case) {
    let sandbox = Sandbox::new(vec![Step::Refuse("the mock refused this")]);
    let run = sandbox.run(case.agent, &[]);
    assert_eq!(run["status"], "failed", "{run:#}");
    let error = run["error"].as_str().unwrap_or_default();
    assert!(error.contains("the mock refused this"), "{run:#}");
}

/// Runs its arguments in a terminal of their own until its stdin ends, and
/// then prints what they showed. Codex asks the terminal where its cursor is.
const TERMINAL: &str = r#"
import fcntl, os, pty, select, signal, struct, sys, termios
pid, terminal = pty.fork()
if pid == 0:
    os.execvp(sys.argv[1], sys.argv[1:])
fcntl.ioctl(terminal, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
shown = b""
while True:
    ready = select.select([terminal, 0], [], [])[0]
    if 0 in ready:
        break
    try:
        new = os.read(terminal, 65536)
    except OSError:
        break
    if not new:
        break
    shown += new
    if b"\x1b[6n" in new:
        os.write(terminal, b"\x1b[1;1R")
os.kill(pid, signal.SIGKILL)
os.waitpid(pid, 0)
sys.stdout.buffer.write(shown)
"#;

fn opens_its_own_cli(case: &Case) {
    let sandbox = Sandbox::new(vec![Step::Say("an answer")]);
    // What each asks about a new home or directory before anything else.
    let work = sandbox.work();
    let trusted = json!({
        "hasCompletedOnboarding": true,
        "projects": { work.to_str().unwrap(): { "hasTrustDialogAccepted": true } },
    });
    fs::write(sandbox.root.join(".claude.json"), trusted.to_string()).unwrap();
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(sandbox.root.join(".codex/config.toml"))
        .unwrap();
    writeln!(config, "[projects.\"{}\"]\ntrust_level = \"trusted\"", work.display()).unwrap();
    fs::write(
        sandbox.root.join(".gemini/antigravity-cli/settings.json"),
        json!({ "modelProvider": "gemini", "trustedWorkspaces": [work] }).to_string(),
    )
    .unwrap();

    fs::create_dir_all(sandbox.root.join(".gemini/antigravity-cli/cache")).unwrap();
    fs::write(
        sandbox.root.join(".gemini/antigravity-cli/cache/onboarding.json"),
        json!({ "onboardingComplete": true, "consumerOnboardingComplete": true }).to_string(),
    )
    .unwrap();

    let mut opened = sandbox
        .command("brigade")
        .env("TERM", "xterm-256color")
        .get_envs()
        .fold(Command::new("python3"), |mut terminal, (name, value)| {
            terminal.env(name, value.unwrap_or_default());
            terminal
        })
        .env_remove("CLAUDECODE")
        .current_dir(&work)
        .args(["-c", TERMINAL])
        .arg(sandbox.root.join("bin/brigade"))
        .args(["open", case.agent, "--effort", "low", "--"])
        .args(case.prompt)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Claude Code asks for more than the task, such as a name for the session,
    // and picks the effort of that itself.
    let asked = || {
        let requests = sandbox.mock.requests();
        requests.iter().any(|request| {
            let Asked { model, effort } = (case.asked)(request);
            request.to_string().contains(TASK) && model.contains(case.agent) && effort == "low"
        })
    };
    let deadline = Instant::now() + TIMEOUT;
    while !asked() && Instant::now() < deadline && opened.try_wait().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(opened.stdin.take());
    let output = opened.wait_with_output().unwrap();
    assert!(asked(), "it never asked its model for the task: {}", text(&output));
}

/// What a harness's limit tells brigade.
struct LimitFacts {
    /// It holds back every agent on the account, not just the run's model.
    whole_account: bool,
    /// It says when it lifts.
    gives_reset: bool,
}

fn reports_a_usage_limit(case: &Case, facts: &LimitFacts) {
    let sandbox = Sandbox::new(vec![Step::Limit]);
    let run = sandbox.run(case.agent, &["--no-fallback"]);
    assert_eq!(run["status"], "limited", "{run:#}");
    assert_eq!(run["model"].is_null(), facts.whole_account, "{run:#}");
    if facts.gives_reset {
        let until = run["until"].as_u64().unwrap_or_else(|| panic!("no reset: {run:#}"));
        // Codex gives only the minute.
        let expected = now() + RESETS_IN;
        assert!(until.abs_diff(expected) < 120, "{until} isn't near {expected}");
    }
}

macro_rules! harness_tests {
    ($module:ident, $case:expr, $limit:expr) => {
        mod $module {
            use super::*;

            #[test]
            #[ignore = "runs the real CLI"]
            fn replies_and_resumes() {
                super::replies_and_resumes(&$case);
            }

            #[test]
            #[ignore = "runs the real CLI"]
            fn opens_its_own_cli() {
                super::opens_its_own_cli(&$case);
            }

            #[test]
            #[ignore = "runs the real CLI"]
            fn writes_only_when_let() {
                super::writes_only_when_let(&$case);
            }

            #[test]
            #[ignore = "runs the real CLI"]
            fn reports_a_refused_request() {
                super::reports_a_refused_request(&$case);
            }

            #[test]
            #[ignore = "runs the real CLI"]
            fn reports_a_usage_limit() {
                super::reports_a_usage_limit(&$case, &$limit);
            }
        }
    };
}

harness_tests!(
    claude,
    CLAUDE,
    LimitFacts {
        whole_account: true,
        gives_reset: true
    }
);
harness_tests!(
    codex,
    CODEX,
    LimitFacts {
        whole_account: true,
        gives_reset: true
    }
);
harness_tests!(
    agy,
    AGY,
    LimitFacts {
        whole_account: false,
        gives_reset: false
    }
);

#[test]
#[ignore = "runs the real CLI"]
fn a_limited_claude_run_falls_back_to_codex() {
    // Both harnesses play the one script.
    let sandbox = Sandbox::new(vec![Step::Limit, Step::Say("codex answer")]);
    let run = sandbox.run("opus", &["--fallback", "sol"]);
    assert_eq!(run["message"], "codex answer", "{run:#}");
    assert_eq!(run["run"]["harness"], "codex", "{run:#}");
    assert_eq!(run["run"]["fell_back_from"][0]["why"], "limited", "{run:#}");
}

#[test]
#[ignore = "runs the real CLI"]
fn a_signed_out_agy_says_how_to_sign_in() {
    let sandbox = Sandbox::new(vec![]);
    fs::write(sandbox.root.join(".gemini/antigravity-cli/settings.json"), "{}").unwrap();
    let mut run = sandbox.run_command("neon", &["--no-fallback"]);
    run.env_remove("GEMINI_API_KEY")
        // agy asks the desktop's keyring for a login too.
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        // One it found some other way still couldn't spend anything.
        .env("HTTPS_PROXY", "http://127.0.0.1:9");
    let run = Sandbox::result(run);
    assert_eq!(run["status"], "failed", "{run:#}");
    assert_eq!(
        run["error"], "authentication required. Run 'agy login' or 'agy' to log in, then retry.",
        "{run:#}"
    );
}

/// Claude Code starts another turn when background work ends after its reply.
#[test]
#[ignore = "runs the real CLI"]
fn a_claude_reply_has_the_answer_of_each_turn() {
    let background = json!({"command": "sleep 1", "description": "wait", "run_in_background": true});
    let sandbox = Sandbox::new(vec![
        Step::Call("Bash", background),
        Step::Say("first turn"),
        Step::Say("second turn"),
    ]);
    let run = sandbox.run("opus", &["--write"]);
    assert_eq!(run["message"], "first turn\n\nsecond turn", "{run:#}");
}

fn start_goal() -> Step {
    Step::Codex("text(JSON.stringify(await tools.goals__create_goal({objective: 'finish'})))".into())
}

/// Codex starts another turn while a goal the model set isn't finished.
#[test]
#[ignore = "runs the real CLI"]
fn a_codex_goal_replies_with_its_last_turn() {
    let sandbox = Sandbox::new(vec![
        start_goal(),
        Step::Say("first turn"),
        Step::Codex("text(JSON.stringify(await tools.goals__update_goal({status: 'complete'})))".into()),
        Step::Say("second turn"),
    ]);
    let run = sandbox.run("sol", &["--write"]);
    assert_eq!(run["message"], "second turn", "{run:#}");
}

#[test]
#[ignore = "runs the real CLI"]
fn a_codex_goal_limited_on_a_later_turn_is_limited() {
    let sandbox = Sandbox::new(vec![start_goal(), Step::Say("first turn"), Step::Limit]);
    let run = sandbox.run("sol", &["--write", "--no-fallback"]);
    assert_eq!(run["status"], "limited", "{run:#}");
}

/// The subagents the plugin's manifest gives Claude Code.
fn claude_agents() -> BTreeSet<String> {
    let manifest = fs::read_to_string(Path::new(PLUGIN).join(".claude-plugin/plugin.json")).unwrap();
    let manifest: Value = serde_json::from_str(&manifest).unwrap();
    let agents = manifest["agents"].as_array().unwrap();
    agents
        .iter()
        .map(|file| Path::new(file.as_str().unwrap()).file_stem().unwrap())
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
}

fn skills() -> BTreeSet<String> {
    fs::read_dir(Path::new(PLUGIN).join("skills"))
        .unwrap()
        .map(|skill| skill.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

/// Only the `agents` report has this, so it shows the tool's answer reached
/// the model.
const AGENTS_REPORT: &str = "cost_per_task";

/// The plugin's MCP server starts and answers, called as the model calls it.
fn assert_agents_tool_answered(sandbox: &Sandbox, output: &Output) {
    let requests = sandbox.mock.requests();
    let last = requests.last().map(Value::to_string).unwrap_or_default();
    assert!(last.contains(AGENTS_REPORT), "{last}\n{}", text(output));
}

#[test]
#[ignore = "runs the real CLI"]
fn claude_code_loads_the_plugin() {
    let sandbox = Sandbox::new(vec![
        Step::Call("mcp__plugin_brigade_brigade__agents", json!({})),
        Step::Say("finished"),
    ]);
    let mut claude = sandbox.command("claude");
    claude
        .args(["-p", TASK, "--output-format", "stream-json", "--verbose"])
        .args(["--dangerously-skip-permissions", "--plugin-dir", PLUGIN]);
    let output = finish(claude);
    let init: Value = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["subtype"] == "init")
        .unwrap_or_else(|| panic!("no init event: {}", text(&output)));
    let named = |list: &str| -> BTreeSet<String> {
        let list = init[list].as_array().unwrap();
        list.iter()
            .filter_map(|name| Some(name.as_str()?.strip_prefix("brigade:")?.to_string()))
            .collect()
    };
    assert_eq!(named("agents"), claude_agents());
    assert_eq!(named("skills"), skills());
    assert_agents_tool_answered(&sandbox, &output);
}

#[test]
#[ignore = "runs the real CLI"]
fn codex_loads_the_plugin() {
    let sandbox = Sandbox::new(vec![
        Step::Codex("text(JSON.stringify(await tools.mcp__brigade__agents({})))".into()),
        Step::Say("finished"),
    ]);
    for args in [
        ["plugin", "marketplace", "add", REPO].as_slice(),
        &["plugin", "add", "brigade@brigade"],
    ] {
        let mut codex = sandbox.command("codex");
        codex.args(args);
        let output = finish(codex);
        assert!(output.status.success(), "{}", text(&output));
    }
    let mut codex = sandbox.command("codex");
    codex.args(["exec", "--json", "--skip-git-repo-check", "-m", "gpt-6.2-sol"]);
    codex.args(["--dangerously-bypass-approvals-and-sandbox", TASK]);
    let output = finish(codex);
    let request = sandbox.mock.requests()[0].to_string();
    for skill in skills() {
        assert!(
            request.contains(&format!("brigade:{skill}")),
            "no {skill} skill: {request}"
        );
    }
    assert_agents_tool_answered(&sandbox, &output);
}

#[test]
#[ignore = "runs the real CLI"]
fn agy_loads_the_plugin() {
    // agy names a plugin's server <plugin>_<server>.
    let sandbox = Sandbox::new(vec![
        Step::Call(
            "call_mcp_tool",
            json!({"ServerName": "brigade_brigade", "ToolName": "agents", "Arguments": {}}),
        ),
        Step::Say("finished"),
    ]);
    let mut install = sandbox.command("agy");
    install.args(["plugin", "install", PLUGIN]);
    let output = finish(install);
    assert!(output.status.success(), "{}", text(&output));
    let mut agy = sandbox.command("agy");
    agy.args([&format!("--print={TASK}"), "--output-format", "json"]);
    agy.arg("--dangerously-skip-permissions");
    let output = finish(agy);
    let request = sandbox.mock.requests()[0].to_string();
    for skill in skills() {
        assert!(
            request.contains(&format!("skills/{skill}")),
            "no {skill} skill: {request}"
        );
    }
    assert_agents_tool_answered(&sandbox, &output);
}

/// What needs a login, read without spending a run.
mod signed_in {
    use super::*;

    /// A command with this machine's own home, and so its logins, on the
    /// built-in roster and a state directory of its own.
    fn command(program: &str, state: &Path) -> Command {
        let mut command = Command::new(program);
        command.env("XDG_CONFIG_HOME", state).env("XDG_STATE_HOME", state);
        command
    }

    #[test]
    #[ignore = "reads your own accounts"]
    fn every_accounts_usage_is_read() {
        let state = tempfile::tempdir().unwrap();
        let mut brigade = command(&brigade(), state.path());
        brigade.args(["capacity", "--refresh", "--json"]);
        let output = finish(brigade);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", text(&output)));
        assert_eq!(report["refresh_failures"], json!([]), "{report:#}");
        for account in report["accounts"].as_array().unwrap() {
            assert!(!account["quotas"].as_array().unwrap().is_empty(), "{account:#}");
        }
    }

    #[test]
    #[ignore = "reads your own accounts"]
    fn agy_offers_the_rosters_models() {
        let state = tempfile::tempdir().unwrap();
        let roster = roster_file::load(&state.path().join("none.toml")).unwrap();
        let mut agy = command("agy", state.path());
        agy.arg("models");
        let listed = text(&finish(agy));
        let account = roster.find_account("agy").unwrap();
        for model in roster.model_ids(account, &brigade_domain::vars::Env::default()) {
            // agy lists a model once per effort.
            assert!(listed.contains(&format!("{model}-")), "no {model} in:\n{listed}");
        }
        // `invoke_subagent` takes a model by the name listed beside its id,
        // which the plugin makes from the agent's description.
        for agent in roster.agents() {
            for route in agent.routes.iter().filter(|route| route.account == account.name) {
                let named = format!("{}-low\t{} (Low)", route.model, agent.description);
                assert!(listed.contains(&named), "no {named} in:\n{listed}");
            }
        }
    }
}
