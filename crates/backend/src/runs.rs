//! A run is one task handed to one agent. Every run executes in a worker
//! process in a session of its own, which starts the harness CLI in a process
//! group so cancelling stops everything the harness started. The run's
//! directory holds its request, the logs, the outcome and the lease.
//!
//! The lease is how a run notices nobody wants it any more: whoever waits on a
//! run (a forwarder's `brigade wait`, or a foreground `brigade run`) renews it,
//! and a worker whose lease lapses cancels its run. Stopping a forwarder
//! subagent, or the session it belongs to, stops the waiting and so the work.

use crate::accounts::{ChangeError, Unreadable};
use crate::events::{self, LogError};
use crate::json;
use crate::lock::{FileLock, is_held, lock, lock_dir, write_atomic};
use crate::process::{Tree, is_alive, signal_name};
use crate::settings::Settings;
use crate::stored::limit::{StoredCause, StoredLifts, scope};
use crate::stored::roster::{StoredOrigin, StoredSwitch, StoredTurnOff};
use crate::stored::text;
use crate::time::DAY_SECS;
#[cfg(test)]
use crate::worktree::WorktreeState;
use crate::worktree::{self, CantBranch, CreateError, Finish, Worktree, WorktreeReport};
use brigade_domain::access::Access;
use brigade_domain::effort::Effort;
use brigade_domain::events::Kind as EventKind;
use brigade_domain::harness::{self, Harness};
use brigade_domain::limits::{Cause, Lifts, LimitInEffect, Scope};
use brigade_domain::names::{AccountName, AgentName};
use brigade_domain::roster;
use brigade_domain::run_id::RunId;
use brigade_domain::run_status::RunStatus;
use brigade_domain::vars::{Env, NeededBy, Resolved, UnsetVar, VarGap};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const POLL: Duration = Duration::from_millis(500);
/// Finished runs older than this are deleted when a new run starts.
pub const KEEP_RUNS: Duration = Duration::from_secs(7 * DAY_SECS);
/// How long a harness gets to exit after SIGTERM before it is killed.
pub(crate) const TERM_GRACE: Duration = Duration::from_secs(5);
/// How long a cancel waits for the worker to stop the harness and tidy up
/// before it reports the run as still stopping.
pub const CANCEL_GRACE: Duration = Duration::from_secs(15);
/// How long whoever starts a run has, from writing its request to recording
/// its worker, which takes milliseconds. A run with no worker after that
/// lost its starter before it got one.
const START_WINDOW: Duration = Duration::from_secs(30);

/// The format of run.json, and of the outcome in result.json, which only a
/// run of this version is read for. A run another version wrote is dropped,
/// not read, so this goes up whenever either changes in a way the other can't
/// parse: an older brigade would otherwise misreport such a run.
pub const RUN_RECORD_VERSION: u32 = 2;

/// A run as run.json keeps it. It's brigade's own: what a run prints is a
/// `views::RunView`, which leaves out the routes' env and args.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunRecord {
    pub version: u32,
    #[serde(with = "text")]
    pub id: RunId,
    /// Every route the run may take, in order: the agent's routes, then its
    /// fallback's. Each look for a slot starts from the first again, so a
    /// route the run passed over is taken later if it frees up first.
    pub routes: Vec<StoredRoute>,
    /// The index in `routes` of the route the run took last, or of the first
    /// before it has taken one.
    pub current: usize,
    /// The model the call chose over the first route's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_model: Option<String>,
    /// The effort the call asked for, which carries over to a route that takes it.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "text")]
    pub asked_effort: Option<Effort>,
    #[serde(with = "text")]
    pub access: Access,
    pub cwd: PathBuf,
    /// The directory the run was asked to start in, before brigade made it a
    /// worktree. A run started inside a worktree brigade made has that
    /// worktree's first run's. None when no record of the worktree's says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_in: Option<PathBuf>,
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
    #[serde(with = "text")]
    pub agent: AgentName,
    #[serde(with = "text")]
    pub account: AccountName,
    /// How many runs the account serves at once; no cap when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    #[serde(with = "crate::stored::harness")]
    pub harness: Harness,
    /// With its variables expanded when the run started.
    pub model: String,
    /// The roster's effort for the route; None leaves it to the harness.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "text")]
    pub effort: Option<Effort>,
    /// The efforts the route takes: its model's in its harness.
    #[serde(with = "text")]
    pub efforts: Vec<Effort>,
    /// As the roster writes them; the worker expands their variables.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

impl StoredRoute {
    pub(crate) fn supports(&self, effort: Effort) -> bool {
        self.efforts.contains(&effort)
    }

    /// The effort a run asking for `asked` gets on this route: that one if
    /// the route takes it, otherwise the route's own.
    pub(crate) fn effort_for(&self, asked: Option<Effort>) -> Option<Effort> {
        asked.filter(|effort| self.supports(*effort)).or(self.effort)
    }

    /// The model this route's account keeps the limits and usage of a run on
    /// `model` by: the id without any effort suffix.
    pub(crate) fn limit_model<'a>(&self, model: &'a str) -> &'a str {
        harness::model_id(&self.harness, model).model
    }
}

impl From<(&roster::Route, &roster::Account)> for StoredRoute {
    fn from((route, account): (&roster::Route, &roster::Account)) -> StoredRoute {
        StoredRoute {
            agent: route.agent.clone(),
            account: account.name.clone(),
            max_runs: account.max_runs,
            harness: route.harness.clone(),
            model: route.model.clone(),
            effort: route.effort,
            efforts: route.efforts.clone(),
            env: route.env.clone(),
            args: route.args.clone(),
        }
    }
}

/// A route the run didn't take, or left after hitting a limit there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LeftBehind {
    #[serde(with = "text")]
    pub agent: AgentName,
    #[serde(with = "text")]
    pub account: AccountName,
    #[serde(with = "crate::stored::harness")]
    pub harness: Harness,
    #[serde(flatten)]
    pub why: Why,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "why", rename_all = "snake_case")]
pub enum Why {
    /// A usage limit or used-up quota, with its `message` or `quota`.
    Limited {
        #[serde(flatten, with = "StoredCause")]
        cause: Cause,
    },
    /// The account was running as many runs as it takes.
    Full,
    /// The roster turned the agent off on the account after the run started,
    /// with `key` in `file`.
    TurnedOff {
        #[serde(rename = "key", with = "StoredSwitch")]
        by: roster::Switch,
        #[serde(rename = "file", with = "StoredOrigin")]
        origin: roster::Origin,
    },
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

    fn is_on(&self, agent: &AgentName, account: &AccountName) -> bool {
        self.agent == *agent && self.account == *account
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
    Probe {
        #[serde(with = "text")]
        run: RunId,
    },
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
    /// While the run waited, the roster turned off every route it could
    /// take, as each of `routes` says.
    TurnedOff { routes: Vec<TurnedOffRoute> },
}

/// A route of a run's agent the roster turned off, and what turned it off.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnedOffRoute {
    #[serde(with = "text")]
    pub agent: AgentName,
    #[serde(flatten, with = "StoredTurnOff")]
    pub by: roster::TurnOff,
}

/// What a run has to ask for to continue an earlier run's session as that run
/// left it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FollowUp<'a> {
    /// The route that has the session.
    pub agent: &'a AgentName,
    pub account: &'a AccountName,
    pub session: &'a str,
    pub cwd: &'a Path,
    /// The model and effort, where the run's weren't its route's own.
    pub model: Option<&'a str>,
    pub effort: Option<Effort>,
    pub access: Access,
}

impl RunRecord {
    /// How to continue the run's session, once it's done and if its harness
    /// reported one.
    pub fn follow_up<'a>(&'a self, state: &'a State) -> Option<FollowUp<'a>> {
        let State::Finished(Outcome::Done {
            session: Some(session), ..
        }) = state
        else {
            return None;
        };
        let route = self.route();
        Some(FollowUp {
            agent: &route.agent,
            account: &route.account,
            session,
            cwd: &self.cwd,
            model: Some(self.model()).filter(|model| *model != route.model),
            effort: self.effort().filter(|_| self.effort() != route.effort),
            access: self.access,
        })
    }

    /// The run's model on its route, expanded when the run started, with
    /// the route's env and args expanded now.
    pub(crate) fn resolve(&self, env: &Env) -> Result<Resolved, UnsetVar> {
        let route = self.route();
        NeededBy::route(&route.agent, &route.account).resolve(self.model().to_string(), &route.env, &route.args, env)
    }

    /// The worktree the run commits to or tidies when it ends: a write run's.
    /// A read-only run in a worktree, such as a review of a team member's
    /// work, leaves whatever is in it alone.
    pub(crate) fn owned_worktree(&self) -> Option<&Worktree> {
        self.worktree.as_ref().filter(|_| self.access == Access::Write)
    }

    /// The route the run is on.
    pub fn route(&self) -> &StoredRoute {
        self.route_at(self.current)
    }

