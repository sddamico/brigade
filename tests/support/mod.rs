//! The sandbox the cli and crash suites run brigade in, against the fake
//! harness CLIs, and what sets those up and reads what came of it.

use brigade_backend::accounts;
use brigade_backend::lock::write_atomic;
use brigade_backend::roster_file;
use brigade_backend::time::{Clock, SystemClock};
use brigade_domain::limits::AccountState;
use brigade_domain::roster::Roster;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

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

const FAKE_LOG: &str = "FAKE_LOG";
const FAKE_FIXTURES: &str = "FAKE_FIXTURES";

pub const FAKE_AGY_WITHOUT_USAGE: &str = "FAKE_AGY_WITHOUT_USAGE";
pub const FAKE_BRANCH: &str = "FAKE_BRANCH";
pub const FAKE_CASE: &str = "FAKE_CASE";
pub const FAKE_COMMIT: &str = "FAKE_COMMIT";
pub const FAKE_DETACH: &str = "FAKE_DETACH";
pub const FAKE_DETACHED_CHILD: &str = "FAKE_DETACHED_CHILD";
pub const FAKE_DIRTY: &str = "FAKE_DIRTY";
pub const FAKE_ESCAPE: &str = "FAKE_ESCAPE";
pub const FAKE_FAIL: &str = "FAKE_FAIL";
pub const FAKE_FIRST: &str = "FAKE_FIRST";
pub const FAKE_HOLD: &str = "FAKE_HOLD";
pub const FAKE_LEAVE: &str = "FAKE_LEAVE";
pub const FAKE_LIMIT: &str = "FAKE_LIMIT";
pub const FAKE_NEW_SESSION: &str = "FAKE_NEW_SESSION";
pub const FAKE_OTHER_COMMIT: &str = "FAKE_OTHER_COMMIT";
pub const FAKE_RENAME_BRANCH: &str = "FAKE_RENAME_BRANCH";
pub const FAKE_SWITCH: &str = "FAKE_SWITCH";
pub const FAKE_RESETS_AT: &str = "FAKE_RESETS_AT";
pub const FAKE_SLEEP: &str = "FAKE_SLEEP";
pub const FAKE_USED_UP: &str = "FAKE_USED_UP";
pub const FAKE_WRITE: &str = "FAKE_WRITE";

