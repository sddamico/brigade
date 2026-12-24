//! What the backend's unit tests share: settings on a clock a test sets, runs
//! in a state directory, a custom harness and git. The frontends' tests have
//! `testing.rs`, since a crate's tests can't use another crate's test code.

use crate::access::Access;
use crate::custom::{CustomHarness, OutputSpec, Pointers};
use crate::effort::Effort;
use crate::roster_file;
use crate::run_id::RunId;
use crate::runs::{RUN_RECORD_VERSION, RunDir, RunRecord, StoredRoute};
use crate::settings::{Probes, Settings};
use crate::time::Clock;
use crate::vars::Env;
use crate::worktree::without_repo_vars;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug)]
pub(crate) struct FixedClock {
    now: AtomicU64,
    next_reading: Mutex<Option<Meanwhile>>,
}

/// What a test has happen in the middle of what it calls.
struct Meanwhile(Box<dyn FnOnce() + Send>);

impl fmt::Debug for Meanwhile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Meanwhile")
    }
}

impl FixedClock {
    pub(crate) fn set(&self, now: u64) {
        self.now.store(now, Ordering::SeqCst);
    }

    /// Has `happens` happen the next time anything reads this clock, as when
    /// another process acts partway through a rule that reads the time.
    pub(crate) fn when_next_read(&self, happens: impl FnOnce() + Send + 'static) {
        *self.next_reading.lock().unwrap() = Some(Meanwhile(Box::new(happens)));
    }
}

impl Clock for FixedClock {
    fn now(&self) -> u64 {
        let meanwhile = self.next_reading.lock().unwrap().take();
        if let Some(Meanwhile(happens)) = meanwhile {
            happens();
        }
        self.now.load(Ordering::SeqCst)
    }
}

/// Settings under `dir`, on a clock at 1,000 that the test can set.
pub(crate) fn settings(dir: &Path) -> (Settings, Arc<FixedClock>) {
    let clock = Arc::new(FixedClock {
        now: AtomicU64::new(1_000),
        next_reading: Mutex::new(None),
    });
    let env = Env::from_pairs([("HOME", dir.to_str().unwrap())]);
    let settings = Settings::new(env, Probes::default(), clock.clone()).unwrap();
    (settings, clock)
}

/// The built-in roster's route for neon.
pub(crate) fn neon() -> StoredRoute {
    let roster = roster_file::built_in();
    let neon = &roster.agent("neon").unwrap().routes.first;
    StoredRoute::from((neon, roster.account_of(neon)))
}

/// A read-only run `id` on `routes`, that hasn't run yet.
pub(crate) fn record(id: &str, routes: Vec<StoredRoute>) -> RunRecord {
    RunRecord {
        version: RUN_RECORD_VERSION,
        id: RunId::parse(id).unwrap(),
        routes,
        current: 0,
        asked_model: None,
        asked_effort: None,
        access: Access::ReadOnly,
        cwd: PathBuf::from("/"),
        worktree: None,
        resume: None,
        depth: 1,
        started_at: 0,
        fell_back_from: Vec::new(),
        waited: None,
        harness_session: None,
        wait: false,
    }
}

/// A run brigade accepted for `route` now, waiting for a slot, with this
/// test process standing in as its worker.
pub(crate) fn waiting_run(settings: &Settings, route: &StoredRoute) -> (RunId, RunDir) {
    waiting_run_on(settings, vec![route.clone()])
}

/// The same, on `routes`.
pub(crate) fn waiting_run_on(settings: &Settings, routes: Vec<StoredRoute>) -> (RunId, RunDir) {
    let (id, dir) = RunDir::allocate(settings, &routes[0].agent).unwrap();
    let record = RunRecord {
        started_at: settings.now(),
        ..record(id.as_str(), routes)
    };
    dir.write_request(&record, "go").unwrap();
    dir.write_pid(std::process::id()).unwrap();
    (id, dir)
}

pub(crate) fn pointers() -> Pointers {
    Pointers {
        reply: "/result".into(),
        session: Some("/session_id".into()),
        error: Some("/error".into()),
        limit_signs: vec!["usage limit".into()],
    }
}

/// A custom harness that prints its reply as `output` says.
pub(crate) fn muse(output: OutputSpec) -> CustomHarness {
    CustomHarness {
        name: "muse".into(),
        product: Some("Muse Code".into()),
        program: "muse-code".into(),
        args: vec!["exec".into(), "--model".into(), "{model}".into()],
        efforts: vec![Effort::Low, Effort::High],
        effort_args: vec!["--effort={effort}".into()],
        read_only_args: vec!["--read-only".into()],
        write_args: vec!["--yolo".into()],
        resume_args: vec!["--resume".into(), "{session}".into()],
        output,
        host: None,
    }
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
