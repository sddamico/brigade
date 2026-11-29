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
        Efforts(&self.efforts).supports(effort)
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
pub(crate) struct Skip {
    pub(crate) error: String,
    pub(crate) limited: bool,
}

impl RunRecord {
    /// The run's model, expanded when the run started, with its route's env
    /// and args expanded now.
    pub fn resolve(&self, env: &Env) -> Result<Resolved, UnsetVar> {
        let route = &self.route;
        NeededBy::route(&route.agent, &route.account).resolve(self.model.clone(), &route.env, &route.args, env)
    }

    /// Moves the run to `next[index]`, leaving the routes before it behind.
    pub(crate) fn switch(mut self, index: usize, skip: Skip) -> RunRecord {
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
                &record.route.agent,
                &record.route.account,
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

    pub(crate) fn cancel_reason(&self) -> Option<String> {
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

    /// A run brigade accepted for `route`, waiting for a slot.
    pub(crate) fn waiting_run(settings: &Settings, route: &StoredRoute) -> (String, RunDir) {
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
            started_at: settings.now(),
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

    pub(crate) fn neon() -> StoredRoute {
        StoredRoute::from(&Roster::built_in().get("neon").unwrap().agent)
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
