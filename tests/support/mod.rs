//! The sandbox the cli and crash suites run brigade in, against the fake
//! harness CLIs, and what sets those up and reads what came of it.

use brigade::accounts::AccountState;
use brigade::lock::write_atomic;
use brigade::roster::Roster;
use brigade::time::{Clock, SystemClock};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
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
        Roster::load(&self.user_roster_file()).unwrap()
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

    /// Lets the runs of `cli` that `FAKE_HOLD` keeps working finish.
    pub fn release(&self, cli: &str) {
        let log = self.root().join("calls").join(cli);
        fs::create_dir_all(&log).unwrap();
        fs::write(log.join("released"), "").unwrap();
    }

    /// Has the next runs of `cli` under `FAKE_HOLD` wait for a release again.
    pub fn hold_again(&self, cli: &str) {
        fs::remove_file(self.root().join("calls").join(cli).join("released")).unwrap();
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
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// Changes an account's stored state the way brigade writes it, in one step.
pub fn edit_account(sandbox: &Sandbox, account: &str, edit: impl FnOnce(&mut AccountState)) {
    let path = sandbox.state().join(format!("accounts/{account}.json"));
    let mut state = match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => AccountState::default(),
        Err(error) => panic!("read {}: {error}", path.display()),
    };
    edit(&mut state);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let staged = path.with_extension("edit");
    fs::write(&staged, serde_json::to_string(&state).unwrap()).unwrap();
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
