//! What `--json` output and the MCP tools say about runs. These are the
//! contract with orchestrators, apart from run.json, so a route's env and args
//! (which may hold credentials) and the worker's bookkeeping stay out of them.

use crate::access::Access;
use crate::accounts::Limit;
use crate::effort::Effort;
use crate::run_id::RunId;
use crate::run_status::RunStatus;
use crate::runs::{CancelOutcome, LeftBehind, Outcome, Run, RunRecord, State, StoredRoute, Waited, Why};
use crate::worker::{Held, Hold, RouteLimit};
use crate::worktree::{CheckoutChange, WorktreeReport, WorktreeState};
use serde::Serialize;
use std::path::Path;

/// A run and where it stands: `run --json`, `wait --json` and the MCP `run`
/// and `wait` tools.
#[derive(Debug, Serialize)]
pub struct RunView<'a> {
    pub run: RunSummary<'a>,
    #[serde(flatten)]
    pub state: StateView<'a>,
    /// The run's directory, with the harness's logs.
    pub logs: &'a Path,
    /// What became of the run's worktree, once it ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<&'a WorktreeState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkout_changed: Option<&'a CheckoutChange>,
}

/// The run itself, on the route it took last.
#[derive(Debug, Serialize)]
pub struct RunSummary<'a> {
    pub id: &'a RunId,
    pub agent: &'a str,
    pub account: &'a str,
    pub harness: &'a str,
    pub model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    pub access: Access,
    pub cwd: &'a Path,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeSummary<'a>>,
    pub started_at: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fell_back_from: Vec<HopView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waited: Option<&'a Waited>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness_session: Option<SessionView<'a>>,
}

/// A session a harness started, and the route it's on, which may be one the
/// run has since left.
#[derive(Debug, Serialize)]
pub struct SessionView<'a> {
    pub id: &'a str,
    pub agent: &'a str,
    pub account: &'a str,
}

#[derive(Debug, Serialize)]
pub struct WorktreeSummary<'a> {
    pub path: &'a Path,
    pub branch: &'a str,
}

/// A route the run left behind, and why.
#[derive(Debug, Serialize)]
pub struct HopView<'a> {
    pub agent: &'a str,
    pub account: &'a str,
    pub harness: &'a str,
    #[serde(flatten)]
    pub why: &'a Why,
}

/// A finished run's outcome, as result.json has it, or the status of one that
/// hasn't finished.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum StateView<'a> {
    Finished(&'a Outcome),
    Unfinished {
        status: RunStatus,
        /// For a waiting run, the route it waits on and what holds it there.
        #[serde(skip_serializing_if = "Option::is_none")]
        waiting_for: Option<WaitingView<'a>>,
    },
}

/// The route a waiting run waits on, and why it can't take the run yet.
#[derive(Debug, Serialize)]
pub struct WaitingView<'a> {
    pub agent: &'a str,
    pub account: &'a str,
    pub model: &'a str,
    #[serde(flatten)]
    pub held: HeldView<'a>,
}

/// What keeps the route from taking the run, as `brigade agents` names a
/// route's state.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HeldView<'a> {
    Full { max_runs: u32 },
    Limited { limit: &'a Limit },
    Probing { limit: &'a Limit, probe: &'a RunId },
}

impl<'a> HeldView<'a> {
    fn new(held: &'a Held) -> HeldView<'a> {
        match held {
            Held::Full { max_runs } => HeldView::Full { max_runs: *max_runs },
            Held::Limited(RouteLimit {
                limit,
                probe: Some(probe),
                ..
            }) => HeldView::Probing { limit, probe },
            Held::Limited(RouteLimit { limit, .. }) => HeldView::Limited { limit },
        }
    }
}

/// `cancel --json` and the MCP `cancel` tool.
#[derive(Debug, Serialize)]
pub struct CancelView<'a> {
    #[serde(flatten)]
    pub run: RunView<'a>,
    pub cancel: CancelStatus,
}

/// What a cancel came to.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelStatus {
    Stopped,
    /// The run had ended before the cancel, so it ended as it says.
    AlreadyFinished,
    /// Its worker hasn't stopped yet, and stops on its own.
    StillStopping,
}

impl CancelStatus {
    pub fn of(outcome: &CancelOutcome) -> CancelStatus {
        match outcome {
            CancelOutcome::Stopped(_) => CancelStatus::Stopped,
            CancelOutcome::AlreadyFinished(_) => CancelStatus::AlreadyFinished,
            CancelOutcome::StillStopping => CancelStatus::StillStopping,
        }
    }
}

/// A run as `runs --json` and the MCP `runs` tool list it.
#[derive(Debug, Serialize)]
pub struct RunRow<'a> {
    pub id: &'a RunId,
    pub agent: &'a str,
    pub account: &'a str,
    pub state: RunStatus,
    pub started_at: u64,
    pub cwd: &'a Path,
}

impl<'a> RunView<'a> {
    /// `waiting_for` is what holds a waiting run back, as of now.
    pub fn new(
        record: &'a RunRecord,
        state: &'a State,
        logs: &'a Path,
        worktree: Option<&'a WorktreeReport>,
        waiting_for: Option<&'a Hold<'a>>,
    ) -> RunView<'a> {
        RunView {
            run: RunSummary::new(record),
            state: match state {
                State::Finished(outcome) => StateView::Finished(outcome),
                unfinished => StateView::Unfinished {
                    status: unfinished.status(),
                    waiting_for: waiting_for.map(|hold| WaitingView {
                        agent: &hold.route.agent,
                        account: &hold.route.account,
                        model: hold.model,
                        held: HeldView::new(&hold.held),
                    }),
                },
            },
            logs,
            worktree: worktree.map(|report| &report.worktree),
            checkout_changed: worktree.and_then(|report| report.checkout_changed.as_ref()),
        }
    }
}

impl<'a> RunSummary<'a> {
    fn new(record: &'a RunRecord) -> RunSummary<'a> {
        let route = record.route();
        RunSummary {
            id: &record.id,
            agent: &route.agent,
            account: &route.account,
            harness: route.harness.name(),
            model: record.model(),
            effort: record.effort(),
            access: record.access,
            cwd: &record.cwd,
            worktree: record.worktree.as_ref().map(|worktree| WorktreeSummary {
                path: &worktree.path,
                branch: &worktree.branch,
            }),
            started_at: record.started_at,
            fell_back_from: record.fell_back_from.iter().map(HopView::new).collect(),
            waited: record.waited.as_ref(),
            harness_session: record.harness_session.as_ref().map(|session| {
                let route = &record.routes[session.route];
                SessionView {
                    id: &session.id,
                    agent: &route.agent,
                    account: &route.account,
                }
            }),
        }
    }
}

impl<'a> HopView<'a> {
    fn new(hop: &'a LeftBehind) -> HopView<'a> {
        HopView {
            agent: &hop.agent,
            account: &hop.account,
            harness: hop.harness.name(),
            why: &hop.why,
        }
    }
}

impl<'a> RunRow<'a> {
    /// `route` is the one the run is listed under.
    pub fn new(run: &'a Run, route: &'a StoredRoute) -> RunRow<'a> {
        RunRow {
            id: &run.record.id,
            agent: &route.agent,
            account: &route.account,
            state: run.state.status(),
            started_at: run.record.started_at,
            cwd: &run.record.cwd,
        }
    }
}
