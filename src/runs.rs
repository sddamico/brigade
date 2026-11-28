//! A run is one task handed to one agent. Every run executes in a worker
//! process in a session of its own, which starts the harness CLI in a process
//! group so cancelling stops everything the harness started. The run's
//! directory holds its request, the logs, the outcome and the lease.
//!
//! The lease is how a run notices nobody wants it any more: whoever waits on a
//! run (a forwarder's `brigade wait`, or a foreground `brigade run`) renews it,
//! and a worker whose lease lapses cancels its run. Stopping a forwarder
//! subagent, or the session it belongs to, stops the waiting and so the work.

use crate::accounts::{self, Availability, Limit, Usage};
use crate::events;
use crate::harness::{Access, Effort, Harness};
use crate::invocation::{self, ParseFailure, Request};
use crate::process::Tree;
use crate::roster;
use crate::run_status::RunStatus;
use crate::settings::{DEPTH_VAR, Settings};
use crate::worktree::{self, Worktree, WorktreeReport};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const POLL: Duration = Duration::from_millis(500);
/// How often the worker saves the harness's process tree, so whoever finds the
/// worker gone can stop what it left behind.
const TREE_SAVE: Duration = Duration::from_secs(2);
/// Finished runs older than this are deleted when a new run starts.
pub const KEEP_RUNS: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Linux's limit on one command-line argument. agy takes the whole task as one.
const MAX_ARG_BYTES: usize = 128 * 1024;

/// The SIGTERM or SIGHUP sent to the worker, which then stops its run like a
/// cancel, or 0.
static STOP_REQUESTED: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_stop(signal: libc::c_int) {
    STOP_REQUESTED.store(signal, Ordering::SeqCst);
}

/// A line in worker.log, which is the worker's stderr.
fn note(line: &str) {
    eprintln!("{} {line}", accounts::local_timestamp(now()));
}
/// How often a waiting run looks for a slot on its account. Each look takes the
/// account's lock and reads every run, so it's slower than the lease checks.
const SLOT_POLL: Duration = Duration::from_secs(2);
/// Claude Code's usage windows that span every model on the account.
const ACCOUNT_WINDOWS: [&str; 2] = ["five_hour", "seven_day"];
/// How long a harness gets to exit after SIGTERM before it is killed.
const TERM_GRACE: Duration = Duration::from_secs(5);

/// The format of run.json. A run another version wrote is dropped, not read,
/// so this goes up whenever the record changes.
pub const RUN_RECORD_VERSION: u32 = 1;

/// A run as run.json keeps it. It's brigade's own: what a run prints is a
/// `views::RunView`, which leaves out the routes' env and args.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunRecord {
    pub version: u32,
    pub id: String,
    /// The route the run is on: the first it was given, or the one it moved to.
    pub route: StoredRoute,
    /// The model the run uses: the agent's, unless the call chose another.
    pub model: String,
    /// None leaves the effort to the harness's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    pub access: Access,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<Worktree>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    /// The depth the worker runs at, one more than whoever started it.
    pub depth: u32,
    pub started_at: u64,
    /// Where the task goes when `route` can't take it: the agent's other
    /// routes, then its fallback's, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next: Vec<StoredRoute>,
    /// The effort the call asked for, which carries over to a route that takes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_effort: Option<Effort>,
    /// Each route or agent the run left behind, in order; `route` is where it went.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fell_back_from: Vec<FellBack>,
    /// How long the run waited for capacity before it ran, and what for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waited: Option<Waited>,
    /// The session the harness started on a run that failed or hit a limit, so
    /// it can be found and resumed or deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_session: Option<String>,
    /// Wait for a limited account to free up instead of ending as limited.
    #[serde(default)]
    pub wait: bool,
}

/// A route as a run keeps it: what the worker needs to start the harness and
/// to take a slot on the account.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredRoute {
    pub agent: String,
    pub account: String,
    /// How many runs the account serves at once; no cap when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    pub harness: Harness,
    /// With its variables expanded when the run started.
    pub model: String,
    /// The roster's effort for the route; None leaves it to the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// The efforts the route takes: its model's in its harness.
    pub efforts: Vec<Effort>,
    /// As the roster writes them; the worker expands their variables.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

impl StoredRoute {
    pub fn supports(&self, effort: Effort) -> bool {
        self.efforts.contains(&effort)
    }
}

impl From<&roster::Agent> for StoredRoute {
    fn from(agent: &roster::Agent) -> StoredRoute {
        StoredRoute {
            agent: agent.name.clone(),
            account: agent.account.name.clone(),
            max_runs: agent.account.max_runs,
            harness: agent.harness.clone(),
            model: agent.model.clone(),
            effort: agent.effort,
            efforts: agent.efforts().to_vec(),
            env: agent.env.clone(),
            args: agent.args.clone(),
        }
    }
}

/// The route a run left before a usage limit or a full account made it switch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FellBack {
    pub agent: String,
    pub account: String,
    pub harness: Harness,
    /// Why it couldn't take the run: the harness's message about the limit,
    /// or that the account was full.
    pub error: String,
    /// False when the account was full rather than limited.
    pub limited: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Waited {
    pub secs: u64,
    pub why: String,
}

/// Why a run left a route behind.
struct Skip {
    error: String,
    limited: bool,
}

