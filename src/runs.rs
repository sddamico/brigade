//! A run is one task handed to one agent. Every run executes in a worker
//! process in a session of its own, which starts the harness CLI in a process
//! group so cancelling stops everything the harness started. The run's
//! directory holds its request, the logs, the outcome and the lease.
//!
//! The lease is how a run notices nobody wants it any more: whoever waits on a
//! run (a forwarder's `brigade wait`, or a foreground `brigade run`) renews it,
//! and a worker whose lease lapses cancels its run. Stopping a forwarder
//! subagent, or the session it belongs to, stops the waiting and so the work.

use crate::access::Access;
use crate::effort::{Effort, Efforts};
use crate::events;
use crate::harness::Harness;
use crate::lock::write_atomic;
use crate::process::{Tree, is_alive};
use crate::roster;
use crate::run_status::RunStatus;
use crate::settings::Settings;
use crate::time::{Clock, SystemClock, local_timestamp};
use crate::vars::{Env, NeededBy, Resolved, UnsetVar};
use crate::worktree::{self, Worktree, WorktreeReport};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const POLL: Duration = Duration::from_millis(500);
/// Finished runs older than this are deleted when a new run starts.
pub const KEEP_RUNS: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// A line in worker.log, which is the worker's stderr.
pub(crate) fn note(line: &str) {
    eprintln!("{} {line}", local_timestamp(SystemClock.now()));
}
/// How long a harness gets to exit after SIGTERM before it is killed.
pub(crate) const TERM_GRACE: Duration = Duration::from_secs(5);

/// The format of run.json. A run another version wrote is dropped, not read,
/// so this goes up whenever the record changes.
pub const RUN_RECORD_VERSION: u32 = 1;

/// A run as run.json keeps it. It's brigade's own: what a run prints is a
/// `views::RunView`, which leaves out the routes' env and args.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunRecord {
    pub version: u32,
    pub id: String,
    /// Every route the run may take, in order: the agent's routes, then its
    /// fallback's. Each look for a slot goes through all of them, so a route
    /// the run passed over is taken later if it frees up first.
    pub routes: Vec<StoredRoute>,
    /// The index in `routes` of the route the run took last, or of the first
    /// before it has taken one.
    pub current: usize,
    /// The model the call chose over the first route's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_model: Option<String>,
    /// The effort the call asked for, which carries over to a route that takes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_effort: Option<Effort>,
    pub access: Access,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<Worktree>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    /// The depth the worker runs at, one more than whoever started it.
    pub depth: u32,
    pub started_at: u64,
    /// Each route the run left behind, the first time it did, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fell_back_from: Vec<LeftBehind>,
    /// How long the run waited for capacity before it ran, and what for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waited: Option<Waited>,
    /// The session the harness started on the run's last attempt that failed
    /// or hit a limit, so it can be found and resumed or deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_session: Option<HarnessSession>,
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
        Efforts(&self.efforts).supports(effort)
    }

    /// The effort a run asking for `asked` gets on this route: that one if
    /// the route takes it, otherwise the route's own.
    pub fn effort_for(&self, asked: Option<Effort>) -> Option<Effort> {
        asked.filter(|effort| self.supports(*effort)).or(self.effort)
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
            efforts: agent.efforts().as_slice().to_vec(),
            env: agent.env.clone(),
            args: agent.args.clone(),
        }
    }
}

/// A route the run didn't take, or left after hitting a limit there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LeftBehind {
    pub agent: String,
    pub account: String,
    pub harness: Harness,
    #[serde(flatten)]
    pub why: Why,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "why", rename_all = "snake_case")]
pub enum Why {
    /// A usage limit, with the harness's message about it.
    Limited { message: String },
    /// The account was running as many runs as it takes.
    Full,
}

impl LeftBehind {
    pub(crate) fn new(route: &StoredRoute, why: Why) -> LeftBehind {
        LeftBehind {
            agent: route.agent.clone(),
            account: route.account.clone(),
            harness: route.harness.clone(),
            why,
        }
    }

    fn is_on(&self, route: &LeftBehind) -> bool {
        self.agent == route.agent && self.account == route.account
    }
}