    /// `routes[route]`, for a route the record names or one of its routes'
    /// positions.
    #[expect(
        clippy::indexing_slicing,
        reason = "`names_its_routes` checks a stored record's as it's read"
    )]
    pub fn route_at(&self, route: usize) -> &StoredRoute {
        &self.routes[route]
    }

    /// Whether every route the record points at is one it has.
    fn names_its_routes(&self) -> bool {
        let has = |route: usize| route < self.routes.len();
        has(self.current) && self.harness_session.as_ref().is_none_or(|session| has(session.route))
    }

    /// The model the run uses on its route.
    pub fn model(&self) -> &str {
        self.model_on(self.current)
    }

    /// The model the run uses on `routes[route]`. A model chosen on the call
    /// belongs to the first route's harness.
    pub(crate) fn model_on(&self, route: usize) -> &str {
        match (route, &self.asked_model) {
            (0, Some(model)) => model,
            _ => &self.route_at(route).model,
        }
    }

    /// The model `model_on(route)` names, which its account keeps the
    /// model's limits and usage by.
    pub(crate) fn model_meant_on(&self, route: usize) -> &str {
        self.route_at(route).limit_model(self.model_on(route))
    }

    /// How many of the run's routes, from the first, are its own agent's. The
    /// ones after them are its fallback's.
    pub(crate) fn own_routes(&self) -> usize {
        let agent = &self.route_at(0).agent;
        self.routes.iter().take_while(|route| route.agent == *agent).count()
    }

    /// None leaves the effort to the harness's own default.
    pub(crate) fn effort(&self) -> Option<Effort> {
        self.route().effort_for(self.asked_effort)
    }

    /// The effort the run runs at: the one brigade passes, or else the one
    /// its model id picks. None is the harness's own default.
    pub fn runs_at(&self) -> Option<Effort> {
        self.effort()
            .or(harness::model_id(&self.route().harness, self.model()).effort)
    }

    /// Notes a route the run left behind, unless it has already.
    fn leave(&mut self, left: LeftBehind) {
        let listed = |earlier: &LeftBehind| earlier.is_on(&left.agent, &left.account);
        if !self.fell_back_from.iter().any(listed) {
            self.fell_back_from.push(left);
        }
    }

    /// Moves the run to `routes[route]`, noting the routes it left behind on
    /// the way.
    pub(crate) fn switch(&mut self, route: usize, left: Vec<LeftBehind>) {
        for left in left {
            self.leave(left);
        }
        self.current = route;
    }

    /// Ends the run on `routes[route]`, noting the routes in `left` but that
    /// one, which it didn't leave behind.
    pub(crate) fn end_on(&mut self, route: usize, mut left: Vec<LeftBehind>) {
        let on = self.route_at(route);
        left.retain(|left| !left.is_on(&on.agent, &on.account));
        self.switch(route, left);
    }

    /// Adds a wait to the time the run has waited so far.
    pub(crate) fn add_wait(&mut self, waited: Waited) {
        let before = self.waited.as_ref().map_or(0, |w| w.secs);
        self.waited = Some(Waited {
            secs: before.saturating_add(waited.secs),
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
        #[serde(flatten, with = "stored_error")]
        error: RunError,
    },
    /// The harness's account ran out of usage, so retrying now would fail too.
    Limited(Limited),
    Cancelled {
        reason: CancelReason,
    },
}

/// Why a run failed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunError {
    /// What the harness said, or whatever a result.json with no cause says.
    Said(String),
    /// The state of an account the run could take can't be read.
    State(#[serde(with = "StoredUnreadable")] Unreadable),
    /// A `State` from a brigade that kept its advice for the command line in
    /// the sentence, `said`.
    AdvisedState {
        said: String,
        #[serde(with = "StoredUnreadable")]
        unreadable: Unreadable,
    },
    /// A state file or one of the run's own couldn't be locked or written.
    File {
        error: String,
    },
    /// One of the run's files couldn't be read.
    UnreadableFile(FileError),
    UnreadableTask {
        error: String,
    },
    UnsetVar(#[serde(with = "StoredUnsetVar")] UnsetVar),
    /// The harness takes the task as an argument, which would be `bytes`
    /// long, where the system takes fewer than `max`.
    TaskTooLong {
        program: String,
        bytes: usize,
        max: usize,
    },
    /// The files for the harness's output couldn't be created.
    Logs {
        error: String,
    },
    /// The run's directory was gone by the time the harness was to start.
    CwdGone {
        cwd: PathBuf,
    },
    NotOnPath {
        program: String,
    },
    CantStart {
        program: String,
        error: String,
    },
    /// The harness started, and then brigade couldn't tell whether it was
    /// still running.
    LostTrack {
        program: String,
        error: String,
    },
    /// Asked to continue one session, the harness started another.
    OtherSession {
        product: String,
        asked: String,
        started: String,
    },
    /// The harness ended without a result. `problem` is what its output
    /// lacked, and `stderr` the end of what it wrote there.
    NoResult {
        program: String,
        problem: String,
        ended: HarnessEnd,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        stderr: String,
    },
    /// The worker died before it recorded an outcome.
    WorkerDied {
        left_running: LeftRunning,
    },
    /// Whatever started the run stopped before the run got a worker.
    NeverStarted,
}

/// How a harness that brigade didn't stop ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessEnd {
    Code(i32),
    Signal(i32),
    /// Neither, as the system words it.
    Other(String),
}

/// What became of the processes a dead worker's harness had left running.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftRunning {
    /// brigade stopped this many.
    Stopped(usize),
    CantStop {
        error: String,
    },
}

impl From<ExitStatus> for HarnessEnd {
    fn from(status: ExitStatus) -> HarnessEnd {
        match (status.signal(), status.code()) {
            (Some(signal), _) => HarnessEnd::Signal(signal),
            (None, Some(code)) => HarnessEnd::Code(code),
            (None, None) => HarnessEnd::Other(status.to_string()),
        }
    }
}

/// To follow the harness's name: "exited with code 1", "was killed by SIGKILL".
impl fmt::Display for HarnessEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HarnessEnd::Code(code) => write!(f, "exited with code {code}"),
            HarnessEnd::Signal(signal) => write!(f, "was killed by {}", signal_name(*signal)),
            HarnessEnd::Other(status) => write!(f, "ended with {status}"),
        }
    }
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunError::Said(said) | RunError::AdvisedState { said, .. } => f.write_str(said),
            RunError::State(unreadable) => unreadable.fmt(f),
            RunError::File { error } => f.write_str(error),
            RunError::UnreadableFile(error) => error.fmt(f),
            RunError::UnreadableTask { error } => write!(f, "can't read the run's task: {error}"),
            RunError::UnsetVar(unset) => unset.fmt(f),
            RunError::TaskTooLong { program, bytes, max } => write!(
                f,
                "`{program}` takes the task as a command-line argument, and this one is {bytes} bytes, where the \
                 system takes fewer than {max}"
            ),
            RunError::Logs { error } => write!(f, "can't create the run's logs: {error}"),
            RunError::CwdGone { cwd } => write!(f, "can't run in {}: it no longer exists", cwd.display()),
            RunError::NotOnPath { program } => write!(f, "`{program}` isn't on PATH"),
            RunError::CantStart { program, error } => write!(f, "can't start `{program}`: {error}"),
            RunError::LostTrack { program, error } => write!(f, "lost track of `{program}`: {error}"),
            RunError::OtherSession {
                product,
                asked,
                started,
            } => write!(
                f,
                "{product} didn't continue session {asked}; it started session {started} instead, so the earlier \
                 conversation isn't in it"
            ),
            // A harness that ended well has nothing more to say about it.
            RunError::NoResult {
                problem,
                ended: HarnessEnd::Code(0),
                ..
            } => f.write_str(problem),
            RunError::NoResult {
                program,
                problem,
                ended,
                stderr,
            } => {
                write!(f, "`{program}` {ended}: {problem}")?;
                match stderr.as_str() {
                    "" => Ok(()),
                    stderr => write!(f, "\n{stderr}"),
                }
            }
            RunError::WorkerDied { left_running } => {
                f.write_str("brigade's worker process died before the run finished")?;
                match left_running {
                    LeftRunning::Stopped(0) => f.write_str("; nothing it had started was still running"),
                    LeftRunning::Stopped(1) => {
                        f.write_str("; brigade stopped the 1 process the harness had left running")
                    }
                    LeftRunning::Stopped(n) => {
                        write!(f, "; brigade stopped the {n} processes the harness had left running")
                    }
                    LeftRunning::CantStop { error } => {
                        write!(f, ", and brigade couldn't stop what the harness left running: {error}")
                    }
                }
            }
            RunError::NeverStarted => {
                f.write_str("brigade never started the run's worker: whatever started the run stopped first")
            }
        }
    }
}

impl From<ChangeError> for RunError {
    fn from(error: ChangeError) -> RunError {
        match error {
            ChangeError::Unreadable(unreadable) => RunError::State(unreadable),
            ChangeError::File(error) => RunError::File { error },
        }
    }
}

