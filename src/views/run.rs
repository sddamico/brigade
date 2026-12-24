//! What `--json` output and the MCP tools say about runs. These are the
//! contract with orchestrators, apart from run.json, so a route's env and args
//! (which may hold credentials) and the worker's bookkeeping stay out of them.

use crate::access::Access;
use crate::effort::Effort;
use crate::roster::{Origin, Switch};
use crate::run_id::RunId;
use crate::run_status::RunStatus;
use crate::runs::{CancelOutcome, FollowUp, LeftBehind, Outcome, RunRecord, State, Waited, Why};
use crate::standing::{Listed, Standing};
use crate::views::capacity::LimitHold;
use crate::wording::{self, Reader};
use crate::worker::Held;
use crate::worktree::{AgentBranch, CheckoutChange, WorktreeState};
use serde::Serialize;
use std::ops::Not;
use std::path::Path;

/// Each run of a listing.
pub fn rows(runs: &[Listed]) -> Vec<RunRow<'_>> {
    runs.iter().map(RunRow::new).collect()
}

/// A run and where it stands: `run --json`, `wait --json` and the MCP `run`
/// and `wait` tools.
#[derive(Debug, Serialize)]
pub struct RunView<'a> {
    pub run: RunSummary<'a>,
    #[serde(flatten)]
    pub state: StateView<'a>,
    /// For a run a limit on its model ended: its whole account is limited now
    /// too.
    #[serde(skip_serializing_if = "Not::not")]
    pub account_limited: bool,
    /// How to continue its session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follow_up: Option<FollowUpView<'a>>,
    /// The run's directory, with the harness's logs.
    pub logs: &'a Path,
    /// What became of the run's worktree, once it ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkout_changed: Option<&'a CheckoutChange>,
}

/// A follow-up as the MCP `run` tool's arguments, to pass back with a `task`.
#[derive(Debug, Serialize)]
pub struct FollowUpView<'a> {
    pub agent: &'a str,
    pub account: &'a str,
    pub resume: &'a str,
    pub cwd: &'a Path,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    #[serde(skip_serializing_if = "Not::not")]
    pub write: bool,
}

#[derive(Debug, Serialize)]
pub struct WorktreeView<'a> {
    #[serde(flatten)]
    pub state: &'a WorktreeState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_branch: Option<&'a AgentBranch>,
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
    /// The checkout had uncommitted changes, which the worktree started
    /// without.
    #[serde(skip_serializing_if = "Not::not")]
    pub left_out_uncommitted: bool,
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

/// A finished run's outcome, or the status of one that hasn't finished.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum StateView<'a> {
    /// Any outcome but a failure, as result.json has it.
    Finished(&'a Outcome),
    Failed {
        status: RunStatus,
        error: String,
    },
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
    pub held: HeldView,
}

/// What keeps the route from taking the run, as `brigade agents` names a
/// route's state.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HeldView {
    Full {
        max_runs: u32,
    },
    /// The roster turned the route off with `key` in `file`, so the run's
    /// worker cancels it on its next look.
    TurnedOff {
        #[serde(rename = "key")]
        by: Switch,
        #[serde(rename = "file")]
        origin: Origin,
    },
    #[serde(untagged)]
    Limit(LimitHold),
}

impl HeldView {
    fn new(held: &Held) -> HeldView {
        match held {
            Held::Full { max_runs } => HeldView::Full { max_runs: *max_runs },
            Held::Limited(limit) => HeldView::Limit(LimitHold::of(limit.clone())),
            Held::TurnedOff(turn_off) => HeldView::TurnedOff {
                by: turn_off.by,
                origin: turn_off.origin.clone(),
            },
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
    /// `state` is where the run stands after the cancel. One still stopping
    /// when the cancel gave up on it may have stopped since.
    pub fn of(outcome: &CancelOutcome, state: &State) -> CancelStatus {
        match (outcome, state) {
            (CancelOutcome::AlreadyFinished(_), _) => CancelStatus::AlreadyFinished,
            (CancelOutcome::Stopped(_), _) | (CancelOutcome::StillStopping, State::Finished(_)) => {
                CancelStatus::Stopped
            }
            (CancelOutcome::StillStopping, State::Waiting | State::Running | State::Lost) => {
                CancelStatus::StillStopping
            }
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
    pub fn new(standing: &'a Standing, reader: Reader<'_>) -> RunView<'a> {
        let Standing {
            record,
            state,
            logs,
            worktree,
            warning: _,
            hold,
            account_limited,
        } = standing;
        let worktree = worktree.as_ref();
        RunView {
            run: RunSummary::new(record),
            state: match state {
                State::Finished(Outcome::Failed { error }) => StateView::Failed {
                    status: state.status(),
                    error: wording::runs::failure(error, reader),
                },
                State::Finished(outcome) => StateView::Finished(outcome),
                unfinished @ (State::Running | State::Waiting | State::Lost) => StateView::Unfinished {
                    status: unfinished.status(),
                    waiting_for: hold.as_ref().map(|hold| WaitingView {
                        agent: &hold.route.agent,
                        account: &hold.route.account,
                        model: &hold.model,
                        held: HeldView::new(&hold.held),
                    }),
                },
            },
            account_limited: *account_limited,
            follow_up: record.follow_up(state).map(FollowUpView::from),
            logs,
            worktree: worktree.map(|report| WorktreeView {
                state: &report.worktree,
                agent_branch: report.agent_branch.as_ref(),
            }),
            checkout_changed: worktree.and_then(|report| report.checkout_changed.as_ref()),
        }
    }
}

impl<'a> From<FollowUp<'a>> for FollowUpView<'a> {
    fn from(follow_up: FollowUp<'a>) -> FollowUpView<'a> {
        let FollowUp {
            agent,
            account,
            session,
            cwd,
            model,
            effort,
            access,
        } = follow_up;
        FollowUpView {
            agent,
            account,
            resume: session,
            cwd,
            model,
            effort,
            write: access == Access::Write,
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
            effort: record.runs_at(),
            access: record.access,
            cwd: &record.cwd,
            worktree: record.worktree.as_ref().map(|worktree| WorktreeSummary {
                path: &worktree.path,
                branch: &worktree.branch,
                left_out_uncommitted: worktree.left_out_uncommitted,
            }),
            started_at: record.started_at,
            fell_back_from: record.fell_back_from.iter().map(HopView::new).collect(),
            waited: record.waited.as_ref(),
            harness_session: record.harness_session.as_ref().map(|session| {
                let route = record.route_at(session.route);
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
    fn new(run: &'a Listed) -> RunRow<'a> {
        RunRow {
            id: &run.record.id,
            agent: &run.route.agent,
            account: &run.route.account,
            state: run.state.status(),
            started_at: run.record.started_at,
            cwd: &run.record.cwd,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::RunError;

    #[test]
    fn a_cancel_that_gave_up_on_a_run_that_has_ended_since_says_it_stopped() {
        let ended = State::Finished(Outcome::Failed {
            error: RunError::NeverStarted,
        });
        let still = CancelOutcome::StillStopping;
        assert_eq!(CancelStatus::of(&still, &ended), CancelStatus::Stopped);
        assert_eq!(CancelStatus::of(&still, &State::Running), CancelStatus::StillStopping);
    }
}
