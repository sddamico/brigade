//! What `--json` output and the MCP tools say about runs. These are the
//! contract with orchestrators, apart from run.json, so a route's env and args
//! (which may hold credentials) and the worker's bookkeeping stay out of them.

use crate::access::Access;
use crate::effort::Effort;
use crate::run_status::RunStatus;
use crate::runs::{FellBack, Outcome, Run, RunRecord, State, Waited};
use crate::worktree::{WorktreeReport, WorktreeState};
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
    pub checkout_changed: Option<&'a str>,
}

/// The run itself, on the route it took last.
#[derive(Debug, Serialize)]
pub struct RunSummary<'a> {
    pub id: &'a str,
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
    pub harness_session: Option<&'a str>,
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
    pub error: &'a str,
    pub limited: bool,
}

/// A finished run's outcome, as result.json has it, or the status of one that
/// hasn't finished.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum StateView<'a> {
    Finished(&'a Outcome),
    Unfinished { status: RunStatus },
}

/// `cancel --json` and the MCP `cancel` tool.
#[derive(Debug, Serialize)]
pub struct CancelView<'a> {
    #[serde(flatten)]
    pub run: RunView<'a>,
    /// The run had ended before the cancel, so it ended as it says.
    pub already_finished: bool,
}

/// A run as `runs --json` and the MCP `runs` tool list it.
#[derive(Debug, Serialize)]
pub struct RunRow<'a> {
    pub id: &'a str,
    pub agent: &'a str,
    pub account: &'a str,
    pub state: RunStatus,
    pub started_at: u64,
    pub cwd: &'a Path,
}

impl<'a> RunView<'a> {
    pub fn new(
        record: &'a RunRecord,
        state: &'a State,
        logs: &'a Path,
        worktree: Option<&'a WorktreeReport>,
    ) -> RunView<'a> {
        RunView {
            run: RunSummary::new(record),
            state: match state {
                State::Finished(outcome) => StateView::Finished(outcome),
                unfinished => StateView::Unfinished {
                    status: unfinished.status(),
                },
            },
            logs,
            worktree: worktree.map(|report| &report.worktree),
            checkout_changed: worktree.and_then(|report| report.checkout_changed.as_deref()),
        }
    }
}

impl<'a> RunSummary<'a> {
    fn new(record: &'a RunRecord) -> RunSummary<'a> {
        let route = &record.route;
        RunSummary {
            id: &record.id,
            agent: &route.agent,
            account: &route.account,
            harness: route.harness.name(),
            model: &record.model,
            effort: record.effort,
            access: record.access,
            cwd: &record.cwd,
            worktree: record.worktree.as_ref().map(|worktree| WorktreeSummary {
                path: &worktree.path,
                branch: &worktree.branch,
            }),
            started_at: record.started_at,
            fell_back_from: record.fell_back_from.iter().map(HopView::new).collect(),
            waited: record.waited.as_ref(),
            harness_session: record.harness_session.as_deref(),
        }
    }
}

impl<'a> HopView<'a> {
    fn new(hop: &'a FellBack) -> HopView<'a> {
        HopView {
            agent: &hop.agent,
            account: &hop.account,
            harness: hop.harness.name(),
            error: &hop.error,
            limited: hop.limited,
        }
    }
}

impl<'a> RunRow<'a> {
    pub fn new(run: &'a Run) -> RunRow<'a> {
        RunRow {
            id: &run.record.id,
            agent: &run.record.route.agent,
            account: &run.record.route.account,
            state: run.state.status(),
            started_at: run.record.started_at,
            cwd: &run.record.cwd,
        }
    }
}