/// A codex account with one slot for sol and astra.
pub const ONE_SLOT_CODEX: &str = "\
[[account]]
name = \"codex\"
harness = \"codex\"
agents = [\"sol\", \"astra\"]
max_runs = 1
";

/// The binary these tests drive: the one cargo just built, or the one
/// `BRIGADE_BINARY` names, as when a release's are checked.
pub fn brigade() -> String {
    std::env::var("BRIGADE_BINARY").unwrap_or_else(|_| env!("CARGO_BIN_EXE_brigade").into())
}

pub struct Sandbox {
    _dir: tempfile::TempDir,
    // Canonical, since macOS temp dirs sit behind the /var -> /private/var link.
    root: PathBuf,
}

impl Sandbox {
    pub fn new() -> Sandbox {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        // Linked, since a fake written per sandbox could still be open for
        // writing in a process another test forks, and then wouldn't run.
        let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-cli.sh");
        assert_ne!(
            fs::metadata(fake).unwrap().permissions().mode() & 0o111,
            0,
            "{fake} has to be executable"
        );
        for name in ["claude", "codex", "agy", "muse-code"] {
            symlink(fake, bin.join(name)).unwrap();
        }
        fs::create_dir_all(root.join("work")).unwrap();
        Sandbox { _dir: dir, root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn work(&self) -> PathBuf {
        self.root().join("work").canonicalize().unwrap()
    }

    pub fn state(&self) -> PathBuf {
        self.root().join("state/brigade")
    }

    pub fn runs_dir(&self) -> PathBuf {
        self.state().join("runs")
    }

    pub fn run_dir(&self, id: &str) -> PathBuf {
        self.runs_dir().join(id)
    }

    pub fn user_roster_file(&self) -> PathBuf {
        self.root().join("config/brigade/roster.toml")
    }

    pub fn user_roster(&self, text: &str) {
        let path = self.user_roster_file();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// The roster runs in the sandbox see.
    pub fn roster(&self) -> Roster {
        roster_file::load(&self.user_roster_file()).unwrap()
    }

    pub fn process(&self, program: &str) -> Command {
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
            .env(FAKE_LOG, self.root().join("calls"))
            .env(FAKE_FIXTURES, concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures"))
            .stdin(Stdio::null());
        command
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = self.process(&brigade());
        command.args(args);
        command
    }

    pub fn brigade(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    pub fn brigade_with_stdin(&self, args: &[&str], stdin: &str) -> Output {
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

    /// Runs `brigade run` with `FAKE_LIMIT` set to `cli`, checks it ended
    /// limited (exit 4), and returns the output.
    pub fn hit_limit(&self, cli: &str, args: &[&str]) -> Output {
        self.hit_limit_with(cli, args, &[])
    }

    pub fn hit_limit_with(&self, cli: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        let output = self
            .command(&["run"])
            .args(args)
            .env(FAKE_LIMIT, cli)
            .envs(env.iter().copied())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
        output
    }

    pub fn call(&self, cli: &str, file: &str) -> String {
        fs::read_to_string(self.root().join("calls").join(cli).join(file)).unwrap()
    }

    pub fn env_var(&self, cli: &str, name: &str) -> Option<String> {
        let prefix = format!("{name}=");
        self.call(cli, "env")
            .lines()
            .find_map(|line| line.strip_prefix(&prefix).map(str::to_string))
    }

    pub fn args(&self, cli: &str) -> Vec<String> {
        self.call(cli, "args")
            .split("\n--\n")
            .filter(|a| !a.is_empty())
            .map(String::from)
            .collect()
    }

    pub fn harness_pid(&self, cli: &str) -> i32 {
        await_pid(&self.root().join("calls").join(cli).join("pid"))
    }

    /// The process that does a run's work, once it's there.
    pub fn worker(&self, run: &str) -> i32 {
        let mut worker = None;
        assert!(
            eventually(|| {
                let listed = Command::new("ps")
                    .args(["-A", "-ww", "-o", "pid=,args="])
                    .output()
                    .unwrap();
                worker = stdout(&listed)
                    .lines()
                    .find(|line| line.contains(" __exec ") && line.trim_end().ends_with(run))
                    .and_then(|line| line.split_whitespace().next()?.parse().ok());
                worker.is_some()
            }),
            "{run} has no worker"
        );
        worker.unwrap()
    }

    /// The parent the Blood port gives a run's worker on Linux, which is then
    /// the process the run has the pid of.
    pub fn minder(&self, run: &str) -> Option<i32> {
        let started = await_pid(&self.run_dir(run).join("pid"));
        (self.worker(run) != started).then_some(started)
    }

    /// Lets the runs of `cli` that `FAKE_HOLD` keeps working finish.
    pub fn release(&self, cli: &str) {
        let log = self.root().join("calls").join(cli);
        fs::create_dir_all(&log).unwrap();
        fs::write(log.join("released"), "").unwrap();
    }

    /// Has the next runs of `cli` under `FAKE_HOLD` wait for a release again,
    /// and `harness_pid` wait for the next one to start.
    pub fn hold_again(&self, cli: &str) {
        let log = self.root().join("calls").join(cli);
        for left in ["released", "pid"] {
            fs::remove_file(log.join(left)).unwrap();
        }
    }

    /// When the run's lease was last renewed, in epoch seconds.
    pub fn lease(&self, run: &str) -> u64 {
        let lease = fs::read_to_string(self.run_dir(run).join("lease")).unwrap();
        lease.trim().parse().unwrap()
    }

    /// Has the run's lease read as last renewed a day ago, which lapses it
    /// unless someone still renews it.
    pub fn lapse_lease(&self, run: &str) {
        let a_day_ago = now() - 24 * 60 * 60;
        write_atomic(&self.run_dir(run).join("lease"), a_day_ago.to_string().as_bytes()).unwrap();
    }

    /// Puts `script` on the sandbox's PATH as `program`, in place of any fake
    /// there. Another process writes it: a file this one had open for writing
    /// could still be open in a child another test forks meanwhile, and
    /// running it would then fail with "Text file busy".
    pub fn stand_in(&self, program: &str, script: &str) {
        let path = self.root().join("bin").join(program);
        // Written through the link, it would replace the checked-in fake.
        if path.is_symlink() {
            fs::remove_file(&path).unwrap();
        }
        let mut writer = Command::new("sh")
            .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = writer.stdin.take().unwrap();
        stdin.write_all(format!("#!/bin/sh\n{script}").as_bytes()).unwrap();
        drop(stdin);
        assert!(writer.wait().unwrap().success(), "couldn't write {}", path.display());
    }

    pub fn git_in(&self, dir: &Path, args: &[&str]) -> String {
        let output = self.process("git").args(args).current_dir(dir).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", stderr(&output));
        stdout(&output)
    }

    pub fn git(&self, args: &[&str]) -> String {
        self.git_in(&self.work(), args)
    }

    /// Makes the sandbox's work dir a repo with one commit and a `pkg/` subdirectory.
    pub fn repo(&self) -> PathBuf {
        let work = self.work();
        self.git(&["init", "-q", "-b", "main"]);
        fs::create_dir_all(work.join("pkg")).unwrap();
        fs::write(work.join("pkg/inner.txt"), "v1\n").unwrap();
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "start"]);
        work
    }
}

pub fn account_state(sandbox: &Sandbox, account: &str) -> AccountState {
    let path = sandbox.state().join(format!("accounts/{account}.json"));
    accounts::read(&fs::read_to_string(path).unwrap()).unwrap()
}

/// Changes an account's stored state the way brigade writes it, in one step.
pub fn edit_account(sandbox: &Sandbox, account: &str, edit: impl FnOnce(&mut AccountState)) {
    let path = sandbox.state().join(format!("accounts/{account}.json"));
    let mut state = match fs::read_to_string(&path) {
        Ok(text) => accounts::read(&text).unwrap(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => AccountState::default(),
        Err(error) => panic!("read {}: {error}", path.display()),
    };
    edit(&mut state);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let staged = path.with_extension("edit");
    fs::write(&staged, accounts::written(&state)).unwrap();
    fs::rename(staged, path).unwrap();
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

pub fn now() -> u64 {
    SystemClock.now()
}

/// How long something that should happen gets, on however slow a machine. Only
/// a test that fails waits this long.
pub const SOON: Duration = Duration::from_secs(60);

/// Longer than any test looks at it: a harness that outlives what should have
/// stopped it is still there to be found.
pub const LONG_SLEEP: &str = "300";

/// Whether `condition` holds before long.
pub fn eventually(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + SOON;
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

pub fn await_pid(path: &Path) -> i32 {
    let mut pid = None;
    assert!(
        eventually(|| {
            pid = fs::read_to_string(path).ok().and_then(|text| text.trim().parse().ok());
            pid.is_some()
        }),
        "no pid in {}",
        path.display()
    );
    pid.unwrap()
}

pub fn json_of(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("not JSON ({e}): {}{}", stdout(output), stderr(output)))
}

/// A `brigade mcp` session: requests go to its stdin, and each line it prints
/// is a response or a notification.
pub struct Mcp {
    pub child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<serde_json::Value>,
    unread: Vec<serde_json::Value>,
    next_id: u64,
    /// The `_meta` every request carries, as a 2026-07-28 host sends it.
    meta: Option<serde_json::Value>,
}

/// How a host offers its roots.
#[derive(Clone, Copy)]
pub enum RootsOffer {
    Initialize,
    Meta,
}

/// How a host answers the server's `roots/list`.
pub enum RootsAnswer<'a> {
    Roots(&'a [&'a Path]),
    Error,
    Silence,
}

impl Mcp {
    pub fn start(mut command: Command) -> Mcp {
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

    pub fn send(&mut self, message: serde_json::Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    /// The first unread message `wanted` picks, waiting up to `within`.
    pub fn next(&mut self, within: Duration, wanted: impl Fn(&serde_json::Value) -> bool) -> Option<serde_json::Value> {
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

    pub fn request(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let id = self.ask(method, params);
        self.next(Duration::from_secs(70), |m| m["id"] == id)
            .unwrap_or_else(|| panic!("no reply to {method}"))
    }

    /// Sends a request and returns its id.
    pub fn ask(&mut self, method: &str, mut params: serde_json::Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        if let Some(meta) = &self.meta {
            params["_meta"] = meta.clone();
        }
        self.send(serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    /// A tool's result, parsed from its text, and whether it's an error.
    pub fn call(&mut self, tool: &str, arguments: serde_json::Value) -> (serde_json::Value, bool) {
        let reply = self.request(
            "tools/call",
            serde_json::json!({ "name": tool, "arguments": arguments }),
        );
        Mcp::tool_result(&reply)
    }

    /// Opens the session as a host that offers its roots: in `initialize`
    /// before 2026-07-28, in each request's `_meta` since, as agy does.
    pub fn offer_roots(&mut self, offer: RootsOffer) {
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
    pub fn run_in_roots(
        &mut self,
        arguments: serde_json::Value,
        answer: RootsAnswer,
    ) -> (serde_json::Value, bool, bool) {
        let id = self.ask(
            "tools/call",
            serde_json::json!({ "name": "run", "arguments": arguments }),
        );
        let reply_or_ask = |m: &serde_json::Value| m["id"] == id || m["method"] == "roots/list";
        let mut message = self.next(SOON, reply_or_ask).expect("no reply to run");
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
            message = self.next(SOON, |m| m["id"] == id).expect("no reply to run");
        }
        let (result, failed) = Mcp::tool_result(&message);
        (result, failed, asked)
    }

    pub fn tool_result(reply: &serde_json::Value) -> (serde_json::Value, bool) {
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{reply}"));
        let value = serde_json::from_str(text).unwrap_or_else(|_| serde_json::json!(text));
        (value, reply["result"]["isError"] == true)
    }

    pub fn notification(&mut self, method: &str, within: Duration) -> Option<serde_json::Value> {
        self.next(within, |m| m["method"] == method)
    }

    /// Closes the server's stdin, as a host does when its session ends.
    pub fn close(&mut self) {
        self.stdin = None;
        drop(self.child.wait());
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}