impl RunRecord {
    /// Moves the run to `next[index]`, leaving the routes before it behind.
    fn switch(mut self, index: usize, skip: Skip) -> RunRecord {
        let rest = self.next.split_off(index + 1);
        let to = self.next.pop().expect("switching to a route the run has");
        self.next = rest;
        self.fell_back_from.push(FellBack {
            agent: self.route.agent.clone(),
            account: self.route.account.clone(),
            harness: self.route.harness.clone(),
            error: skip.error,
            limited: skip.limited,
        });
        // A model chosen on the call belongs to the first route's harness.
        self.model = to.model.clone();
        self.effort = self.asked_effort.filter(|e| to.supports(*e)).or(to.effort);
        self.route = to;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Outcome {
    Done {
        /// None for a harness that reports no session, such as a custom
        /// harness with text output.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        message: String,
    },
    Failed {
        error: String,
    },
    /// The harness's account ran out of usage, so retrying now would fail too.
    Limited {
        error: String,
        /// False when brigade knew the account was limited and didn't start
        /// the harness at all.
        ran: bool,
        /// When the account frees up, if the harness said.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<u64>,
        /// With no reset time, when brigade lets one run try the account again.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_at: Option<u64>,
        /// The model the limit is on, when it isn't on the whole account.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The run trying the limit now that its backoff ran out, which holds
        /// this one back until it ends.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        probe: Option<String>,
    },
    Cancelled {
        reason: String,
    },
}

impl Outcome {
    pub fn status(&self) -> RunStatus {
        match self {
            Outcome::Done { .. } => RunStatus::Done,
            Outcome::Failed { .. } => RunStatus::Failed,
            Outcome::Limited { .. } => RunStatus::Limited,
            Outcome::Cancelled { .. } => RunStatus::Cancelled,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum State {
    Finished(Outcome),
    /// Accepted, but held until its account has capacity.
    Waiting,
    Running,
    /// The worker process is gone and never wrote an outcome.
    Lost,
}

impl State {
    pub fn status(&self) -> RunStatus {
        match self {
            State::Finished(outcome) => outcome.status(),
            State::Waiting => RunStatus::Waiting,
            State::Running => RunStatus::Running,
            State::Lost => RunStatus::Lost,
        }
    }
}

/// Why a run's record can't be read.
#[derive(Debug, PartialEq)]
pub enum OpenError {
    NoSuchRun {
        run: String,
    },
    /// Another brigade version wrote its run.json.
    OtherVersion {
        run: String,
    },
    Unreadable {
        run: String,
        error: String,
    },
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::NoSuchRun { run } => write!(f, "there's no run `{run}`"),
            OpenError::OtherVersion { run } => write!(f, "run {run} was written by another brigade version"),
            OpenError::Unreadable { run, error } => write!(f, "can't read run {run}: {error}"),
        }
    }
}

pub struct RunDir {
    path: PathBuf,
}

impl RunDir {
    /// Claims a fresh run id for `agent` and creates its directory.
    /// Run dirs hold the task and the harness's whole transcript, so only the
    /// user can read them.
    pub fn allocate(settings: &Settings, agent: &str) -> Result<(String, RunDir), String> {
        let runs = settings.runs_dir();
        fs::create_dir_all(&runs).map_err(|e| format!("can't create {}: {e}", runs.display()))?;
        let _ = fs::set_permissions(&runs, fs::Permissions::from_mode(0o700));
        loop {
            let id = format!("{agent}-{}", short_token());
            let path = runs.join(&id);
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok((id, RunDir { path })),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("can't create {}: {e}", path.display())),
            }
        }
    }

    pub fn open(settings: &Settings, id: &str) -> Result<(RunRecord, RunDir), OpenError> {
        let dir = RunDir {
            path: settings.runs_dir().join(id),
        };
        let record = dir.record()?;
        Ok((record, dir))
    }

    /// The run as it stands, which names the fallback's route once it has switched.
    pub fn record(&self) -> Result<RunRecord, OpenError> {
        let run = || self.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let unreadable = |error: &dyn fmt::Display| OpenError::Unreadable {
            run: run(),
            error: error.to_string(),
        };
        let text = match fs::read_to_string(self.file("run.json")) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(OpenError::NoSuchRun { run: run() }),
            Err(e) => return Err(unreadable(&e)),
        };
        #[derive(Deserialize)]
        struct Versioned {
            version: Option<u32>,
        }
        match serde_json::from_str::<Versioned>(&text)
            .map_err(|e| unreadable(&e))?
            .version
        {
            Some(RUN_RECORD_VERSION) => serde_json::from_str(&text).map_err(|e| unreadable(&e)),
            _ => Err(OpenError::OtherVersion { run: run() }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Drops a run that never started.
    pub fn discard(self) {
        let _ = fs::remove_dir_all(&self.path);
    }

    pub fn worktree_report(&self) -> Option<WorktreeReport> {
        let text = fs::read_to_string(self.file("worktree.json")).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    /// A new run waits until its worker takes a slot on the account, so it
    /// isn't counted against the account's runs before then.
    pub fn write_request(&self, record: &RunRecord, task: &str) -> Result<(), String> {
        self.renew_lease()?;
        self.mark_waiting()?;
        write_atomic(&self.file("task.txt"), task.as_bytes())?;
        self.write_record(record)
    }

    fn mark_waiting(&self) -> Result<(), String> {
        write_atomic(&self.file("waiting"), b"")
    }

    fn is_waiting(&self) -> bool {
        self.file("waiting").exists()
    }

    fn write_record(&self, record: &RunRecord) -> Result<(), String> {
        write_atomic(
            &self.file("run.json"),
            &serde_json::to_vec_pretty(record).expect("records serialize"),
        )
    }

    fn task(&self) -> Result<String, String> {
        fs::read_to_string(self.file("task.txt")).map_err(|e| format!("can't read the run's task: {e}"))
    }

    fn write_pid(&self, name: &str, pid: u32) -> Result<(), String> {
        write_atomic(&self.file(name), pid.to_string().as_bytes())
    }

    fn pid(&self, name: &str) -> Option<i32> {
        fs::read_to_string(self.file(name)).ok()?.trim().parse().ok()
    }

    fn write_outcome(&self, outcome: &Outcome) -> Result<(), String> {
        write_atomic(
            &self.file("result.json"),
            &serde_json::to_vec_pretty(outcome).expect("outcomes serialize"),
        )?;
        // The run's directory is <state>/runs/<id>.
        if let Ok(record) = self.record()
            && let Some(state_dir) = self.path.parent().and_then(Path::parent)
            && let Err(error) = events::run_finished(
                state_dir,
                &record.id,
                &record.route.agent,
                &record.route.account,
                outcome.status(),
                now(),
            )
        {
            note(&format!("couldn't log the run's outcome as an event: {error}"));
        }
        Ok(())
    }

    fn outcome(&self) -> Option<Outcome> {
        let text = fs::read_to_string(self.file("result.json")).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn renew_lease(&self) -> Result<(), String> {
        write_atomic(&self.file("lease"), now().to_string().as_bytes())
    }

    /// How long since a waiter renewed the lease. One renewed "in the future",
    /// after the clock stepped back, counts as just renewed.
    fn lease_age(&self) -> Duration {
        let path = self.file("lease");
        match fs::metadata(&path).and_then(|m| m.modified()) {
            Ok(renewed) => renewed.elapsed().unwrap_or_else(|_| {
                // Set back to now, so an abandoned run doesn't also live out
                // the clock's step.
                let _ = fs::File::options()
                    .write(true)
                    .open(&path)
                    .and_then(|f| f.set_modified(SystemTime::now()));
                Duration::ZERO
            }),
            Err(_) => Duration::MAX,
        }
    }

    fn cancel_reason(&self) -> Option<String> {
        fs::read_to_string(self.file("cancel")).ok()
    }

    pub fn state(&self) -> State {
        if let Some(outcome) = self.outcome() {
            return State::Finished(outcome);
        }
        match self.pid("pid") {
            Some(pid) if !is_alive(pid) => match self.outcome() {
                Some(outcome) => State::Finished(outcome),
                None => State::Lost,
            },
            // No pid yet means the starter hasn't recorded its worker yet.
            _ if self.is_waiting() => State::Waiting,
            _ => State::Running,
        }
    }

    /// Waits for the run to finish, renewing its lease meanwhile. Returns
    /// `Running` once `timeout` passes, or as soon as `interrupted` says so.
    pub fn wait(&self, timeout: Option<Duration>, interrupted: &dyn Fn() -> bool) -> State {
        // A timeout too long to add is no timeout.
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        loop {
            let _ = self.renew_lease();
            let state = match self.state() {
                State::Lost => self.reap_lost().unwrap_or(State::Lost),
                state => state,
            };
            let going = matches!(state, State::Running | State::Waiting);
            if !going || interrupted() || deadline.is_some_and(|d| Instant::now() >= d) {
                return state;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Asks the worker to stop the run, and waits for it to say it has. A run
    /// whose worker is already gone has its harness stopped here instead.
    pub fn cancel(&self, reason: &str) -> Result<State, String> {
        if let State::Finished(outcome) = self.state() {
            return Ok(State::Finished(outcome));
        }
        write_atomic(&self.file("cancel"), reason.as_bytes())?;
        let deadline = Instant::now() + TERM_GRACE * 3;
        while Instant::now() < deadline {
            match self.state() {
                State::Running | State::Waiting => std::thread::sleep(POLL),
                State::Lost => break,
                finished => return Ok(finished),
            }
        }
        self.reap_lost()
    }

    /// For a run whose worker died without recording an outcome: stops the
    /// processes the harness had started that are still running (an agent's
    /// commands run in sessions of their own, so they outlive the harness),
    /// tidies its worktree, and records the run as failed.
    pub fn reap_lost(&self) -> Result<State, String> {
        let saved: Vec<(i32, String)> = fs::read_to_string(self.file("tree.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let mut stopped = Tree::kill_saved(&saved);
        // Its process group catches what started in it after the last save.
        if let Some(harness) = self.pid("harness.pid") {
            stopped += Tree::kill_saved_group(&saved, harness);
        }
        if let Ok(record) = self.record()
            && let Some(worktree) = record.worktree.as_ref().filter(|_| record.access == Access::Write)
        {
            let report = WorktreeReport {
                worktree: worktree::tidy(worktree),
                checkout_changed: worktree::checkout_change(worktree),
            };
            let _ = write_atomic(
                &self.file("worktree.json"),
                &serde_json::to_vec_pretty(&report).expect("reports serialize"),
            );
        }
        let outcome = Outcome::Failed {
            error: format!(
                "brigade's worker process died before the run finished; brigade stopped the {stopped} \
                 process(es) the harness had left running"
            ),
        };
        if self.outcome().is_none() {
            self.write_outcome(&outcome)?;
        }
        Ok(self.state())
    }
}

/// Starts the worker for a run in a session of its own, so it outlives the
/// shell call that started it.
pub fn spawn_worker(record: &RunRecord, dir: &RunDir) -> Result<Child, String> {
    let exe = std::env::current_exe().map_err(|e| format!("can't find the brigade binary: {e}"))?;
    let log = fs::File::create(dir.file("worker.log")).map_err(|e| format!("can't create the worker log: {e}"))?;
    let mut command = Command::new(exe);
    command
        .args(["__exec", &record.id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = command.spawn().map_err(|e| format!("can't start the worker: {e}"))?;
    dir.write_pid("pid", child.id())?;
    Ok(child)
}

/// The worker's job: takes a slot on the run's account, runs the harness CLI
/// until it exits, the run is cancelled or its lease lapses, and records the
/// outcome. A limited account, known beforehand or hit during the run, hands
/// the run to its fallback when it has one.
pub fn execute(
    settings: &Settings,
    record: RunRecord,
    dir: &RunDir,
    lease: Duration,
    var: &dyn Fn(&str) -> Option<String>,
) -> Outcome {
    let on_stop: extern "C" fn(libc::c_int) = on_stop;
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, on_stop as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_stop as libc::sighandler_t);
    }
    let mut record = record;
    let task = dir.task();
    let outcome = match &task {
        Err(error) => Outcome::Failed { error: error.clone() },
        Ok(task) => loop {
            let outcome = match take_slot(settings, &record, dir, lease) {
                Slot::Taken(index, skip, waited) => {
                    if index > 0 {
                        record = record.switch(index - 1, skip.expect("a route left behind says why"));
                    }
                    if let Some(waited) = waited {
                        let before = record.waited.as_ref().map_or(0, |w| w.secs);
                        record.waited = Some(Waited {
                            secs: before + waited.secs,
                            why: waited.why,
                        });
                    }
                    // Written before it starts, so a waiter reports the route that runs.
                    if let Err(error) = dir.write_record(&record) {
                        break Outcome::Failed { error };
                    }
                    let (outcome, session) = run_harness(settings, &record, dir, task, lease, var);
                    if !matches!(outcome, Outcome::Done { .. }) && session.is_some() {
                        record.harness_session = session;
                        let _ = dir.write_record(&record);
                    }
                    outcome
                }
                Slot::Limited { limit, model, probe } => Outcome::Limited {
                    error: limit.message,
                    ran: false,
                    until: limit.until,
                    retry_at: (limit.until.is_none() && probe.is_none()).then_some(limit.retry_at),
                    model,
                    probe,
                },
                Slot::Ended(outcome) => outcome,
            };
            match &outcome {
                Outcome::Limited { error, ran: true, .. } if !record.next.is_empty() => {
                    let skip = Skip {
                        error: error.clone(),
                        limited: true,
                    };
                    record = record.switch(0, skip);
                    // The run gives up its slot and waits for one on the next route's account.
                    if let Err(error) = dir.write_record(&record).and_then(|_| dir.mark_waiting()) {
                        break Outcome::Failed { error };
                    }
                }
                // A run asked to wait outlasts a limit it hits, too.
                Outcome::Limited { ran: true, .. } if record.wait => {
                    if let Err(error) = dir.mark_waiting() {
                        break Outcome::Failed { error };
                    }
                }
                _ => break outcome,
            }
        },
    };
    let record = &record;
    // A read-only run in a worktree, such as a review of a team member's work,
    // leaves whatever is in it alone.
    if let Some(worktree) = record.worktree.as_ref().filter(|_| record.access == Access::Write) {
        let state = match &outcome {
            Outcome::Done { .. } => worktree::commit(worktree, &commit_message(record, task.as_deref().unwrap_or(""))),
            Outcome::Failed { .. } | Outcome::Limited { .. } | Outcome::Cancelled { .. } => worktree::tidy(worktree),
        };
        let report = WorktreeReport {
            worktree: state,
            checkout_changed: worktree::checkout_change(worktree),
        };
        let _ = write_atomic(
            &dir.file("worktree.json"),
            &serde_json::to_vec_pretty(&report).expect("reports serialize"),
        );
    }
    // A `brigade cancel` that gave up on the worker may have recorded the
    // outcome already.
    if dir.outcome().is_none()
        && let Err(error) = dir.write_outcome(&outcome)
    {
        return Outcome::Failed { error };
    }
    outcome
}

enum Slot {
    /// A slot on the route at this index of the run's routes, the current one
    /// first, why the current one was left behind if it was, and how long the
    /// run waited for it.
    Taken(usize, Option<Skip>, Option<Waited>),
    /// Every route is limited and the run won't wait: the first route's limit,
    /// its model when the limit is on the model alone, and the run trying it
    /// if one is.
    Limited {
        limit: Limit,
        model: Option<String>,
        probe: Option<String>,
    },
    Ended(Outcome),
}

/// Takes a slot on the first route that has capacity. Waits while a route is
/// only full, or when the run asked to wait out its limits.
fn take_slot(settings: &Settings, record: &RunRecord, dir: &RunDir, lease: Duration) -> Slot {
    let started = Instant::now();
    let mut next_look = started;
    let mut waiting_for: Option<String> = None;
    loop {
        if let Some(reason) = stop_reason(dir, lease) {
            return Slot::Ended(Outcome::Cancelled { reason });
        }
        if Instant::now() >= next_look {
            let routes = std::iter::once((&record.route, record.model.as_str()))
                .chain(record.next.iter().map(|route| (route, route.model.as_str())));
            let (mut skip, mut first_limit, mut any_full) = (None, None, false);
            for (index, (route, model)) in routes.enumerate() {
                let (limit, model, probe) = match claim(settings, route, model, &record.id, dir, now()) {
                    Ok(Availability::Free) => {
                        let waited = waiting_for.map(|why| Waited {
                            secs: started.elapsed().as_secs(),
                            why,
                        });
                        return Slot::Taken(index, skip, waited);
                    }
                    Ok(Availability::Limited { limit, model }) => (limit, model, None),
                    Ok(Availability::Probing { limit, model, probe }) => (limit, model, Some(probe)),
                    Ok(Availability::Full) => {
                        if index == 0 {
                            skip = Some(Skip {
                                error: format!("the {} account was running as many runs as it takes", route.account),
                                limited: false,
                            });
                        }
                        any_full = true;
                        continue;
                    }
                    Err(error) => return Slot::Ended(Outcome::Failed { error }),
                };
                if index == 0 {
                    skip = Some(Skip {
                        error: limit.message.clone(),
                        limited: true,
                    });
                }
                first_limit.get_or_insert(Slot::Limited { limit, model, probe });
            }
            if !any_full
                && !record.wait
                && let Some(limited) = first_limit
            {
                return limited;
            }
            waiting_for = Some(if any_full {
                "for a free slot".to_string()
            } else {
                "for a usage limit to reset".to_string()
            });
            next_look = Instant::now() + SLOT_POLL;
        }
        std::thread::sleep(POLL);
    }
}

/// The route's availability to this run, read under the account's lock so two
/// runs can't both take the last slot. On `Free` the run has taken the slot,
/// and becomes the probe of any backoff on the route that ran out.
fn claim(
    settings: &Settings,
    route: &StoredRoute,
    model: &str,
    run: &str,
    dir: &RunDir,
    now: u64,
) -> Result<Availability, String> {
    let account = &route.account;
    let _lock = accounts::lock(settings, account)?;
    let mut state = accounts::load(settings, account);
    let running = || counts(settings).get(account).map_or(0, |c| c.running);
    let availability = state.availability(model, Some(run), &running, route.max_runs, now, &|id| {
        is_going(settings, id)
    });
    if availability == Availability::Free {
        if state.claim_probe(model, run, now) {
            accounts::save(settings, account, &state)?;
        }
        fs::remove_file(dir.file("waiting")).map_err(|e| format!("can't take a slot: {e}"))?;
    }
    Ok(availability)
}

/// Runs on one account, by state.
#[derive(Clone, Copy, Debug, Default)]
pub struct Counts {
    pub running: usize,
    pub waiting: usize,
}

/// The runs going on each account.
pub fn counts(settings: &Settings) -> BTreeMap<String, Counts> {
    let mut counts: BTreeMap<String, Counts> = BTreeMap::new();
    for run in list(settings) {
        let count = counts.entry(run.record.route.account.clone()).or_default();
        match run.state {
            State::Running => count.running += 1,
            State::Waiting => count.waiting += 1,
            _ => {}
        }
    }
    counts
}

/// Whether the run `id` is running or waiting.
pub fn is_going(settings: &Settings, id: &str) -> bool {
    RunDir::open(settings, id).is_ok_and(|(_, dir)| matches!(dir.state(), State::Running | State::Waiting))
}

fn stop_reason(dir: &RunDir, lease: Duration) -> Option<String> {
    match STOP_REQUESTED.load(Ordering::SeqCst) {
        0 => {}
        libc::SIGHUP => return Some("brigade's worker got SIGHUP".to_string()),
        _ => return Some("brigade's worker got SIGTERM".to_string()),
    }
    dir.cancel_reason()
        .or_else(|| (dir.lease_age() > lease).then(|| format!("nobody waited on it for {}s", lease.as_secs())))
}

/// A run as `brigade runs` and the account checks see it.
pub struct Run {
    pub record: RunRecord,
    pub dir: RunDir,
    pub state: State,
}

/// Every run brigade can read, oldest first.
pub fn list(settings: &Settings) -> Vec<Run> {
    let mut runs: Vec<Run> = dirs(settings)
        .into_iter()
        .filter_map(|dir| {
            let record = dir.record().ok()?;
            let state = dir.state();
            Some(Run { record, dir, state })
        })
        .collect();
    runs.sort_by_key(|run| run.record.started_at);
    runs
}

fn dirs(settings: &Settings) -> Vec<RunDir> {
    let Ok(entries) = fs::read_dir(settings.runs_dir()) else {
        return Vec::new();
    };
    entries.flatten().map(|entry| RunDir { path: entry.path() }).collect()
}

/// Runs the harness once, and returns the outcome and the session the harness
/// reported, if any.
fn run_harness(
    settings: &Settings,
    record: &RunRecord,
    dir: &RunDir,
    task: &str,
    lease: Duration,
    var: &dyn Fn(&str) -> Option<String>,
) -> (Outcome, Option<String>) {
    let outcome = run_harness_once(settings, record, dir, task, lease, var);
    // A run probes a limit for one attempt. Getting through or hitting the
    // same limit again already settled it; however else the attempt ended,
    // even on another limit, the next run may try it.
    if let Err(error) = accounts::release_probe(settings, &record.route.account, &record.id) {
        note(&format!("couldn't let go of the limits the run was probing: {error}"));
    }
    let stdout = fs::read_to_string(dir.file("stdout.log")).unwrap_or_default();
    (outcome, invocation::session(&record.route.harness, &stdout))
}

fn run_harness_once(
    settings: &Settings,
    record: &RunRecord,
    dir: &RunDir,
    task: &str,
    lease: Duration,
    var: &dyn Fn(&str) -> Option<String>,
) -> Outcome {
    let last_message_file = dir.file("last-message.txt");
    let request = Request {
        harness: &record.route.harness,
        model: &record.model,
        env: &record.route.env,
        args: &record.route.args,
        effort: record.effort,
        access: record.access,
        cwd: &record.cwd,
        resume: record.resume.as_deref(),
        task,
        last_message_file: &last_message_file,
        worktree: record.worktree.as_ref(),
    };
    let invocation = match invocation::build(&request, var) {
        Ok(invocation) => invocation,
        Err(invocation::UnsetVar(name)) => {
            return Outcome::Failed {
                error: format!("`{}` needs ${name}, which isn't set", record.route.agent),
            };
        }
    };

    if let Some(arg) = invocation.args.iter().find(|a| a.len() >= MAX_ARG_BYTES) {
        return Outcome::Failed {
            error: format!(
                "`{}` takes the task as a command-line argument, and this one is {} bytes, where the system \
                 takes fewer than {MAX_ARG_BYTES}; put the long part in a file and point the task at it",
                invocation.program,
                arg.len(),
            ),
        };
    }
    let (stdout_path, stderr_path) = (dir.file("stdout.log"), dir.file("stderr.log"));
    // A run that moved to another route keeps each attempt's logs.
    if stdout_path.exists() {
        let attempt = (1..)
            .find(|n| !dir.file(&format!("stdout.{n}.log")).exists())
            .expect("a free name");
        let _ = fs::rename(&stdout_path, dir.file(&format!("stdout.{attempt}.log")));
        let _ = fs::rename(&stderr_path, dir.file(&format!("stderr.{attempt}.log")));
    }
    let (stdout, stderr) = match (fs::File::create(&stdout_path), fs::File::create(&stderr_path)) {
        (Ok(out), Ok(err)) => (out, err),
        (Err(e), _) | (_, Err(e)) => {
            return Outcome::Failed {
                error: format!("can't create the run's logs: {e}"),
            };
        }
    };
    let mut command = Command::new(&invocation.program);
    command
        .args(&invocation.args)
        .envs(invocation.env.iter().map(|(k, v)| (k, v)))
        .env(DEPTH_VAR, record.depth.to_string())
        .current_dir(&invocation.cwd)
        .stdin(if invocation.stdin.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0);
    #[cfg(target_os = "linux")]
    // SAFETY: prctl is async-signal-safe. The harness dies with the worker
    // rather than running on unwatched if the worker is killed.
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == ErrorKind::NotFound && !invocation.cwd.is_dir() => {
            return Outcome::Failed {
                error: format!("can't run in {}: it no longer exists", invocation.cwd.display()),
            };
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Outcome::Failed {
                error: format!("`{}` isn't on PATH", invocation.program),
            };
        }
        Err(e) => {
            return Outcome::Failed {
                error: format!("can't start `{}`: {e}", invocation.program),
            };
        }
    };
    let _ = dir.write_pid("harness.pid", child.id());
    note(&format!("started `{}` as pid {}", invocation.program, child.id()));
    if let Some(mut stdin) = child.stdin.take() {
        let prompt = invocation.stdin.clone();
        // A harness that exits early closes the pipe; its exit status tells the story.
        std::thread::spawn(move || {
            let _ = stdin.write_all(prompt.as_bytes());
        });
    }

    let mut next_save = Instant::now();
    let status = loop {
        if Instant::now() >= next_save {
            let saved = Tree::of(child.id() as i32).saved();
            let _ = write_atomic(
                &dir.file("tree.json"),
                &serde_json::to_vec(&saved).expect("trees serialize"),
            );
            next_save = Instant::now() + TREE_SAVE;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                return Outcome::Failed {
                    error: format!("lost track of `{}`: {e}", invocation.program),
                };
            }
        }
        if let Some(reason) = stop_reason(dir, lease) {
            note(&format!("stopping it: {reason}"));
            stop(&mut child);
            return Outcome::Cancelled { reason };
        }
        std::thread::sleep(POLL);
    };
    note(&format!("it exited with {status}"));

    let stdout = fs::read_to_string(&stdout_path).unwrap_or_default();
    let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
    let last_message = fs::read_to_string(&last_message_file).ok();
    let usage = invocation::usage(&record.route.harness, &stdout);
    let outcome = match invocation::parse(
        &record.route.harness,
        &stdout,
        &stderr,
        last_message.as_deref(),
        status.success(),
    ) {
        Ok(reply) => match (&record.resume, &reply.session) {
            (Some(asked), Some(got)) if asked != got => Outcome::Failed {
                error: format!(
                    "{} didn't continue session {asked}; it started session {got} instead, so the earlier \
                     conversation isn't in it",
                    record.route.harness.product()
                ),
            },
            _ => Outcome::Done {
                session: reply.session,
                message: reply.message,
            },
        },
        // The harness's own error already says it all; its stderr would repeat it.
        Err(ParseFailure::Limited(error)) => Outcome::Limited {
            error,
            ran: true,
            until: None,
            retry_at: None,
            model: None,
            probe: None,
        },
        Err(ParseFailure::Reported(error)) => Outcome::Failed { error },
        Err(ParseFailure::NoResult(error)) if status.success() => Outcome::Failed { error },
        Err(ParseFailure::NoResult(error)) => {
            let tail = tail_lines(&stderr, 20);
            let detail = if tail.is_empty() {
                String::new()
            } else {
                format!("\n{tail}")
            };
            Outcome::Failed {
                error: format!("`{}` exited with {status}: {error}{detail}", invocation.program),
            }
        }
    };
    note_account(settings, record, outcome, usage)
}

/// Records what the run showed about its account, and fills a limited
/// outcome in with when the account frees up.
fn note_account(settings: &Settings, record: &RunRecord, outcome: Outcome, usage: Option<Usage>) -> Outcome {
    let account = &record.route.account;
    let now = now();
    let rejected = usage.as_ref().filter(|u| u.status == "rejected");
    let rejected_until = rejected.and_then(|u| u.resets_at);
    // Claude Code names the window it hit. Its five-hour and seven-day windows
    // cover the whole account; anything else, and every other harness's limit,
    // is taken to be the model's own.
    let claude_window = rejected
        .and_then(|u| u.window.as_deref())
        .is_some_and(|w| ACCOUNT_WINDOWS.contains(&w));
    // A ChatGPT plan's usage limit covers every model on it, unless Codex says
    // which model it's for.
    let codex_plan = record.route.harness == Harness::Codex
        && matches!(&outcome, Outcome::Limited { error, .. } if !error.contains("usage limit for"));
    let account_wide = claude_window || codex_plan;
    let model = (!account_wide).then_some(record.model.as_str());
    if let Some(usage) = usage {
        let _ = accounts::record_usage(settings, account, Usage { at: now, ..usage });
    }
    match outcome {
        Outcome::Limited { error, ran, .. } => {
            // A reset already past, as from a clock or time zone that differs
            // from the harness's, is no reset time at all.
            let until = rejected_until
                .or_else(|| accounts::reset_in_message(&error, now))
                .or_else(|| claude_reset_in(record, &error, now))
                .filter(|until| *until > now);
            let limit = accounts::record_limit(settings, account, model, &error, until, now);
            Outcome::Limited {
                error,
                ran,
                until,
                retry_at: limit.ok().filter(|l| l.until.is_none()).map(|l| l.retry_at),
                model: model.map(String::from),
                probe: None,
            }
        }
        Outcome::Done { .. } => {
            let _ = accounts::record_success(settings, account, &record.model);
            outcome
        }
        outcome => outcome,
    }
}

/// Claude Code's limit message names its reset ("resets 1am
/// (America/New_York)") even when no rate-limit event came with a time.
fn claude_reset_in(record: &RunRecord, error: &str, now: u64) -> Option<u64> {
    if record.route.harness != Harness::Claude {
        return None;
    }
    let (_, when) = error.rsplit_once("resets ")?;
    accounts::claude_reset(when, now)
}

/// The task's first line as the subject, so the branch's log says what each
/// run did.
fn commit_message(record: &RunRecord, task: &str) -> String {
    format!(
        "{}\n\nbrigade run {}: {} on the {} account\n",
        subject(task),
        record.id,
        record.route.agent,
        record.route.account
    )
}

/// The task's first line of words (not a code fence or a rule), cut at a word
/// to fit 72 characters.
fn subject(task: &str) -> String {
    // A fence's character and length: "```" or "~~~", three or more.
    let fence = |l: &str| {
        let l = l.trim_start();
        let mark = l.chars().next().filter(|c| *c == '`' || *c == '~')?;
        let len = l.chars().take_while(|c| *c == mark).count();
        (len >= 3).then_some((mark, len))
    };
    let words = |l: &&str| fence(l).is_none() && l.chars().any(char::is_alphanumeric);
    // A block closes only on a fence of its own character, at least as long.
    let mut open: Option<(char, usize)> = None;
    let prose = task.lines().find(|l| {
        match (open, fence(l)) {
            (None, Some(opening)) => open = Some(opening),
            (Some((mark, len)), Some((m, n))) if m == mark && n >= len => open = None,
            _ => {}
        }
        open.is_none() && words(l)
    });
    // A task that is all code takes its first line of code.
    let line = prose.or_else(|| task.lines().find(words)).unwrap_or("").trim();
    if line.chars().count() <= 72 {
        line.to_string()
    } else {
        let cut: String = line.chars().take(71).collect();
        let whole_word = line.chars().nth(71) == Some(' ');
        let cut = match cut.rsplit_once(' ') {
            Some((head, _)) if !whole_word => head,
            _ => cut.as_str(),
        };
        format!("{}…", cut.trim_end())
    }
}

/// Deletes finished runs started longer ago than `keep`, and runs whose record
/// it can't read once their worker is gone, and returns how many.
/// A run's worktree goes with it if it's still clean at its starting commit:
/// it was only kept so the run's session could be continued there. A worktree
/// is kept while a run that stays uses it, or while `starting_in`, the cwd of
/// a run about to start, is inside it.
pub fn prune(settings: &Settings, keep: Duration, starting_in: Option<&Path>) -> usize {
    // A run whose worker and waiter both died has nobody left to stop what it
    // started, so its first chance is here.
    for run in list(settings).iter().filter(|run| matches!(run.state, State::Lost)) {
        let _ = run.dir.reap_lost();
    }
    let _ = events::prune(&settings.state_dir, KEEP_RUNS, now());
    let cutoff = now().saturating_sub(keep.as_secs());
    let (old, kept): (Vec<Run>, Vec<Run>) = list(settings)
        .into_iter()
        .partition(|run| matches!(run.state, State::Finished(_)) && run.record.started_at <= cutoff);
    let in_use: Vec<&Path> = kept
        .iter()
        .filter_map(|run| run.record.worktree.as_ref())
        .map(|worktree| worktree.path.as_path())
        .collect();
    let pruned = old
        .into_iter()
        .filter(|run| {
            if let Some(worktree) = run
                .record
                .worktree
                .as_ref()
                .filter(|_| run.record.access == Access::Write)
                .filter(|w| !in_use.contains(&w.path.as_path()))
                .filter(|w| starting_in.is_none_or(|cwd| !cwd.starts_with(&w.path)))
            {
                worktree::tidy_abandoned(worktree);
            }
            fs::remove_dir_all(run.dir.path()).is_ok()
        })
        .count();
    // brigade can't wait on, cancel or count a run another version wrote. A
    // directory with no record yet is a run being started, so it stays.
    let unreadable = dirs(settings)
        .into_iter()
        .filter(|dir| {
            matches!(
                dir.record(),
                Err(OpenError::OtherVersion { .. } | OpenError::Unreadable { .. })
            )
        })
        .filter(|dir| !dir.pid("pid").is_some_and(is_alive))
        .filter(|dir| fs::remove_dir_all(dir.path()).is_ok())
        .count();
    pruned + unreadable
}

/// SIGTERM to everything the harness started, then SIGKILL to whatever is left.
fn stop(child: &mut Child) {
    let pid = child.id() as i32;
    let mut tree = Tree::of(pid);
    tree.signal(libc::SIGTERM);
    let deadline = Instant::now() + TERM_GRACE;
    let mut exited = false;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    note(if exited {
        "it stopped on SIGTERM"
    } else {
        "it was still running after SIGTERM, so it got SIGKILL"
    });
    // Whatever the harness started while it was shutting down.
    tree.merge(Tree::of(pid));
    tree.signal(libc::SIGKILL);
    let _ = child.wait();
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn short_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    format!("{:06x}", (nanos ^ std::process::id().rotate_left(13)) & 0xff_ffff)
}

fn is_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, contents)
        .and_then(|()| fs::rename(&tmp, path))
        .map_err(|e| format!("can't write {}: {e}", path.display()))
}

fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roster::Roster;

    fn settings(dir: &Path) -> Settings {
        Settings::from_env(|name| match name {
            "HOME" => Some(dir.display().to_string()),
            "XDG_STATE_HOME" => Some(dir.join("state").display().to_string()),
            _ => None,
        })
        .unwrap()
    }

    /// A run brigade accepted for `route`, waiting for a slot.
    fn waiting_run(settings: &Settings, route: &StoredRoute) -> (String, RunDir) {
        let (id, dir) = RunDir::allocate(settings, &route.agent).unwrap();
        let record = RunRecord {
            version: RUN_RECORD_VERSION,
            id: id.clone(),
            route: route.clone(),
            model: route.model.clone(),
            effort: None,
            access: Access::ReadOnly,
            cwd: PathBuf::from("/"),
            worktree: None,
            resume: None,
            depth: 1,
            started_at: 0,
            next: Vec::new(),
            asked_effort: None,
            fell_back_from: Vec::new(),
            waited: None,
            harness_session: None,
            wait: false,
        };
        dir.write_request(&record, "go").unwrap();
        (id, dir)
    }

    fn neon() -> StoredRoute {
        StoredRoute::from(&Roster::built_in().get("neon").unwrap().agent)
    }

    /// Records a backoff limit on the route's model, and returns when it runs out.
    fn backoff(settings: &Settings, route: &StoredRoute) -> u64 {
        accounts::record_limit(
            settings,
            &route.account,
            Some(&route.model),
            "credits too low",
            None,
            1_000,
        )
        .unwrap()
        .retry_at
    }

    #[test]
    fn the_first_run_past_a_backoff_becomes_the_probe_and_the_next_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let neon = neon();
        let ran_out = backoff(&settings, &neon);
        let (first, first_dir) = waiting_run(&settings, &neon);
        let (second, second_dir) = waiting_run(&settings, &neon);

        assert_eq!(
            claim(&settings, &neon, &neon.model, &first, &first_dir, ran_out),
            Ok(Availability::Free)
        );
        assert_eq!(first_dir.state(), State::Running);
        let state = accounts::load(&settings, &neon.account);
        assert_eq!(state.models[&neon.model].probe.as_deref(), Some(first.as_str()));

        match claim(&settings, &neon, &neon.model, &second, &second_dir, ran_out) {
            Ok(Availability::Probing { probe, .. }) => assert_eq!(probe, first),
            other => panic!("the second run should be held by the probe: {other:?}"),
        }
        assert_eq!(second_dir.state(), State::Waiting);
    }

    #[test]
    fn a_run_that_finds_the_account_full_doesnt_become_the_probe() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let mut neon = neon();
        neon.max_runs = Some(1);
        let ran_out = backoff(&settings, &neon);
        let (_, going) = waiting_run(&settings, &neon);
        fs::remove_file(going.file("waiting")).unwrap();
        let (run, run_dir) = waiting_run(&settings, &neon);

        assert_eq!(
            claim(&settings, &neon, &neon.model, &run, &run_dir, ran_out),
            Ok(Availability::Full)
        );
        let state = accounts::load(&settings, &neon.account);
        assert_eq!(state.models[&neon.model].probe, None);
    }

    #[test]
    fn every_outcome_is_tagged_with_its_run_status() {
        let outcomes = [
            Outcome::Done {
                session: None,
                message: "done".into(),
            },
            Outcome::Failed { error: "no".into() },
            Outcome::Limited {
                error: "credits too low".into(),
                ran: true,
                until: None,
                retry_at: None,
                model: None,
                probe: None,
            },
            Outcome::Cancelled {
                reason: "interrupted".into(),
            },
        ];
        for outcome in &outcomes {
            let written = serde_json::to_value(outcome).unwrap();
            assert_eq!(written["status"], serde_json::to_value(outcome.status()).unwrap());
        }
        let statuses: Vec<RunStatus> = outcomes.iter().map(Outcome::status).collect();
        assert_eq!(statuses, RunStatus::FINISHED);
    }

    #[test]
    fn a_record_from_another_version_is_reported_as_that_not_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let (id, run_dir) = waiting_run(&settings, &neon());
        assert!(RunDir::open(&settings, &id).is_ok());

        let mut record: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(run_dir.file("run.json")).unwrap()).unwrap();
        record["version"] = (RUN_RECORD_VERSION + 1).into();
        fs::write(run_dir.file("run.json"), record.to_string()).unwrap();
        assert_eq!(
            RunDir::open(&settings, &id).err(),
            Some(OpenError::OtherVersion { run: id.clone() })
        );
        // Records from before the version field have none.
        record.as_object_mut().unwrap().remove("version");
        fs::write(run_dir.file("run.json"), record.to_string()).unwrap();
        assert_eq!(
            RunDir::open(&settings, &id).err(),
            Some(OpenError::OtherVersion { run: id.clone() })
        );
        assert_eq!(
            RunDir::open(&settings, "neon-000000").err(),
            Some(OpenError::NoSuchRun {
                run: "neon-000000".into()
            })
        );
    }

    #[test]
    fn prune_drops_an_unreadable_run_once_its_worker_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let mut gone = Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        let other_version = |worker: u32| {
            let (_, run_dir) = waiting_run(&settings, &neon());
            fs::write(run_dir.file("run.json"), r#"{"id": "neon-1", "agent": {}}"#).unwrap();
            run_dir.write_pid("pid", worker).unwrap();
            run_dir
        };
        let finished = other_version(gone.id());
        let going = other_version(std::process::id());
        let (_, starting) = RunDir::allocate(&settings, "neon").unwrap();

        assert_eq!(prune(&settings, KEEP_RUNS, None), 1);
        assert!(!finished.path().exists());
        assert!(going.path().exists(), "its worker is still running");
        assert!(starting.path().exists(), "a run being started has no record yet");
    }

    #[test]
    fn a_commit_subject_is_the_tasks_first_line_of_words_cut_at_a_word() {
        assert_eq!(subject("\n\n  Fix the parser\nmore"), "Fix the parser");
        assert_eq!(subject("```\nfn main() {}\n```"), "fn main() {}");
        assert_eq!(subject("```diff\n- old\n+ new\n```\napply this"), "apply this");
        assert_eq!(
            subject("  ~~~rust\n  fn main() {}\n  ~~~\nAdd a main function"),
            "Add a main function"
        );
        assert_eq!(subject("~~~\ncode only\n~~~"), "code only");
        assert_eq!(subject("~~~md\n```\ninside\n~~~\nProse after"), "Prose after");
        assert_eq!(subject("````\n```\nnested\n````\nAfter"), "After");
        let words = format!("{} yyyy zzzz more", "x".repeat(66));
        assert_eq!(subject(&words), format!("{} yyyy…", "x".repeat(66)));
        let split = format!("{} yyyyyy zzzz", "x".repeat(66));
        assert_eq!(subject(&split), format!("{}…", "x".repeat(66)));
        assert_eq!(subject(&"x".repeat(100)), format!("{}…", "x".repeat(71)));
        assert_eq!(subject(&"x".repeat(72)), "x".repeat(72));
    }
}