/// A run's error as result.json has it: `error` is the whole sentence, which
/// is all that a brigade from before `cause` reads, and `cause` what it says.
mod stored_error {
    use super::{RunError, StoredUnreadable, Unreadable};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct StoredError {
        error: String,
        /// The cause of a `State`, which brigades kept before any other.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unreadable: Option<UnreadableState>,
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "known")]
        cause: Option<RunError>,
    }

    #[derive(Serialize, Deserialize)]
    struct UnreadableState(#[serde(with = "StoredUnreadable")] Unreadable);

    /// The cause, unless a later brigade kept one this one doesn't know.
    fn known<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<RunError>, D::Error> {
        let cause = serde_json::Value::deserialize(deserializer)?;
        Ok(serde_json::from_value(cause).ok())
    }

    pub(super) fn serialize<S: Serializer>(error: &RunError, serializer: S) -> Result<S::Ok, S::Error> {
        let (unreadable, cause) = match error {
            RunError::Said(_) => (None, None),
            RunError::State(unreadable) | RunError::AdvisedState { unreadable, .. } => {
                (Some(UnreadableState(unreadable.clone())), None)
            }
            RunError::File { .. }
            | RunError::UnreadableFile(_)
            | RunError::UnreadableTask { .. }
            | RunError::UnsetVar(_)
            | RunError::TaskTooLong { .. }
            | RunError::Logs { .. }
            | RunError::CwdGone { .. }
            | RunError::NotOnPath { .. }
            | RunError::CantStart { .. }
            | RunError::LostTrack { .. }
            | RunError::OtherSession { .. }
            | RunError::NoResult { .. }
            | RunError::WorkerDied { .. }
            | RunError::NeverStarted => (None, Some(error.clone())),
        };
        StoredError {
            error: error.to_string(),
            unreadable,
            cause,
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<RunError, D::Error> {
        let StoredError {
            error: said,
            unreadable,
            cause,
        } = StoredError::deserialize(deserializer)?;
        Ok(match (cause, unreadable) {
            (Some(cause), _) => cause,
            (None, Some(UnreadableState(unreadable))) if said == unreadable.to_string() => RunError::State(unreadable),
            (None, Some(UnreadableState(unreadable))) => RunError::AdvisedState { said, unreadable },
            (None, None) => RunError::Said(said),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Unreadable")]
struct StoredUnreadable {
    #[serde(with = "text")]
    account: AccountName,
    file: PathBuf,
    error: String,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "UnsetVar")]
struct StoredUnsetVar {
    name: String,
    #[serde(with = "StoredNeededBy")]
    needed_by: NeededBy,
    #[serde(with = "StoredVarGap")]
    gap: VarGap,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "NeededBy", rename_all = "snake_case")]
enum StoredNeededBy {
    Route {
        #[serde(with = "text")]
        agent: AgentName,
        #[serde(with = "text")]
        account: AccountName,
    },
    Account(#[serde(with = "text")] AccountName),
    Harness(String),
    ModelsUrl(#[serde(with = "text")] AccountName),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "VarGap", rename_all = "snake_case")]
enum StoredVarGap {
    Unset,
    Blank,
}

/// How a run that a usage limit ended is told about it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limited {
    /// False when brigade knew the account was limited and didn't start
    /// the harness at all.
    pub ran: bool,
    /// What the harness said, as `error`, or the used-up quota that held the
    /// run, as `quota`.
    #[serde(flatten, with = "cause_as_error")]
    pub cause: Cause,
    /// The model the limit is on, when it isn't on the whole account.
    #[serde(rename = "model", default, skip_serializing_if = "Scope::is_account", with = "scope")]
    pub scope: Scope,
    /// One of `until`, `retry_at` and `probe`.
    #[serde(flatten, with = "StoredLifts")]
    pub lifts: Lifts,
}

impl Limited {
    /// The outcome of a run `limit` ended.
    pub fn new(ran: bool, limit: LimitInEffect) -> Limited {
        Limited {
            ran,
            cause: limit.cause,
            scope: limit.scope,
            lifts: limit.lifts,
        }
    }
}

/// A limited run's cause as its outcome has it: the harness's words go under
/// `error`, where a failed run has its error.
mod cause_as_error {
    use crate::stored::limit::StoredUsedUp;
    use brigade_domain::limits::{Cause, UsedUp};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Written {
        Error(String),
        Quota(#[serde(with = "StoredUsedUp")] UsedUp),
    }

    pub(super) fn serialize<S: Serializer>(cause: &Cause, serializer: S) -> Result<S::Ok, S::Error> {
        let written = match cause.clone() {
            Cause::Message(message) => Written::Error(message),
            Cause::Quota(quota) => Written::Quota(quota),
        };
        written.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Cause, D::Error> {
        Ok(match Written::deserialize(deserializer)? {
            Written::Error(message) => Cause::Message(message),
            Written::Quota(quota) => Cause::Quota(quota),
        })
    }
}

impl Outcome {
    pub fn status(&self) -> RunStatus {
        match self {
            Outcome::Done { .. } => RunStatus::Done,
            Outcome::Failed { .. } => RunStatus::Failed,
            Outcome::Limited(_) => RunStatus::Limited,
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
    /// The worker process is gone and never wrote an outcome, or the run never
    /// got one.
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

pub struct RunDir {
    path: PathBuf,
    /// The settings it was opened with, for the state dir its events go to
    /// and the clock its lease is read by.
    settings: Settings,
}

/// What `RunDir::cancel` came to.
#[derive(Debug, PartialEq)]
pub enum CancelOutcome {
    /// The run stopped; usually cancelled, though it may have finished first.
    Stopped(Outcome),
    /// It had ended before the cancel, as it says.
    AlreadyFinished(Outcome),
    /// Its worker is alive but hasn't stopped within the grace period, as
    /// when it's still tidying a large worktree. It stops on its own.
    StillStopping,
}

/// Why a run couldn't be cancelled. Each holds what went wrong, as the system
/// said it.
#[derive(Debug, PartialEq)]
pub enum CancelError {
    /// The request its worker looks for couldn't be written.
    Request(String),
    /// Its worker is gone, and the run couldn't be reaped.
    Reap(String),
}

/// What `RunDir::keep_alive` couldn't do for a run.
#[derive(Debug)]
pub enum KeepError {
    /// Its lease wasn't renewed. The next renewal is due long before it lapses.
    Lease(String),
    /// Its worker is gone, and the run couldn't be reaped.
    Reap(String),
    /// It ended, and the event log may not say so yet.
    Log(LogError),
}

/// What went wrong on the way to something that was done all the same, or that
/// failed for another reason.
#[derive(Debug)]
pub enum Warning {
    /// Pruning couldn't log the ends of runs whose workers hadn't.
    RunsUnlogged(LogError),
    EventsUnpruned(LogError),
    /// The run ended, and the event log may not say so.
    OutcomeUnlogged(LogError),
    /// What became of the run's worktree couldn't be written down.
    WorktreeUnrecorded(String),
    /// What became of the run's worktree is written down and can't be read.
    WorktreeUnknown(FileError),
    /// Some of what a dead worker's harness started may still be running.
    TreeUnknown(FileError),
    /// The run was asked to stop, and why can't be read.
    CancelReasonUnknown(FileError),
    /// An earlier attempt's `stream` is lost to the next one's.
    AttemptUnkept {
        stream: &'static str,
        error: io::Error,
    },
    /// The worker of a run that didn't start may still be running.
    WorkerLeft(io::Error),
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Warning::RunsUnlogged(error) => write!(f, "couldn't log the runs that finished: {error}"),
            Warning::EventsUnpruned(error) => write!(f, "couldn't prune the event log: {error}"),
            Warning::OutcomeUnlogged(error) => write!(f, "couldn't log the run's outcome as an event: {error}"),
            Warning::WorktreeUnrecorded(error) => {
                write!(f, "couldn't record what became of the run's worktree: {error}")
            }
            Warning::WorktreeUnknown(error) => write!(f, "can't tell what became of the run's worktree: {error}"),
            Warning::TreeUnknown(error) => write!(f, "can't tell all the harness had started: {error}"),
            Warning::CancelReasonUnknown(error) => write!(f, "can't tell why the run was cancelled: {error}"),
            Warning::AttemptUnkept { stream, error } => {
                write!(f, "couldn't keep an earlier attempt's {stream}: {error}")
            }
            Warning::WorkerLeft(error) => write!(f, "couldn't stop the worker: {error}"),
        }
    }
}

/// What something came to, and what went wrong on the way, for whoever called
/// it to say.
#[derive(Debug)]
#[must_use = "its warnings are the caller's to say"]
pub struct Warned<T> {
    pub value: T,
    pub warnings: Vec<Warning>,
}

impl<T> Warned<T> {
    /// What `work` comes to, with the warnings it adds.
    fn gather(work: impl FnOnce(&mut Vec<Warning>) -> T) -> Warned<T> {
        let mut warnings = Vec::new();
        let value = work(&mut warnings);
        Warned { value, warnings }
    }
}

/// Why one of a run's files that is there can't be read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileError {
    pub path: PathBuf,
    pub error: String,
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "can't read {}: {}", self.path.display(), self.error)
    }
}

/// What the JSON file at `path` holds; None only when there's no such file.
fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, FileError> {
    let unreadable = |error: String| FileError {
        path: path.to_path_buf(),
        error,
    };
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| unreadable(e.to_string())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(unreadable(e.to_string())),
    }
}

/// Where one harness attempt writes.
pub(crate) struct HarnessLogs {
    pub(crate) stdout: PathBuf,
    pub(crate) stderr: PathBuf,
}

impl RunDir {
    fn at(settings: &Settings, path: PathBuf) -> RunDir {
        RunDir {
            path,
            settings: settings.clone(),
        }
    }

    /// Claims a fresh run id for `agent` and creates its directory.
    /// Run dirs hold the task and the harness's whole transcript, so only the
    /// user can read them.
    pub(crate) fn allocate(settings: &Settings, agent: &AgentName) -> Result<(RunId, RunDir), String> {
        let runs = settings.runs_dir();
        fs::create_dir_all(&runs).map_err(|e| format!("can't create {}: {e}", runs.display()))?;
        #[expect(
            clippy::let_underscore_must_use,
            reason = "each run's own directory is made private too"
        )]
        let _ = fs::set_permissions(&runs, fs::Permissions::from_mode(0o700));
        loop {
            let id = RunId::new(agent, short_token());
            let path = runs.join(id.as_str());
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok((id, RunDir::at(settings, path))),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("can't create {}: {e}", path.display())),
            }
        }
    }

    pub fn open(settings: &Settings, id: &RunId) -> Result<(RunRecord, RunDir), OpenError> {
        let dir = RunDir::at(settings, settings.runs_dir().join(id.as_str()));
        let record = dir.record()?;
        Ok((record, dir))
    }

    /// The run as it stands, which names the fallback's route once it has switched.
    pub(crate) fn record(&self) -> Result<RunRecord, OpenError> {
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
            Some(RUN_RECORD_VERSION) => serde_json::from_str::<RunRecord>(&text)
                .map_err(|e| unreadable(&e))
                .and_then(|record| match record.names_its_routes() {
                    true => Ok(record),
                    false => Err(unreadable(&"it names a route it doesn't have")),
                }),
            _ => Err(OpenError::OtherVersion { run: run() }),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// How long ago the run's directory was made or last had a file added.
    fn age(&self) -> Duration {
        modified(&self.path).map_or(Duration::ZERO, |made| {
            Duration::from_secs(self.settings.now().saturating_sub(made))
        })
    }

    /// Drops a run that never started. Why it didn't is the error to report,
    /// so a directory that can't be removed is left for a prune.
    fn discard(self) {
        self.delete();
    }

    /// Deletes the run, and says whether it could. Its record goes first:
    /// with that and no outcome, what a kill left would read as a lost run.
    fn delete(&self) -> bool {
        match fs::remove_file(self.file("run.json")) {
            Err(error) if error.kind() != ErrorKind::NotFound => false,
            Ok(()) | Err(_) => fs::remove_dir_all(&self.path).is_ok(),
        }
    }

    /// What became of the run's worktree, once it ended, if it owned one.
    pub(crate) fn worktree_report(&self) -> Result<Option<WorktreeReport>, FileError> {
        read(&self.file("worktree.json"))
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    /// A new run waits until its worker takes a slot on the account, so it
    /// isn't counted against the account's runs before then.
    pub(crate) fn write_request(&self, record: &RunRecord, task: &str) -> Result<(), String> {
        self.renew_lease()?;
        write_atomic(&self.file("waiting"), b"")?;
        write_atomic(&self.file("task.txt"), task.as_bytes())?;
        self.write_record(record)
    }

    /// Moves the run from waiting to running, with `record` naming the route
    /// it takes. The record is written first, so whoever counts an account's
    /// runs never sees the run running under its earlier route.
    pub(crate) fn take_slot(&self, record: &RunRecord) -> Result<(), String> {
        self.write_record(record)?;
        fs::remove_file(self.file("waiting")).map_err(|e| format!("can't take a slot: {e}"))
    }

    /// Gives up the run's slot to wait for one again. Until it takes a route
    /// or ends on one, run.json has it leaving the one it's on, as `left`
    /// says.
    pub(crate) fn give_up_slot(&self, record: &RunRecord, left: LeftBehind) -> Result<(), String> {
        let mut leaving = record.clone();
        leaving.leave(left);
        self.write_record(&leaving)?;
        write_atomic(&self.file("waiting"), b"")
    }

    fn is_waiting(&self) -> bool {
        self.file("waiting").exists()
    }

    pub(crate) fn write_record(&self, record: &RunRecord) -> Result<(), String> {
        write_atomic(&self.file("run.json"), json::pretty(record).as_bytes())
    }

    pub(crate) fn task(&self) -> Result<String, RunError> {
        fs::read_to_string(self.file("task.txt")).map_err(|e| RunError::UnreadableTask { error: e.to_string() })
    }

    /// The current attempt's logs.
    fn harness_logs(&self) -> HarnessLogs {
        HarnessLogs {
            stdout: self.file("stdout.log"),
            stderr: self.file("stderr.log"),
        }
    }

    /// Logs for a new attempt. A run that moved to another route keeps each
    /// earlier attempt's logs, numbered.
    pub(crate) fn fresh_harness_logs(&self) -> Warned<HarnessLogs> {
        let logs = self.harness_logs();
        let mut warnings = Vec::new();
        if logs.stdout.exists() {
            let mut attempt = 1_u32;
            while self.file(&format!("stdout.{attempt}.log")).exists() {
                attempt = attempt.saturating_add(1);
            }
            for (log, stream) in [(&logs.stdout, "stdout"), (&logs.stderr, "stderr")] {
                if let Err(error) = fs::rename(log, self.file(&format!("{stream}.{attempt}.log"))) {
                    warnings.push(Warning::AttemptUnkept { stream, error });
                }
            }
        }
        Warned { value: logs, warnings }
    }

    /// The harness process the worker started, whose group a reaper stops.
    pub(crate) fn save_harness(&self, pid: u32) -> Result<(), String> {
        write_atomic(&self.file("harness.pid"), pid.to_string().as_bytes())
    }

    /// When the worker last started a harness, if it's known.
    fn began(&self) -> Option<u64> {
        modified(&self.file("harness.pid"))
    }

    /// The harness's process tree, for a reaper to stop if the worker dies.
    pub(crate) fn save_tree(&self, saved: &[(i32, String)]) -> Result<(), String> {
        write_atomic(&self.file("tree.json"), json::compact(saved).as_bytes())
    }

    pub(crate) fn write_pid(&self, pid: u32) -> Result<(), String> {
        write_atomic(&self.file("pid"), pid.to_string().as_bytes())
    }

    fn pid(&self, name: &str) -> Result<Option<i32>, FileError> {
        read(&self.file(name))
    }

    /// Records the run's outcome, and then logs it as an event.
    pub(crate) fn write_outcome(&self, outcome: &Outcome) -> Warned<Result<(), String>> {
        Warned::gather(|warnings| {
            write_atomic(&self.file("result.json"), json::pretty(outcome).as_bytes())?;
            warnings.extend(self.log_outcome(outcome).err().map(Warning::OutcomeUnlogged));
            Ok(())
        })
    }

    /// Logs the run's `run_finished`, unless it's logged already. Whoever
    /// recorded the outcome may have been killed before it got to this, so
    /// anyone who finds the run finished may call it.
    fn log_outcome(&self, outcome: &Outcome) -> Result<(), LogError> {
        match self.record() {
            Ok(record) => events::runs_finished(&self.settings, vec![finished(&record, outcome)]),
            Err(_) => Ok(()),
        }
    }

    /// The run's outcome, once it has one. A run whose outcome is there but
    /// can't be read has ended, so it reads as failed, and the file stays as
    /// it is.
    pub(crate) fn outcome(&self) -> Option<Outcome> {
        read(&self.file("result.json")).unwrap_or_else(|error| {
            Some(Outcome::Failed {
                error: RunError::UnreadableFile(error),
            })
        })
    }

    /// Commits or tidies the run's worktree, if it owns one, and records what
    /// became of it.
    pub(crate) fn finish_worktree(&self, record: &RunRecord, finish: Finish) -> Warned<()> {
        Warned::gather(|warnings| {
            if let Some(worktree) = record.owned_worktree() {
                let report = json::pretty(&worktree::finish(worktree, finish, self.began()));
                let recorded = write_atomic(&self.file("worktree.json"), report.as_bytes());
                warnings.extend(recorded.err().map(Warning::WorktreeUnrecorded));
            }
        })
    }

    fn renew_lease(&self) -> Result<(), String> {
        write_atomic(&self.file("lease"), self.settings.now().to_string().as_bytes())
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
        let now = self.settings.now();
        if renewed > now {
            // Set back to now, so an abandoned run doesn't also live out the
            // clock's step.
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the lease is then judged as it stood, and set back on the next look"
            )]
            let _ = self.renew_lease();
        }
        Duration::from_secs(now.saturating_sub(renewed)) > lease
    }

    /// Asks the worker to stop the run, for `reason`.
    fn request_cancel(&self, reason: &CancelReason) -> Result<(), String> {
        write_atomic(&self.file("cancel"), json::compact(reason).as_bytes())
    }

    /// Why the run was asked to stop, if it was. The file is only there once
    /// someone asked, so one that can't be read still stops the run.
    pub(crate) fn cancel_reason(&self) -> Warned<Option<CancelReason>> {
        Warned::gather(|warnings| {
            read(&self.file("cancel")).unwrap_or_else(|error| {
                warnings.push(Warning::CancelReasonUnknown(error));
                Some(CancelReason::User)
            })
        })
    }

    pub fn state(&self) -> State {
        if let Some(outcome) = self.outcome() {
            return State::Finished(outcome);
        }
        // With neither a lock nor a pid, the starter hasn't got that far yet.
        match self.worker_lives().unwrap_or_else(|| !self.never_got_a_worker()) {
            false => match self.outcome() {
                Some(outcome) => State::Finished(outcome),
                None => State::Lost,
            },
            true if self.is_waiting() => State::Waiting,
            true => State::Running,
        }
    }

    /// Whether the run's worker is there, or None when it never got one. Its
    /// lock tells: a pid may by now be another process's, as after a reboot,
    /// and isn't recorded when the starter is killed as it starts the worker.
    fn worker_lives(&self) -> Option<bool> {
        // A run an earlier brigade started has only its worker's pid. One
        // that can't be read doesn't show the worker is gone, and a live
        // worker's run must not be reaped.
        is_held(&self.file("worker.lock")).or_else(|| self.pid("pid").map_or(Some(true), |pid| pid.map(is_alive)))
    }

    /// Takes the lock its worker holds as long as it lives.
    fn hold_worker_lock(&self) -> Result<FileLock, String> {
        lock(&self.file("worker.lock"))
    }

    /// Whether a run with no worker won't get one: its start window has passed,
    /// or it ended and was deleted while someone waited on it.
    fn never_got_a_worker(&self) -> bool {
        matches!(fs::exists(&self.path), Ok(false))
            || self.record().is_ok_and(|record| {
                Duration::from_secs(self.settings.now().saturating_sub(record.started_at)) > START_WINDOW
            })
    }

    /// Does what whoever holds a run in `state` owes it each time they look:
    /// renews its lease while it's going, reaps it if its worker died, and logs
    /// how it ended if nobody has. Returns where that leaves it, and what
    /// couldn't be done. Reaping can wait on another reaper or on git for
    /// longer than a lease lasts, so whoever holds other runs too does it apart
    /// from them.
    pub fn keep_alive(&self, state: State) -> Warned<(State, Option<KeepError>)> {
        Warned::gather(|warnings| match state {
            going @ (State::Running | State::Waiting) => (going, self.renew_lease().err().map(KeepError::Lease)),
            State::Lost => match self.reap_lost(warnings) {
                Ok(outcome) => (State::Finished(outcome), None),
                Err(error) => (State::Lost, Some(KeepError::Reap(error))),
            },
            State::Finished(outcome) => {
                let unlogged = self.log_outcome(&outcome).err().map(KeepError::Log);
                (State::Finished(outcome), unlogged)
            }
        })
    }

    /// Waits for the run to finish, keeping it alive meanwhile. Returns
    /// `Running` once `timeout` passes, or as soon as `interrupted` says so.
    pub fn wait(&self, timeout: Option<Duration>, interrupted: &dyn Fn() -> bool) -> Warned<State> {
        // A timeout too long to add is no timeout.
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        Warned::gather(|warnings| {
            loop {
                let kept = self.keep_alive(self.state());
                warnings.extend(kept.warnings);
                // The next poll renews a lease this one couldn't, long before it
                // lapses, and the next start reaps and logs what this one couldn't.
                let (state, _) = kept.value;
                let going = matches!(state, State::Running | State::Waiting);
                if !going || interrupted() || deadline.is_some_and(|d| Instant::now() >= d) {
                    return state;
                }
                std::thread::sleep(POLL);
            }
        })
    }

    /// Asks the worker to stop the run, and waits up to `grace` for it to say
    /// it has. A run whose worker is gone has its harness stopped here instead;
    /// one whose worker is alive is left to it.
    pub fn cancel(&self, reason: CancelReason, grace: Duration) -> Warned<Result<CancelOutcome, CancelError>> {
        Warned::gather(|warnings| {
            if let State::Finished(outcome) = self.state() {
                return Ok(CancelOutcome::AlreadyFinished(outcome));
            }
            self.request_cancel(&reason).map_err(CancelError::Request)?;
            let started = Instant::now();
            loop {
                match self.state() {
                    State::Finished(outcome) => return Ok(CancelOutcome::Stopped(outcome)),
                    State::Lost => {
                        let reaped = self.reap_lost(warnings);
                        return reaped.map(CancelOutcome::Stopped).map_err(CancelError::Reap);
                    }
                    State::Running | State::Waiting if started.elapsed() >= grace => {
                        return Ok(CancelOutcome::StillStopping);
                    }
                    State::Running | State::Waiting => std::thread::sleep(POLL),
                }
            }
        })
    }

    /// For a run whose worker died without recording an outcome: stops the
    /// processes the harness had started that are still running (an agent's
    /// commands run in sessions of their own, so they outlive the harness),
    /// tidies its worktree unless the worker had, and records the run as
    /// failed. Returns the run's outcome, which is the worker's if it wrote
    /// one after all.
    fn reap_lost(&self, warnings: &mut Vec<Warning>) -> Result<Outcome, String> {
        // Waiters, a cancel, an MCP server and every run's start may reap the
        // same run at once. One after the first would find the worktree gone,
        // record it as kept and overwrite the outcome. The lock is on the
        // directory itself, so stopping what the harness left never depends
        // on being able to write there.
        let _reaping = lock_dir(&self.path)?;
        // Another reaper got here first, and finished the worktree.
        if let Some(outcome) = self.outcome() {
            return Ok(outcome);
        }
        let stopped = self.stop_left(warnings);
        if let Ok(record) = self.record()
            && matches!(read::<WorktreeReport>(&self.file("worktree.json")), Ok(None))
        {
            warnings.extend(self.finish_worktree(&record, Finish::Tidy).warnings);
        }
        let outcome = Outcome::Failed {
            error: match stopped {
                _ if self.pid("pid") == Ok(None) => RunError::NeverStarted,
                Ok(stopped) => RunError::WorkerDied {
                    left_running: LeftRunning::Stopped(stopped),
                },
                Err(error) => RunError::WorkerDied {
                    left_running: LeftRunning::CantStop { error },
                },
            },
        };
        let written = self.write_outcome(&outcome);
        warnings.extend(written.warnings);
        written.value.map(|()| outcome)
    }

    /// Stops what the harness left running when the worker died, and returns
    /// how many processes that was.
    fn stop_left(&self, warnings: &mut Vec<Warning>) -> Result<usize, String> {
        // The worker saves the harness's pid before its tree, so with no pid
        // it never started the harness.
        let Some(harness) = self.pid("harness.pid").map_err(|e| e.to_string())? else {
            return Ok(0);
        };
        let saved: Option<Vec<(i32, String)>> = read(&self.file("tree.json")).unwrap_or_else(|error| {
            warnings.push(Warning::TreeUnknown(error));
            None
        });
        let recorded = fs::metadata(self.file("harness.pid")).and_then(|file| file.modified());
        Tree::kill_left(&saved.unwrap_or_default(), harness, recorded.ok())
    }
}

/// When the file or directory at `path` last changed, in epoch seconds.
fn modified(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

/// A run as `plan::plan` checked it, which is the only way to one from
/// outside the crate; `start` adds its id, its worktree and when it started.
#[derive(Debug)]
pub struct NewRun {
    pub(crate) agent: AgentName,
    /// Every route the run may take, in the order it tries them.
    pub(crate) routes: Vec<StoredRoute>,
    pub(crate) asked_model: Option<String>,
    pub(crate) asked_effort: Option<Effort>,
    pub(crate) access: Access,
    pub(crate) cwd: PathBuf,
    /// Make the run a worktree of its own, from the HEAD of `cwd`'s repo.
    pub(crate) worktree: bool,
    pub(crate) resume: Option<String>,
    pub(crate) wait: bool,
}

/// What a run's agent is asked to do: the caller's words, trimmed, and never
/// empty.
#[derive(Clone, Debug, PartialEq)]
pub struct Task(String);

impl Task {
    pub(crate) fn new(text: &str) -> Option<Task> {
        Some(text.trim())
            .filter(|task| !task.is_empty())
            .map(|task| Task(task.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a planned run didn't start. Each holds what went wrong, as the
/// system said it.
#[derive(Debug, PartialEq)]
pub enum StartError {
    /// Its directory or its request couldn't be written.
    RunDir(String),
    /// Its cwd stopped being somewhere to branch from after it was planned.
    CantBranch(CantBranch),
    /// git couldn't make its worktree, or read the one it was to continue in.
    Worktree(String),
    /// Its worker couldn't be started, or couldn't be recorded once it was.
    Worker(String),
}

/// Starts a run: prunes old runs, allocates its directory, makes its worktree
/// if it asked for one, writes the request and starts its worker. A run that
/// can't start leaves nothing behind: no directory, and no worktree of its own.
pub fn start(settings: &Settings, run: NewRun, task: &Task) -> Warned<Result<(RunRecord, RunDir), StartError>> {
    Warned::gather(|warnings| {
        let spawn = |record: &RunRecord, dir: &RunDir, held| spawn_worker(settings, record, dir, held);
        let (record, dir, mut worker) = start_with(settings, run, task, &spawn, warnings)?;
        // Reaped here so a worker that dies shows up as gone rather than as a zombie.
        std::thread::spawn(move || worker.wait());
        Ok((record, dir))
    })
}

/// `start`, with the worker `spawn` starts, which is left to the caller to reap.
fn start_with(
    settings: &Settings,
    run: NewRun,
    task: &Task,
    spawn: &dyn Fn(&RunRecord, &RunDir, FileLock) -> Result<Child, String>,
    warnings: &mut Vec<Warning>,
) -> Result<(RunRecord, RunDir, Child), StartError> {
    // Before the prune, which can delete the record that says.
    let started_in = started_in(settings, &run.cwd);
    warnings.extend(prune(settings, KEEP_RUNS, Some(&run.cwd)).warnings);
    let (id, dir) = RunDir::allocate(settings, &run.agent).map_err(StartError::RunDir)?;
    let made_worktree = run.worktree;
    let placed = if made_worktree {
        worktree::create(settings, &run.cwd, &id)
            .map(|(worktree, cwd)| (Some(worktree), cwd))
            .map_err(|error| match error {
                CreateError::CantBranch(cant) => StartError::CantBranch(cant),
                CreateError::Git(error) => StartError::Worktree(error),
            })
    } else {
        worktree::existing(settings, &run.cwd)
            .map(|worktree| (worktree, run.cwd))
            .map_err(StartError::Worktree)
    };
    let (worktree, cwd) = match placed {
        Ok(placed) => placed,
        Err(error) => {
            dir.discard();
            return Err(error);
        }
    };
    let record = RunRecord {
        version: RUN_RECORD_VERSION,
        id,
        routes: run.routes,
        current: 0,
        asked_model: run.asked_model,
        asked_effort: run.asked_effort,
        access: run.access,
        cwd,
        started_in,
        worktree,
        resume: run.resume,
        depth: settings.depth.saturating_add(1),
        started_at: settings.now(),
        fell_back_from: Vec::new(),
        waited: None,
        harness_session: None,
        wait: run.wait,
    };
    // Held before the request makes this a run, so no one finds it without a worker.
    let request = dir
        .hold_worker_lock()
        .and_then(|held| dir.write_request(&record, task.as_str()).map(|()| held))
        .map_err(StartError::RunDir);
    let started = request.and_then(|held| {
        let mut child = spawn(&record, &dir, held).map_err(StartError::Worker)?;
        match dir.write_pid(child.id()) {
            Ok(()) => Ok(child),
            Err(error) => {
                // A worker nobody can find would run unwatched until its lease lapses.
                if let Err(error) = child.kill().and_then(|()| child.wait()) {
                    warnings.push(Warning::WorkerLeft(error));
                }
                Err(StartError::Worker(error))
            }
        }
    });
    match started {
        Ok(child) => Ok((record, dir, child)),
        Err(error) => {
            if let Some(worktree) = record.worktree.as_ref().filter(|_| made_worktree) {
                worktree::remove_if_clean(worktree, &worktree.base);
            }
            dir.discard();
            Err(error)
        }
    }
}

/// The `started_in` of a run asked to start in `cwd`.
fn started_in(settings: &Settings, cwd: &Path) -> Option<PathBuf> {
    if !cwd.starts_with(settings.worktrees_dir()) {
        return Some(cwd.to_path_buf());
    }
    list(settings)
        .into_iter()
        .filter(|run| {
            run.record
                .worktree
                .as_ref()
                .is_some_and(|made| cwd.starts_with(&made.path))
        })
        .find_map(|run| run.record.started_in)
}

/// Starts the worker for a run in a session of its own, so it outlives the
/// shell call that started it. `held` is its lock, which it keeps as its stdin
/// for as long as it lives. `start_with` records its pid.
fn spawn_worker(settings: &Settings, record: &RunRecord, dir: &RunDir, held: FileLock) -> Result<Child, String> {
    let exe = std::env::current_exe().map_err(|e| format!("can't find the brigade binary: {e}"))?;
    let log = fs::File::create(dir.file("worker.log")).map_err(|e| format!("can't create the worker log: {e}"))?;
    let mut command = Command::new(exe);
    command
        .args(["__exec", record.id.as_str()])
        .envs(settings.own_zone())
        .stdin(held)
        .stdout(Stdio::null())
        .stderr(log);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn().map_err(|e| format!("can't start the worker: {e}"))
}

/// The event of a run that ended with `outcome`.
fn finished(record: &RunRecord, outcome: &Outcome) -> EventKind {
    EventKind::RunFinished {
        run: record.id.clone(),
        agent: record.route().agent.clone(),
        account: record.route().account.clone(),
        state: outcome.status(),
    }
}

/// How many runs are running on each account, each on its current route.
pub(crate) fn running(settings: &Settings) -> BTreeMap<AccountName, usize> {
    let mut running: BTreeMap<AccountName, usize> = BTreeMap::new();
    for run in list(settings).iter().filter(|run| run.state == State::Running) {
        let on_account = running.entry(run.record.route().account.clone()).or_default();
        *on_account = on_account.saturating_add(1);
    }
    running
}

/// Whether the run `id` is running or waiting.
pub fn is_going(settings: &Settings, id: &RunId) -> bool {
    RunDir::open(settings, id).is_ok_and(|(_, dir)| matches!(dir.state(), State::Running | State::Waiting))
}

/// A run as `brigade runs` and the account checks see it.
pub(crate) struct Run {
    pub(crate) record: RunRecord,
    pub(crate) dir: RunDir,
    pub(crate) state: State,
}

/// The runs in `status`, or every run when none is asked for, oldest first.
pub(crate) fn list_in(settings: &Settings, status: Option<RunStatus>) -> Vec<Run> {
    let mut runs = list(settings);
    runs.retain(|run| status.is_none_or(|status| run.state.status() == status));
    runs
}

/// Every run brigade can read, oldest first.
pub(crate) fn list(settings: &Settings) -> Vec<Run> {
    let mut runs: Vec<Run> = dirs(settings)
        .into_iter()
        .filter_map(|dir| {
            // A run that takes a slot writes its record first, so a record read
            // after the state names the route a running run is on.
            let state = dir.state();
            let record = dir.record().ok()?;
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
/// a run about to start, is inside it. Events are pruned once a finished run
/// would be, whatever `keep` says.
pub fn prune(settings: &Settings, keep: Duration, starting_in: Option<&Path>) -> Warned<usize> {
    Warned::gather(|warnings| {
        let pruned = prune_runs(settings, keep, starting_in, warnings);
        let events = events::prune(settings, KEEP_RUNS);
        warnings.extend(events.err().map(Warning::EventsUnpruned));
        pruned
    })
}

fn prune_runs(settings: &Settings, keep: Duration, starting_in: Option<&Path>, warnings: &mut Vec<Warning>) -> usize {
    // A run whose worker and waiter both died has nobody left to stop what it
    // started, so its first chance is here.
    for run in list(settings).iter().filter(|run| matches!(run.state, State::Lost)) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the run stays lost, and the next start tries again"
        )]
        let _ = run.dir.reap_lost(warnings);
    }
    let cutoff = settings.now().saturating_sub(keep.as_secs());
    let (old, kept): (Vec<Run>, Vec<Run>) = list(settings)
        .into_iter()
        .partition(|run| matches!(run.state, State::Finished(_)) && run.record.started_at <= cutoff);
    // The same goes for a run whose worker recorded its outcome and died
    // before logging it.
    let ended = kept.iter().filter_map(|run| match &run.state {
        State::Finished(outcome) => Some(finished(&run.record, outcome)),
        State::Waiting | State::Running | State::Lost => None,
    });
    if let Err(error) = events::runs_finished(settings, ended.collect()) {
        warnings.push(Warning::RunsUnlogged(error));
    }
    let in_use: Vec<&Path> = kept
        .iter()
        .filter_map(|run| run.record.worktree.as_ref())
        .map(|worktree| worktree.path.as_path())
        .collect();
    let unused =
        |worktree: &Path| !in_use.contains(&worktree) && starting_in.is_none_or(|cwd| !cwd.starts_with(worktree));
    let pruned = old
        .into_iter()
        .filter(|run| {
            if let Some(worktree) = run.record.owned_worktree().filter(|w| unused(&w.path)) {
                worktree::tidy_abandoned(worktree);
            }
            run.dir.delete()
        })
        .count();
    // brigade can't wait on, cancel or count a run another version wrote. A
    // directory with no record yet is a run being started, which can take as
    // long as checking out its worktree, so it stays as long as a finished
    // run would, whatever `keep` says.
    let unreadable = dirs(settings)
        .into_iter()
        .filter(|dir| match dir.record() {
            Err(OpenError::OtherVersion { .. } | OpenError::Unreadable { .. }) => true,
            Err(OpenError::NoSuchRun { .. }) => dir.age() > KEEP_RUNS,
            Ok(_) => false,
        })
        .filter(|dir| dir.worker_lives() != Some(true))
        .filter(|dir| {
            let run = dir.path.file_name().and_then(|name| RunId::parse(name.to_str()?).ok());
            if let (Err(OpenError::NoSuchRun { .. }), Some(run)) = (dir.record(), run) {
                worktree::tidy_unrecorded(settings, &run, unused);
            }
            dir.delete()
        })
        .count();
    pruned.saturating_add(unreadable)
}

fn short_token() -> u32 {
    #[expect(clippy::disallowed_methods, reason = "it only has to differ from the last run's")]
    let now = SystemTime::now();
    let nanos = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    nanos ^ std::process::id().rotate_left(13)
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "a test writes its fixtures straight to its own directory"
)]
mod tests {
    use super::*;
    use crate::fixtures::{git, named, neon, record, settings, waiting_run, waiting_run_on};
    use crate::process::pid;
    use crate::stored_fixtures;
    use brigade_domain::limits::{UsedUp, Window};
    use brigade_domain::names::NAME_RULE;
    use serde_json::json;

    #[test]
    fn a_run_whose_worker_cant_start_leaves_no_run_and_no_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("file.txt"), "v1\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "start"]);
        let run = NewRun {
            agent: named("neon"),
            routes: vec![neon()],
            asked_model: None,
            asked_effort: None,
            access: Access::Write,
            cwd: repo.canonicalize().unwrap(),
            worktree: true,
            resume: None,
            wait: false,
        };
        let cant_fork =
            |_: &RunRecord, _: &RunDir, _: FileLock| Err("can't start the worker: out of processes".to_string());

        let started = start_with(&settings, run, &Task::new("go").unwrap(), &cant_fork, &mut Vec::new());
        assert_eq!(
            started.err(),
            Some(StartError::Worker("can't start the worker: out of processes".into()))
        );
        assert_eq!(
            fs::read_dir(settings.runs_dir()).unwrap().count(),
            0,
            "no run left waiting"
        );
        assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1, "no worktree");
        assert_eq!(git(&repo, &["branch", "--list", "brigade/*"]), "", "no branch");
    }

    #[test]
    fn a_worker_start_cant_record_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let run = NewRun {
            agent: named("neon"),
            routes: vec![neon()],
            asked_model: None,
            asked_effort: None,
            access: Access::ReadOnly,
            cwd: dir.path().to_path_buf(),
            worktree: false,
            resume: None,
            wait: false,
        };
        let worker = std::cell::Cell::new(0);
        let unrecorded = |_: &RunRecord, dir: &RunDir, _: FileLock| {
            let child = Command::new("sleep").arg("30").spawn().map_err(|e| e.to_string())?;
            worker.set(pid(child.id()));
            // Its pid can't be written now.
            fs::remove_dir_all(dir.path()).unwrap();
            Ok(child)
        };

        let started = start_with(&settings, run, &Task::new("go").unwrap(), &unrecorded, &mut Vec::new());
        assert!(started.is_err());
        assert!(
            !is_alive(worker.get()),
            "a worker nobody could find again runs on unwatched"
        );
    }

    #[test]
    fn a_run_whose_starter_died_before_it_got_a_worker_is_lost_and_cancel_reaps_it() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        clock.set(1_000);
        let (_, run) = waiting_run(&settings, &neon());
        fs::remove_file(run.file("pid")).unwrap();
        assert_eq!(
            run.state(),
            State::Waiting,
            "its starter may still be recording its worker"
        );

        clock.set(1_001 + START_WINDOW.as_secs());
        assert_eq!(run.state(), State::Lost);
        match run.cancel(CancelReason::User, Duration::from_millis(100)).value {
            Ok(CancelOutcome::Stopped(Outcome::Failed {
                error: RunError::NeverStarted,
            })) => {}
            other => panic!("cancel should reap it: {other:?}"),
        }
    }

    /// A write run in a worktree at `path` that isn't there, whose worker is
    /// gone.
    fn worktree_run(settings: &Settings, path: &Path) -> (RunId, RunDir) {
        let (id, run) = RunDir::allocate(settings, &named("neon")).unwrap();
        let worktree = Worktree {
            path: path.to_path_buf(),
            branch: format!("brigade/{id}"),
            repo: path.to_path_buf(),
            base: "0".repeat(40),
            left_out_uncommitted: false,
            reused: false,
            off_branch: false,
            started_on: None,
            checkout: path.to_path_buf(),
            checkout_head: Some("0".repeat(40)),
            checkout_branch: Some("main".into()),
        };
        let record = RunRecord {
            access: Access::Write,
            worktree: Some(worktree),
            ..record(id.as_str(), vec![neon()])
        };
        run.write_request(&record, "go").unwrap();
        run.write_pid(dead_pid()).unwrap();
        (id, run)
    }

    #[test]
    fn a_second_reaper_leaves_what_the_first_one_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (_, run) = worktree_run(&settings, &dir.path().join("gone"));
        // The first reaper removed the worktree, and recorded that and the outcome.
        let removed = WorktreeReport {
            worktree: WorktreeState::Removed,
            agent_branch: None,
            checkout_changed: None,
        };
        write_atomic(&run.file("worktree.json"), &serde_json::to_vec(&removed).unwrap()).unwrap();
        let failed = Outcome::Failed {
            error: RunError::Said("brigade's worker process died before the run finished".into()),
        };
        run.write_outcome(&failed).value.unwrap();

        assert_eq!(run.reap_lost(&mut Vec::new()), Ok(failed));
        assert_eq!(run.worktree_report(), Ok(Some(removed)));
    }

    /// The pid of a process that has come and gone.
    fn dead_pid() -> u32 {
        let mut gone = Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        gone.id()
    }

    #[test]
    fn an_outcome_that_cant_be_read_is_reported_as_that_and_left_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (_, run) = waiting_run(&settings, &neon());
        run.write_pid(dead_pid()).unwrap();
        let half = r#"{"status": "done", "mess"#;
        fs::write(run.file("result.json"), half).unwrap();

        match run.wait(None, &|| false).value {
            State::Finished(Outcome::Failed {
                error: RunError::UnreadableFile(error),
            }) => assert_eq!(error.path, run.file("result.json")),
            other @ (State::Finished(_) | State::Waiting | State::Running | State::Lost) => {
                panic!("the run ended, and how can't be read: {other:?}")
            }
        }
        assert_eq!(prune(&settings, KEEP_RUNS, None).value, 0);
        assert_eq!(fs::read_to_string(run.file("result.json")).unwrap(), half);
    }

    #[test]
    fn reaping_a_run_keeps_what_its_worker_recorded_of_its_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (_, run) = worktree_run(&settings, &dir.path().join("gone"));
        // Its worker committed the work, and died before it recorded an outcome.
        let committed = WorktreeReport {
            worktree: WorktreeState::Committed {
                commit: "20ff84b".into(),
            },
            agent_branch: None,
            checkout_changed: None,
        };
        write_atomic(&run.file("worktree.json"), &serde_json::to_vec(&committed).unwrap()).unwrap();

        assert!(matches!(run.reap_lost(&mut Vec::new()), Ok(Outcome::Failed { .. })));
        assert_eq!(run.worktree_report(), Ok(Some(committed)));
    }

    #[test]
    fn a_cancel_whose_reason_cant_be_read_still_cancels() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (_, run) = waiting_run(&settings, &neon());
        assert_eq!(run.cancel_reason().value, None);
        fs::write(run.file("cancel"), "").unwrap();
        assert!(run.cancel_reason().value.is_some());
    }

    #[test]
    fn a_run_whose_workers_pid_cant_be_read_isnt_taken_for_lost() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        clock.set(1_000);
        let (_, run) = waiting_run(&settings, &neon());
        fs::write(run.file("pid"), "").unwrap();
        clock.set(1_001 + START_WINDOW.as_secs());
        assert_eq!(run.state(), State::Waiting);
    }

    #[test]
    fn a_reap_that_cant_read_the_harnesss_pid_says_it_may_still_be_running() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (_, run) = waiting_run(&settings, &neon());
        run.write_pid(dead_pid()).unwrap();
        fs::write(run.file("harness.pid"), "").unwrap();
        match run.reap_lost(&mut Vec::new()) {
            Ok(Outcome::Failed {
                error:
                    RunError::WorkerDied {
                        left_running: LeftRunning::CantStop { .. },
                    },
            }) => {}
            other => panic!("a lost run is recorded as failed: {other:?}"),
        }
    }

    #[test]
    fn a_running_run_is_listed_on_the_route_it_took_and_not_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let routes = [
            route("opus", "claude", &[], None),
            route("opus", "claude-work", &[], None),
        ];
        for _ in 0..200 {
            let (_, run) = waiting_run_on(&settings, routes.to_vec());
            let mut record = run.record().unwrap();
            record.switch(1, Vec::new());
            std::thread::scope(|scope| {
                scope.spawn(|| run.take_slot(&record).unwrap());
                loop {
                    let listed = list(&settings);
                    let [listed] = listed.as_slice() else {
                        panic!("one run: {}", listed.len());
                    };
                    if listed.state == State::Running {
                        assert_eq!(listed.record.route().account, named("claude-work"));
                        break;
                    }
                }
            });
            run.discard();
        }
    }

    #[test]
    fn cancel_doesnt_reap_a_worker_that_is_still_alive() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        // Its worker is alive but slow to stop, as when it's tidying a large
        // worktree.
        let (_, run) = waiting_run(&settings, &neon());
        run.take_slot(&run.record().unwrap()).unwrap();

        assert_eq!(
            run.cancel(CancelReason::User, Duration::from_millis(600)).value,
            Ok(CancelOutcome::StillStopping)
        );
        assert_eq!(run.outcome(), None, "the worker records the outcome itself");
        assert_eq!(
            run.cancel_reason().value,
            Some(CancelReason::User),
            "and has the request"
        );
    }

    /// `agent` on `account`, taking `efforts` and set to `effort`.
    fn route(agent: &str, account: &str, efforts: &[Effort], effort: Option<Effort>) -> StoredRoute {
        StoredRoute {
            agent: named(agent),
            account: named(account),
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
            cause: Cause::Message("out of usage".into()),
        };
        let mut run = record("opus-000001", routes.clone());
        run.switch(2, vec![left(0, limited()), left(1, Why::Full)]);
        run.switch(1, vec![left(2, limited()), left(0, limited())]);
        assert_eq!(run.route().account, named("agy"));
        let once_each = [left(0, limited()), left(1, Why::Full), left(2, limited())];
        assert_eq!(run.fell_back_from, once_each);
        run.switch(2, vec![left(1, limited()), left(0, limited())]);
        run.switch(1, vec![left(2, limited()), left(0, limited())]);
        assert_eq!(
            run.fell_back_from, once_each,
            "hitting a limit there again adds nothing"
        );
    }

    #[test]
    fn a_run_doesnt_leave_behind_the_route_it_ends_on() {
        let routes = vec![
            route("sol", "codex", &[], None),
            route("opus", "claude", &[], None),
            route("opus", "agy", &[], None),
        ];
        let left = |route: usize| {
            let cause = Cause::Message("out of usage".into());
            LeftBehind::new(&routes[route], Why::Limited { cause })
        };
        // It hit a limit on claude, and then found every route limited.
        let every_route = || vec![left(1), left(0), left(1), left(2)];
        let mut run = record("sol-000001", routes.clone());
        run.switch(1, vec![left(0)]);

        let mut stayed = run.clone();
        stayed.end_on(1, every_route());
        assert_eq!(stayed.route().account, named("claude"));
        assert_eq!(stayed.fell_back_from, [left(0), left(2)]);

        run.end_on(2, every_route());
        assert_eq!(run.route().account, named("agy"));
        assert_eq!(
            run.fell_back_from,
            [left(0), left(1)],
            "it did leave the one it last ran on"
        );
    }

    #[test]
    fn a_limited_outcome_says_one_of_until_retry_at_and_probe() {
        let limited = |scope: Scope, lifts: Lifts| {
            Outcome::Limited(Limited {
                ran: false,
                cause: Cause::Message("credits too low".into()),
                scope,
                lifts,
            })
        };
        let probe = RunId::parse("neon-000001").unwrap();
        let cases = [
            (
                limited(Scope::Account, Lifts::Until(9_000)),
                serde_json::json!({"status": "limited", "error": "credits too low", "ran": false, "until": 9_000}),
            ),
            (
                limited(Scope::Model("gemini-4-neon".into()), Lifts::RetryAt(2_800)),
                serde_json::json!({"status": "limited", "error": "credits too low", "ran": false,
                    "model": "gemini-4-neon", "retry_at": 2_800}),
            ),
            (
                limited(Scope::Account, Lifts::Probe(probe)),
                serde_json::json!({"status": "limited", "error": "credits too low", "ran": false,
                    "probe": "neon-000001"}),
            ),
        ];
        for (outcome, written) in cases {
            assert_eq!(serde_json::to_value(&outcome).unwrap(), written);
            assert_eq!(serde_json::from_value::<Outcome>(written).unwrap(), outcome);
        }
    }

    #[test]
    fn a_run_a_used_up_quota_held_names_the_quota_in_place_of_an_error() {
        let codex_five_hour = || {
            Cause::Quota(UsedUp {
                name: "codex".into(),
                window: Window::Minutes(300),
            })
        };
        let outcome = Outcome::Limited(Limited {
            ran: false,
            cause: codex_five_hour(),
            scope: Scope::Account,
            lifts: Lifts::Until(9_000),
        });
        let written = serde_json::json!({"status": "limited", "ran": false,
            "quota": {"name": "codex", "window": {"minutes": 300}}, "until": 9_000});
        assert_eq!(serde_json::to_value(&outcome).unwrap(), written);
        assert_eq!(serde_json::from_value::<Outcome>(written).unwrap(), outcome);

        // A route the run passed over for the same reason says it the same way.
        let why = Why::Limited {
            cause: codex_five_hour(),
        };
        let written = serde_json::json!({"why": "limited", "quota": {"name": "codex", "window": {"minutes": 300}}});
        assert_eq!(serde_json::to_value(&why).unwrap(), written);
        assert_eq!(serde_json::from_value::<Why>(written).unwrap(), why);
    }

    /// What result.json holds for a run that failed with `error`, once it's
    /// known to read back as the same.
    fn stored_failure(error: RunError) -> serde_json::Value {
        let outcome = Outcome::Failed { error };
        let written = json::value(&outcome);
        assert_eq!(serde_json::from_value::<Outcome>(written.clone()).unwrap(), outcome);
        written
    }

    #[test]
    fn a_failure_is_stored_with_its_sentence_for_a_brigade_that_reads_only_that() {
        assert_eq!(
            stored_failure(RunError::NotOnPath {
                program: "codex".into()
            }),
            serde_json::json!({
                "status": "failed",
                "error": "`codex` isn't on PATH",
                "cause": { "not_on_path": { "program": "codex" } },
            })
        );
        assert_eq!(
            stored_failure(RunError::Said("disk full".into())),
            serde_json::json!({ "status": "failed", "error": "disk full" }),
            "the harness's words are their own cause"
        );
        // Brigades from before `cause` know this one, and give its advice.
        assert_eq!(
            stored_failure(RunError::State(Unreadable {
                account: named("agy"),
                file: "/state/agy.json".into(),
                error: "expected value".into(),
            })),
            serde_json::json!({
                "status": "failed",
                "error": "can't read the agy account's state in /state/agy.json: expected value",
                "unreadable": { "account": "agy", "file": "/state/agy.json", "error": "expected value" },
            })
        );
    }

    #[test]
    fn a_failure_a_later_brigade_stored_still_reads() {
        let read = |cause: serde_json::Value| {
            let stored = serde_json::json!({
                "status": "failed", "error": "`codex` isn't on PATH", "cause": cause, "since": 1,
            });
            match serde_json::from_value(stored).unwrap() {
                Outcome::Failed { error } => error,
                other @ (Outcome::Done { .. } | Outcome::Limited(_) | Outcome::Cancelled { .. }) => panic!("{other:?}"),
            }
        };
        let said = RunError::Said("`codex` isn't on PATH".into());
        assert_eq!(
            read(serde_json::json!({ "not_on_path": { "program": "codex", "path": "/usr/bin" } })),
            RunError::NotOnPath {
                program: "codex".into()
            }
        );
        for unknown in [
            serde_json::json!({ "moved": { "to": "elsewhere" } }),
            serde_json::json!({ "not_on_path": { "binary": "codex" } }),
            serde_json::json!("asleep"),
        ] {
            assert_eq!(read(unknown), said);
        }
    }

    #[test]
    fn every_outcome_is_tagged_with_its_run_status() {
        let outcomes = [
            Outcome::Done {
                session: None,
                message: "done".into(),
            },
            Outcome::Failed {
                error: RunError::Said("no".into()),
            },
            Outcome::Limited(Limited {
                ran: true,
                cause: Cause::Message("credits too low".into()),
                scope: Scope::Account,
                lifts: Lifts::RetryAt(1_800),
            }),
            Outcome::Cancelled {
                reason: CancelReason::User,
            },
        ];
        for outcome in &outcomes {
            let written = serde_json::to_value(outcome).unwrap();
            assert_eq!(written["status"], outcome.status().as_str());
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
            Some(OpenError::OtherVersion { run: id.to_string() })
        );
        // Records from before the version field have none.
        record.as_object_mut().unwrap().remove("version");
        fs::write(run_dir.file("run.json"), record.to_string()).unwrap();
        assert_eq!(
            RunDir::open(&settings, &id).err(),
            Some(OpenError::OtherVersion { run: id.to_string() })
        );
        assert_eq!(
            RunDir::open(&settings, &RunId::parse("neon-000000").unwrap()).err(),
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
    fn a_run_is_kept_alive_until_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let lease = settings.lease;
        clock.set(1_000);
        let (_, run) = waiting_run(&settings, &neon());
        for look in 1..=3 {
            clock.set(1_000 + look * lease.as_secs());
            assert!(matches!(run.keep_alive(run.state()).value, (State::Waiting, None)));
        }
        clock.set(1_000 + 4 * lease.as_secs());
        assert!(!run.lease_lapsed(lease), "each look renewed it");

        run.write_pid(dead_pid()).unwrap();
        let (state, error) = run.keep_alive(run.state()).value;
        assert!(
            matches!(state, State::Finished(Outcome::Failed { .. })),
            "its worker is gone: {state:?}"
        );
        assert!(error.is_none(), "{error:?}");
    }

    #[test]
    fn whoever_holds_a_run_logs_the_end_its_worker_didnt_once() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (_, run) = waiting_run(&settings, &neon());
        // Its worker recorded this and was killed before it logged it.
        let done = Outcome::Done {
            session: None,
            message: "all done".into(),
        };
        write_atomic(&run.file("result.json"), json::pretty(&done).as_bytes()).unwrap();

        for _ in 0..2 {
            assert_eq!(run.wait(None, &|| false).value, State::Finished(done.clone()));
            let logged = events::after(&settings, 0, None, 10, None, settings.now()).unwrap();
            assert_eq!(logged.events.len(), 1, "{logged:?}");
        }
    }

    #[test]
    fn finished_runs_older_than_a_week_are_pruned_and_younger_ones_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let done = Outcome::Failed {
            error: RunError::Said("no".into()),
        };
        clock.set(1_000_000);
        let (_, old) = waiting_run(&settings, &neon());
        old.write_outcome(&done).value.unwrap();
        let (_, going) = waiting_run(&settings, &neon());
        clock.set(1_000_000 + 24 * 60 * 60);
        let (_, young) = waiting_run(&settings, &neon());
        young.write_outcome(&done).value.unwrap();

        clock.set(1_000_000 + KEEP_RUNS.as_secs());
        assert_eq!(prune(&settings, KEEP_RUNS, None).value, 1);
        assert!(!old.path().exists());
        assert!(young.path().exists());
        assert!(going.path().exists(), "a run still waiting is never pruned");
    }

    #[test]
    fn prune_drops_a_run_dir_left_without_a_record_once_a_finished_run_would_go() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let (_, starting) = RunDir::allocate(&settings, &named("neon")).unwrap();
        let made = fs::metadata(starting.path())
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        clock.set(made + KEEP_RUNS.as_secs());
        assert_eq!(prune(&settings, Duration::ZERO, None).value, 0, "runs --prune too");
        assert!(
            starting.path().exists(),
            "its starter may still be checking out a large worktree"
        );
        clock.set(made + KEEP_RUNS.as_secs() + 1);
        assert_eq!(prune(&settings, KEEP_RUNS, None).value, 1);
        assert!(!starting.path().exists(), "whoever started it is gone");
    }

    #[test]
    fn a_record_whose_run_id_is_damaged_says_so_without_where_ids_come_from() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (id, run_dir) = waiting_run(&settings, &neon());
        let file = run_dir.file("run.json");
        let mut record: serde_json::Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        record["id"] = "../neon".into();
        fs::write(&file, record.to_string()).unwrap();
        let refused = RunDir::open(&settings, &id).err();
        assert!(
            matches!(
                &refused,
                Some(OpenError::Unreadable { error, .. }) if error.starts_with(
                    "`../neon` isn't a run id: one is an agent's name, a hyphen and 6 hex digits at line "
                )
            ),
            "nobody typed this one: {refused:?}"
        );
    }

    /// What reading a run's record says once `field`, a JSON pointer, is
    /// `value` in it, or gone from it.
    fn read_with(field: &str, value: Option<serde_json::Value>) -> Result<RunRecord, String> {
        let mut run = record("neon-00000a", vec![neon()]);
        run.asked_effort = Some(Effort::High);
        run.waited = Some(Waited {
            secs: 5,
            on: WaitedOn::Probe {
                run: RunId::parse("neon-00000b").unwrap(),
            },
        });
        let mut kept = serde_json::to_value(&run).unwrap();
        let (holder, name) = field.rsplit_once('/').unwrap();
        match (kept.pointer_mut(holder).unwrap(), value) {
            (serde_json::Value::Object(holder), None) => drop(holder.remove(name)),
            (holder, Some(value)) => holder[name] = value,
            (holder, None) => panic!("{holder} isn't an object"),
        }
        serde_json::from_str(&kept.to_string()).map_err(|error| {
            let error = error.to_string();
            error.split(" at line ").next().unwrap().to_string()
        })
    }

    #[test]
    fn a_record_whose_agent_or_account_breaks_the_rule_for_names_is_refused() {
        for field in ["/routes/0/agent", "/routes/0/account"] {
            assert_eq!(
                read_with(field, Some(json!("Foo Bar"))).unwrap_err(),
                format!("`Foo Bar` isn't a name: one {NAME_RULE}"),
                "{field}"
            );
        }
    }

    #[test]
    fn a_records_value_brigade_doesnt_know_is_refused_with_the_ones_it_does() {
        let efforts = "expected one of `low`, `medium`, `high`, `xhigh`, `max`, `ultra`";
        for (field, value, refused) in [
            (
                "/id",
                json!(7),
                "invalid type: integer `7`, expected a string".to_string(),
            ),
            ("/id", json!(null), "invalid type: null, expected a string".into()),
            (
                "/asked_effort",
                json!("High"),
                format!("unknown variant `High`, {efforts}"),
            ),
            ("/asked_effort", json!(3), "expected value".into()),
            ("/routes/0/effort", json!(""), format!("unknown variant ``, {efforts}")),
            (
                "/routes/0/efforts",
                json!(["low", "most"]),
                format!("unknown variant `most`, {efforts}"),
            ),
            (
                "/routes/0/efforts",
                json!(null),
                "invalid type: null, expected a sequence".into(),
            ),
            (
                "/access",
                json!("read_only"),
                "unknown variant `read_only`, expected `read-only` or `write`".into(),
            ),
            ("/access", json!(null), "expected value".into()),
            (
                "/routes/0/harness",
                json!("nope"),
                "data did not match any variant of untagged enum Harness".into(),
            ),
            (
                "/routes/0/harness",
                json!({ "name": "h", "program": "h", "args": [], "output": { "format": "xml" } }),
                "data did not match any variant of untagged enum Harness".into(),
            ),
            (
                "/waited/run",
                json!("neon"),
                "`neon` isn't a run id: one is an agent's name, a hyphen and 6 hex digits".into(),
            ),
        ] {
            assert_eq!(read_with(field, Some(value)).err(), Some(refused), "{field}");
        }
        for field in [
            "/id",
            "/access",
            "/routes/0/harness",
            "/routes/0/efforts",
            "/waited/run",
        ] {
            let name = field.rsplit('/').next().unwrap();
            assert_eq!(read_with(field, None).err(), Some(format!("missing field `{name}`")));
        }
    }

    #[test]
    fn a_record_with_no_effort_reads_as_one_with_none() {
        for value in [None, Some(json!(null))] {
            assert_eq!(read_with("/asked_effort", value.clone()).unwrap().asked_effort, None);
            assert_eq!(read_with("/routes/0/effort", value).unwrap().routes[0].effort, None);
        }
    }

    #[test]
    fn a_record_that_names_a_route_it_doesnt_have_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (id, run_dir) = waiting_run(&settings, &neon());
        let mut record = run_dir.record().unwrap();
        record.current = 1;
        run_dir.write_record(&record).unwrap();
        assert!(matches!(
            RunDir::open(&settings, &id).err(),
            Some(OpenError::Unreadable { .. })
        ));
        assert!(list(&settings).is_empty());
    }

    #[test]
    fn prune_drops_an_unreadable_run_once_its_worker_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let other_version = |worker: u32| {
            let (_, run_dir) = waiting_run(&settings, &neon());
            fs::write(run_dir.file("run.json"), r#"{"id": "neon-1", "agent": {}}"#).unwrap();
            run_dir.write_pid(worker).unwrap();
            run_dir
        };
        let finished = other_version(dead_pid());
        let going = other_version(std::process::id());
        let (_, starting) = RunDir::allocate(&settings, &named("neon")).unwrap();

        assert_eq!(prune(&settings, KEEP_RUNS, None).value, 1);
        assert!(!finished.path().exists());
        assert!(going.path().exists(), "its worker is still running");
        assert!(starting.path().exists(), "a run being started has no record yet");
    }

    #[test]
    fn a_run_directory_that_cant_be_made_is_an_error_not_an_id_to_try_again() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        assert!(RunDir::allocate(&settings, &named(&"n".repeat(300))).is_err());
    }

    #[test]
    fn a_record_that_cant_be_read_is_unreadable_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (id, run_dir) = waiting_run(&settings, &neon());
        fs::remove_file(run_dir.file("run.json")).unwrap();
        fs::create_dir_all(run_dir.file("run.json")).unwrap();
        assert!(matches!(
            RunDir::open(&settings, &id).err(),
            Some(OpenError::Unreadable { .. })
        ));
    }

    #[test]
    fn a_runs_limits_are_kept_by_its_model_without_agys_effort_suffix() {
        let on_agy = |model: &str| StoredRoute {
            model: model.into(),
            ..neon()
        };
        let mut run = record(
            "neon-000001",
            vec![on_agy("gemini-4-neon-low"), on_agy("gemini-helium-high")],
        );
        assert_eq!(run.model_meant_on(0), "gemini-4-neon");
        run.asked_model = Some("claude-opus-5-5-high".into());
        assert_eq!(run.model_meant_on(0), "claude-opus-5-5");
        assert_eq!(
            run.model_meant_on(1),
            "gemini-helium",
            "the model asked for is the first route's"
        );
    }

    /// Two run directories to read a stored file in and write it back in.
    fn two_runs(settings: &Settings) -> [RunDir; 2] {
        ["neon", "neon"].map(|agent| RunDir::allocate(settings, &named(agent)).unwrap().1)
    }

    #[test]
    fn stored_run_records_are_kept_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        stored_fixtures::assert_kept("run", |kept| {
            let [read, written] = two_runs(&settings);
            fs::write(read.file("run.json"), kept).unwrap();
            written.write_record(&read.record().unwrap()).unwrap();
            fs::read(written.file("run.json")).unwrap()
        });
    }

    #[test]
    fn stored_outcomes_are_kept_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        stored_fixtures::assert_kept("result", |kept| {
            let [read, written] = two_runs(&settings);
            fs::write(read.file("result.json"), kept).unwrap();
            written.write_outcome(&read.outcome().unwrap()).value.unwrap();
            fs::read(written.file("result.json")).unwrap()
        });
    }
}