/// A session a harness started, on the route whose harness has it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HarnessSession {
    /// The index in the run's `routes` of the route the attempt ran on.
    pub route: usize,
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Waited {
    pub secs: u64,
    #[serde(flatten)]
    pub on: WaitedOn,
}

/// What a run waited for before it took a slot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "on", rename_all = "snake_case")]
pub enum WaitedOn {
    /// A free slot on a full account.
    Slot,
    /// A usage limit to reset.
    LimitReset,
    /// The run trying a limit whose backoff ran out, which holds the rest.
    Probe { run: String },
}

/// Why a run was cancelled. The `cancel` file holds it for the worker.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CancelReason {
    /// `brigade cancel`.
    User,
    /// A foreground `brigade run` got this signal.
    Interrupted { signal: i32 },
    /// Nobody renewed the lease for this long.
    LeaseLapsed { secs: u64 },
    /// The worker itself got this signal.
    WorkerSignal { signal: i32 },
}

impl RunRecord {
    /// The run's model on its route, expanded when the run started, with
    /// the route's env and args expanded now.
    pub fn resolve(&self, env: &Env) -> Result<Resolved, UnsetVar> {
        let route = self.route();
        NeededBy::route(&route.agent, &route.account).resolve(self.model().to_string(), &route.env, &route.args, env)
    }

    /// The route the run is on.
    pub fn route(&self) -> &StoredRoute {
        &self.routes[self.current]
    }

    /// The model the run uses on its route.
    pub fn model(&self) -> &str {
        self.model_on(self.current)
    }

    /// The model the run uses on `routes[route]`. A model chosen on the call
    /// belongs to the first route's harness.
    pub fn model_on(&self, route: usize) -> &str {
        match (route, &self.asked_model) {
            (0, Some(model)) => model,
            _ => &self.routes[route].model,
        }
    }

    /// None leaves the effort to the harness's own default.
    pub fn effort(&self) -> Option<Effort> {
        self.route().effort_for(self.asked_effort)
    }

    /// Notes a route the run left behind, unless it has already. Says
    /// whether it did.
    pub(crate) fn leave(&mut self, left: LeftBehind) -> bool {
        let new = !self.fell_back_from.iter().any(|earlier| earlier.is_on(&left));
        if new {
            self.fell_back_from.push(left);
        }
        new
    }

    /// Moves the run to `routes[route]`, noting the routes it passed over on
    /// the way.
    pub(crate) fn switch(&mut self, route: usize, left: Vec<LeftBehind>) {
        for passed in left {
            self.leave(passed);
        }
        self.current = route;
    }

    /// Adds a wait to the time the run has waited so far.
    pub(crate) fn add_wait(&mut self, waited: Waited) {
        let before = self.waited.as_ref().map_or(0, |w| w.secs);
        self.waited = Some(Waited {
            secs: before + waited.secs,
            on: waited.on,
        });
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
        reason: CancelReason,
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
    clock: Arc<dyn Clock>,
}

impl RunDir {
    fn at(settings: &Settings, path: PathBuf) -> RunDir {
        RunDir {
            path,
            clock: Arc::clone(&settings.clock),
        }
    }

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
                Ok(()) => return Ok((id, RunDir::at(settings, path))),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("can't create {}: {e}", path.display())),
            }
        }
    }

    pub fn open(settings: &Settings, id: &str) -> Result<(RunRecord, RunDir), OpenError> {
        let dir = RunDir::at(settings, settings.runs_dir().join(id));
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

    pub(crate) fn mark_waiting(&self) -> Result<(), String> {
        write_atomic(&self.file("waiting"), b"")
    }

    fn is_waiting(&self) -> bool {
        self.file("waiting").exists()
    }

    pub(crate) fn write_record(&self, record: &RunRecord) -> Result<(), String> {
        write_atomic(
            &self.file("run.json"),
            &serde_json::to_vec_pretty(record).expect("records serialize"),
        )
    }

    pub(crate) fn task(&self) -> Result<String, String> {
        fs::read_to_string(self.file("task.txt")).map_err(|e| format!("can't read the run's task: {e}"))
    }

    pub(crate) fn write_pid(&self, name: &str, pid: u32) -> Result<(), String> {
        write_atomic(&self.file(name), pid.to_string().as_bytes())
    }

    fn pid(&self, name: &str) -> Option<i32> {
        fs::read_to_string(self.file(name)).ok()?.trim().parse().ok()
    }

    pub(crate) fn write_outcome(&self, outcome: &Outcome) -> Result<(), String> {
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
                &record.route().agent,
                &record.route().account,
                outcome.status(),
                self.clock.now(),
            )
        {
            note(&format!("couldn't log the run's outcome as an event: {error}"));
        }
        Ok(())
    }

    pub(crate) fn outcome(&self) -> Option<Outcome> {
        let text = fs::read_to_string(self.file("result.json")).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn renew_lease(&self) -> Result<(), String> {
        write_atomic(&self.file("lease"), self.clock.now().to_string().as_bytes())
    }

    /// Whether nobody renewed the lease for longer than `lease`. One renewed
    /// "in the future", after the clock stepped back, counts as just renewed.
    pub(crate) fn lease_lapsed(&self, lease: Duration) -> bool {
        let renewed = fs::read_to_string(self.file("lease"))
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok());
        let Some(renewed) = renewed else {
            return true;
        };
        let now = self.clock.now();
        if renewed > now {
            // Set back to now, so an abandoned run doesn't also live out the
            // clock's step.
            let _ = self.renew_lease();
        }
        Duration::from_secs(now.saturating_sub(renewed)) > lease
    }

    pub(crate) fn cancel_reason(&self) -> Option<CancelReason> {
        let text = fs::read_to_string(self.file("cancel")).ok()?;
        serde_json::from_str(&text).ok()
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
    pub fn cancel(&self, reason: &CancelReason) -> Result<State, String> {
        if let State::Finished(outcome) = self.state() {
            return Ok(State::Finished(outcome));
        }
        write_atomic(
            &self.file("cancel"),
            &serde_json::to_vec(reason).expect("cancel reasons serialize"),
        )?;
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

/// How many runs are running on each account, each on its current route.
pub fn running(settings: &Settings) -> BTreeMap<String, usize> {
    let mut running: BTreeMap<String, usize> = BTreeMap::new();
    for run in list(settings).iter().filter(|run| run.state == State::Running) {
        *running.entry(run.record.route().account.clone()).or_default() += 1;
    }
    running
}

/// Whether the run `id` is running or waiting.
pub fn is_going(settings: &Settings, id: &str) -> bool {
    RunDir::open(settings, id).is_ok_and(|(_, dir)| matches!(dir.state(), State::Running | State::Waiting))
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
    entries
        .flatten()
        .map(|entry| RunDir::at(settings, entry.path()))
        .collect()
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
    let cutoff = settings.now().saturating_sub(keep.as_secs());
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

fn short_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    format!("{:06x}", (nanos ^ std::process::id().rotate_left(13)) & 0xff_ffff)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::roster::Roster;

    pub(crate) use crate::settings::test_settings as settings;

    /// A read-only run `id` on `routes`, that hasn't run yet.
    pub(crate) fn record(id: &str, routes: Vec<StoredRoute>) -> RunRecord {
        RunRecord {
            version: RUN_RECORD_VERSION,
            id: id.to_string(),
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

    /// A run brigade accepted for `route` now, waiting for a slot.
    pub(crate) fn waiting_run(settings: &Settings, route: &StoredRoute) -> (String, RunDir) {
        let (id, dir) = RunDir::allocate(settings, &route.agent).unwrap();
        let record = RunRecord {
            started_at: settings.now(),
            ..record(&id, vec![route.clone()])
        };
        dir.write_request(&record, "go").unwrap();
        (id, dir)
    }

    pub(crate) fn neon() -> StoredRoute {
        StoredRoute::from(&Roster::built_in().get("neon").unwrap().agent)
    }

    /// `agent` on `account`, taking `efforts` and set to `effort`.
    fn route(agent: &str, account: &str, efforts: &[Effort], effort: Option<Effort>) -> StoredRoute {
        StoredRoute {
            agent: agent.into(),
            account: account.into(),
            model: format!("{agent}-model"),
            efforts: efforts.to_vec(),
            effort,
            ..neon()
        }
    }

    #[test]
    fn a_fallback_route_runs_at_the_asked_effort_only_if_it_takes_it() {
        let mut run = record(
            "opus-000001",
            vec![
                route("opus", "claude", &[Effort::Low, Effort::Max], Some(Effort::Low)),
                route("sol", "codex", &[Effort::Low, Effort::Xhigh], Some(Effort::Low)),
                route("neon", "agy", &[Effort::Max], None),
            ],
        );
        run.asked_effort = Some(Effort::Max);
        assert_eq!(run.effort(), Some(Effort::Max));
        run.switch(1, Vec::new());
        assert_eq!(
            run.effort(),
            Some(Effort::Low),
            "codex doesn't take max, so sol runs at its own"
        );
        run.switch(2, Vec::new());
        assert_eq!(run.effort(), Some(Effort::Max));
        run.asked_effort = None;
        assert_eq!(
            run.effort(),
            None,
            "with nothing asked, the route's own, which leaves it to the harness"
        );
    }

    #[test]
    fn a_model_chosen_on_the_call_goes_with_the_first_route_only() {
        let mut run = record(
            "opus-000001",
            vec![route("opus", "claude", &[], None), route("sol", "codex", &[], None)],
        );
        run.asked_model = Some("example-model-30b".into());
        assert_eq!(run.model(), "example-model-30b");
        run.switch(1, Vec::new());
        assert_eq!(run.model(), "sol-model");
        run.switch(0, Vec::new());
        assert_eq!(
            run.model(),
            "example-model-30b",
            "back on the first route, the call's model again"
        );
    }

    #[test]
    fn a_route_the_run_leaves_behind_again_is_listed_once() {
        let routes = vec![
            route("opus", "claude", &[], None),
            route("opus", "agy", &[], None),
            route("opus", "claude-work", &[], None),
        ];
        let left = |route: usize, why: Why| LeftBehind::new(&routes[route], why);
        let limited = || Why::Limited {
            message: "out of usage".into(),
        };
        let mut run = record("opus-000001", routes.clone());
        run.switch(2, vec![left(0, limited()), left(1, Why::Full)]);
        assert!(run.leave(left(2, limited())));
        run.switch(1, vec![left(0, limited())]);
        assert!(
            !run.leave(left(2, limited())),
            "hitting a limit there again adds nothing"
        );
        assert_eq!(run.route().account, "agy");
        assert_eq!(
            run.fell_back_from,
            [left(0, limited()), left(1, Why::Full), left(2, limited())]
        );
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
                reason: CancelReason::User,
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
        let (settings, _) = settings(dir.path());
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
    fn a_lease_lapses_once_nobody_renewed_it_for_its_length() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let lease = settings.lease;
        clock.set(1_000);
        let (_, run) = waiting_run(&settings, &neon());

        clock.set(1_000 + lease.as_secs());
        assert!(!run.lease_lapsed(lease), "not yet at exactly its length");
        clock.set(1_001 + lease.as_secs());
        assert!(run.lease_lapsed(lease));
        run.renew_lease().unwrap();
        assert!(!run.lease_lapsed(lease));
    }

    #[test]
    fn a_lease_renewed_after_the_clock_stepped_back_counts_as_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let lease = settings.lease;
        clock.set(10_000);
        let (_, run) = waiting_run(&settings, &neon());

        clock.set(6_400);
        assert!(!run.lease_lapsed(lease));
        // Its length runs from the step, not from the renewal ahead of it.
        clock.set(6_401 + lease.as_secs());
        assert!(run.lease_lapsed(lease));
    }

    #[test]
    fn finished_runs_older_than_a_week_are_pruned_and_younger_ones_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let done = Outcome::Failed { error: "no".into() };
        clock.set(1_000_000);
        let (_, old) = waiting_run(&settings, &neon());
        old.write_outcome(&done).unwrap();
        let (_, going) = waiting_run(&settings, &neon());
        clock.set(1_000_000 + 24 * 60 * 60);
        let (_, young) = waiting_run(&settings, &neon());
        young.write_outcome(&done).unwrap();

        clock.set(1_000_000 + KEEP_RUNS.as_secs());
        assert_eq!(prune(&settings, KEEP_RUNS, None), 1);
        assert!(!old.path().exists());
        assert!(young.path().exists());
        assert!(going.path().exists(), "a run still waiting is never pruned");
    }

    #[test]
    fn prune_drops_an_unreadable_run_once_its_worker_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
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
}
