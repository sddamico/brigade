//! What `--json` output and the MCP tools say about runs. These are the
//! contract with orchestrators, apart from run.json, so a route's env and args
//! (which may hold credentials) and the worker's bookkeeping stay out of them.

use super::capacity::{CauseView, LiftsView, LimitHold, UsedUpView, limited_model};
use super::roster_file;
use crate::wording::{self, Reader};
use brigade_backend::runs::{
    CancelOutcome, CancelReason, FollowUp, HarnessSession, LeftBehind, Limited, Outcome, RunRecord, State,
    TurnedOffRoute, Waited, WaitedOn, Why,
};
use brigade_backend::slots::Hold;
use brigade_backend::standing::{Listed, Standing};
use brigade_backend::worktree::{
    AgentBranch, CheckoutChange, OffBranch, OffBranchReason, Worktree, WorktreeReport, WorktreeState,
};
use brigade_domain::access::Access;
use brigade_domain::effort::Effort;
use brigade_domain::limits::Cause;
use brigade_domain::roster::{Switch, TurnOff};
use brigade_domain::routing::Held;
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
    pub checkout_changed: Option<CheckoutChangeView<'a>>,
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
    pub effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Not::not")]
    pub write: bool,
}

#[derive(Debug, Serialize)]
pub struct WorktreeView<'a> {
    #[serde(flatten)]
    pub state: WorktreeStateView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_branch: Option<AgentBranchView<'a>>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WorktreeStateView<'a> {
    Committed {
        commit: &'a str,
    },
    Unchanged,
    Uncommitted {
        error: &'a str,
    },
    /// It held no changes, so it's gone, and so is its branch.
    Removed,
    /// A failed or cancelled run's.
    Kept {
        /// Its directory isn't there any more, though brigade didn't remove it.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        missing: bool,
    },
    /// The run's work is at `commit`, and not on the run's branch.
    OffBranch {
        commit: &'a str,
        /// Left out for a detached HEAD.
        #[serde(skip_serializing_if = "Option::is_none")]
        on_branch: Option<&'a str>,
        reason: OffBranchReasonView,
    },
}

/// Why brigade couldn't check the run's branch back out.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OffBranchReasonView {
    DetachedCommits,
    UncommittedInTheWay,
}

impl<'a> WorktreeStateView<'a> {
    fn of(state: &'a WorktreeState) -> WorktreeStateView<'a> {
        match state {
            WorktreeState::Committed { commit } => WorktreeStateView::Committed { commit },
            WorktreeState::Unchanged => WorktreeStateView::Unchanged,
            WorktreeState::Uncommitted { error } => WorktreeStateView::Uncommitted { error },
            WorktreeState::Removed => WorktreeStateView::Removed,
            WorktreeState::Kept { missing } => WorktreeStateView::Kept { missing: *missing },
            WorktreeState::OffBranch(OffBranch {
                commit,
                on_branch,
                reason,
            }) => WorktreeStateView::OffBranch {
                commit,
                on_branch: on_branch.as_deref(),
                reason: match reason {
                    OffBranchReason::DetachedCommits => OffBranchReasonView::DetachedCommits,
                    OffBranchReason::UncommittedInTheWay => OffBranchReasonView::UncommittedInTheWay,
                },
            },
        }
    }
}

/// A branch the agent switched the worktree to.
#[derive(Debug, Serialize)]
pub struct AgentBranchView<'a> {
    pub name: &'a str,
    /// Its commits that the run's branch doesn't have, oldest first.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    pub diverged: &'a [String],
}

impl<'a> AgentBranchView<'a> {
    fn new(branch: &'a AgentBranch) -> AgentBranchView<'a> {
        let AgentBranch {
            name,
            made: _,
            diverged,
        } = branch;
        AgentBranchView { name, diverged }
    }
}

/// How the user's checkout moved during the run.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckoutChangeView<'a> {
    /// Null is a detached HEAD.
    Branch { was: Option<&'a str>, now: Option<&'a str> },
    /// The same branch, at another commit.
    Head { was: &'a str, now: &'a str },
}

impl<'a> CheckoutChangeView<'a> {
    fn of(change: &'a CheckoutChange) -> CheckoutChangeView<'a> {
        match change {
            CheckoutChange::Branch { was, now } => CheckoutChangeView::Branch {
                was: was.as_deref(),
                now: now.as_deref(),
            },
            CheckoutChange::Head { was, now } => CheckoutChangeView::Head { was, now },
        }
    }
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
    pub effort: Option<&'static str>,
    pub access: &'static str,
    pub cwd: &'a Path,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeSummary<'a>>,
    pub started_at: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fell_back_from: Vec<HopView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waited: Option<WaitedView<'a>>,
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
    pub why: WhyView<'a>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "why", rename_all = "snake_case")]
pub enum WhyView<'a> {
    /// A usage limit or used-up quota, with its `message` or `quota`.
    Limited {
        #[serde(flatten)]
        cause: CauseView,
    },
    /// The account was running as many runs as it takes.
    Full,
    /// The roster turned it off after the run started, with `key` in `file`.
    TurnedOff { key: &'static str, file: Option<&'a str> },
}

impl<'a> WhyView<'a> {
    fn of(why: &'a Why) -> WhyView<'a> {
        match why {
            Why::Limited { cause } => WhyView::Limited {
                cause: CauseView::of(cause.clone()),
            },
            Why::Full => WhyView::Full,
            Why::TurnedOff { by, origin } => WhyView::TurnedOff {
                key: roster_key(*by),
                file: roster_file(origin),
            },
        }
    }
}

/// The key of an account's roster entry that turned something off.
fn roster_key(switch: Switch) -> &'static str {
    match switch {
        Switch::Enabled => "enabled",
        Switch::DisabledAgents => "disabled_agents",
    }
}

/// How long the run waited for capacity before it ran, and what for.
#[derive(Debug, Serialize)]
pub struct WaitedView<'a> {
    pub secs: u64,
    #[serde(flatten)]
    pub on: WaitedOnView<'a>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "on", rename_all = "snake_case")]
pub enum WaitedOnView<'a> {
    /// A free slot on a full account.
    Slot,
    /// A usage limit to reset.
    LimitReset,
    /// Another run to try a limit whose backoff ran out.
    Probe { run: &'a str },
}

impl<'a> WaitedView<'a> {
    fn new(waited: &'a Waited) -> WaitedView<'a> {
        let Waited { secs, on } = waited;
        WaitedView {
            secs: *secs,
            on: match on {
                WaitedOn::Slot => WaitedOnView::Slot,
                WaitedOn::LimitReset => WaitedOnView::LimitReset,
                WaitedOn::Probe { run } => WaitedOnView::Probe { run: run.as_str() },
            },
        }
    }
}

/// A finished run's outcome, or the status of one that hasn't finished.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum StateView<'a> {
    Finished(OutcomeView<'a>),
    Unfinished {
        status: &'static str,
        /// For a waiting run, the route it waits on and what holds it there.
        #[serde(skip_serializing_if = "Option::is_none")]
        waiting_for: Option<WaitingView<'a>>,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum OutcomeView<'a> {
    Done {
        /// Left out for a harness that reports none.
        #[serde(skip_serializing_if = "Option::is_none")]
        session: Option<&'a str>,
        message: &'a str,
    },
    Failed {
        error: String,
    },
    Limited(LimitedView),
    Cancelled {
        reason: CancelReasonView<'a>,
    },
}

impl<'a> OutcomeView<'a> {
    fn new(outcome: &'a Outcome, reader: Reader<'_>) -> OutcomeView<'a> {
        match outcome {
            Outcome::Done { session, message } => OutcomeView::Done {
                session: session.as_deref(),
                message,
            },
            Outcome::Failed { error } => OutcomeView::Failed {
                error: wording::runs::failure(error, reader),
            },
            Outcome::Limited(limited) => OutcomeView::Limited(LimitedView::new(limited)),
            Outcome::Cancelled { reason } => OutcomeView::Cancelled {
                reason: CancelReasonView::of(reason),
            },
        }
    }
}

/// The limit that ended a run.
#[derive(Debug, Serialize)]
pub struct LimitedView {
    /// False when brigade knew of the limit and didn't start the harness.
    pub ran: bool,
    #[serde(flatten)]
    pub cause: LimitedCauseView,
    /// The model the limit is on; left out when it's on the whole account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// One of `until`, `retry_at` and `probe`.
    #[serde(flatten)]
    pub lifts: LiftsView,
}

/// What a limited run's limit comes from. The harness's words go under
/// `error`, where a failed run has its error.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitedCauseView {
    Error(String),
    Quota(UsedUpView),
}

impl LimitedView {
    fn new(limited: &Limited) -> LimitedView {
        let Limited {
            ran,
            cause,
            scope,
            lifts,
        } = limited.clone();
        LimitedView {
            ran,
            cause: match cause {
                Cause::Message(message) => LimitedCauseView::Error(message),
                Cause::Quota(quota) => LimitedCauseView::Quota(UsedUpView::of(quota)),
            },
            model: limited_model(scope),
            lifts: LiftsView::of(lifts),
        }
    }
}

/// Why a run was cancelled.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CancelReasonView<'a> {
    User,
    /// Whoever ran it in the foreground got this signal.
    Interrupted {
        signal: i32,
    },
    /// Nobody waited on it for this long.
    LeaseLapsed {
        secs: u64,
    },
    /// Its worker got this signal.
    WorkerSignal {
        signal: i32,
    },
    /// While it waited, the roster turned off every route it could take.
    TurnedOff {
        routes: Vec<TurnedOffRouteView<'a>>,
    },
}

impl<'a> CancelReasonView<'a> {
    fn of(reason: &'a CancelReason) -> CancelReasonView<'a> {
        match reason {
            CancelReason::User => CancelReasonView::User,
            CancelReason::Interrupted { signal } => CancelReasonView::Interrupted { signal: *signal },
            CancelReason::LeaseLapsed { secs } => CancelReasonView::LeaseLapsed { secs: *secs },
            CancelReason::WorkerSignal { signal } => CancelReasonView::WorkerSignal { signal: *signal },
            CancelReason::TurnedOff { routes } => CancelReasonView::TurnedOff {
                routes: routes.iter().map(TurnedOffRouteView::new).collect(),
            },
        }
    }
}

/// A route the roster turned off, with `key` in `file`.
#[derive(Debug, Serialize)]
pub struct TurnedOffRouteView<'a> {
    pub agent: &'a str,
    pub account: &'a str,
    pub key: &'static str,
    pub file: Option<&'a str>,
}

impl<'a> TurnedOffRouteView<'a> {
    fn new(route: &'a TurnedOffRoute) -> TurnedOffRouteView<'a> {
        let TurnedOffRoute {
            agent,
            by: TurnOff { account, by, origin },
        } = route;
        TurnedOffRouteView {
            agent: agent.as_str(),
            account,
            key: roster_key(*by),
            file: roster_file(origin),
        }
    }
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

impl<'a> WaitingView<'a> {
    fn new(hold: &'a Hold) -> WaitingView<'a> {
        let Hold { route, model, held } = hold;
        WaitingView {
            agent: route.agent.as_str(),
            account: route.account.as_str(),
            model,
            held: HeldView::of(held),
        }
    }
}

/// What keeps the route from taking the run, as `brigade agents` names a
/// route's state.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HeldView<'a> {
    Full {
        max_runs: u32,
    },
    /// The roster turned the route off with `key` in `file`, so the run's
    /// worker cancels it on its next look.
    TurnedOff {
        key: &'static str,
        file: Option<&'a str>,
    },
    #[serde(untagged)]
    Limit(LimitHold),
}

impl<'a> HeldView<'a> {
    fn of(held: &'a Held) -> HeldView<'a> {
        match held {
            Held::Full { max_runs } => HeldView::Full { max_runs: *max_runs },
            Held::Limited(limit) => HeldView::Limit(LimitHold::of(limit.clone())),
            // The account is the route's, which `waiting_for` names.
            Held::TurnedOff(TurnOff { account: _, by, origin }) => HeldView::TurnedOff {
                key: roster_key(*by),
                file: roster_file(origin),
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
    pub id: &'a str,
    pub agent: &'a str,
    pub account: &'a str,
    pub state: &'static str,
    pub started_at: u64,
    pub cwd: &'a Path,
    /// The directory it was asked to start in, which isn't its cwd when brigade
    /// made it a worktree. Left out when brigade doesn't know.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_in: Option<&'a Path>,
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
        let (worktree, checkout_changed) = match worktree {
            Some(WorktreeReport {
                worktree,
                agent_branch,
                checkout_changed,
            }) => {
                let worktree = WorktreeView {
                    state: WorktreeStateView::of(worktree),
                    agent_branch: agent_branch.as_ref().map(AgentBranchView::new),
                };
                (Some(worktree), checkout_changed.as_ref())
            }
            None => (None, None),
        };
        RunView {
            run: RunSummary::new(record),
            state: match state {
                State::Finished(outcome) => StateView::Finished(OutcomeView::new(outcome, reader)),
                unfinished @ (State::Running | State::Waiting | State::Lost) => StateView::Unfinished {
                    status: unfinished.status().as_str(),
                    waiting_for: hold.as_ref().map(WaitingView::new),
                },
            },
            account_limited: *account_limited,
            follow_up: record.follow_up(state).map(FollowUpView::from),
            logs,
            worktree,
            checkout_changed: checkout_changed.map(CheckoutChangeView::of),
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
            agent: agent.as_str(),
            account: account.as_str(),
            resume: session,
            cwd,
            model,
            effort: effort.map(Effort::as_str),
            write: access == Access::Write,
        }
    }
}

impl<'a> RunSummary<'a> {
    fn new(record: &'a RunRecord) -> RunSummary<'a> {
        let RunRecord {
            version: _,
            id,
            routes: _,
            current: _,
            asked_model: _,
            asked_effort: _,
            access,
            cwd,
            started_in: _,
            worktree,
            resume: _,
            depth: _,
            started_at,
            fell_back_from,
            waited,
            harness_session,
            wait: _,
        } = record;
        let route = record.route();
        RunSummary {
            id: id.as_str(),
            agent: route.agent.as_str(),
            account: route.account.as_str(),
            harness: route.harness.name(),
            model: record.model(),
            effort: record.runs_at().map(Effort::as_str),
            access: access.as_str(),
            cwd,
            worktree: worktree.as_ref().map(WorktreeSummary::new),
            started_at: *started_at,
            fell_back_from: fell_back_from.iter().map(HopView::new).collect(),
            waited: waited.as_ref().map(WaitedView::new),
            harness_session: harness_session.as_ref().map(|session| {
                let HarnessSession { route, id } = session;
                let route = record.route_at(*route);
                SessionView {
                    id,
                    agent: route.agent.as_str(),
                    account: route.account.as_str(),
                }
            }),
        }
    }
}

impl<'a> WorktreeSummary<'a> {
    fn new(worktree: &'a Worktree) -> WorktreeSummary<'a> {
        let Worktree {
            path,
            branch,
            repo: _,
            base: _,
            left_out_uncommitted,
            reused: _,
            off_branch: _,
            started_on: _,
            checkout: _,
            checkout_head: _,
            checkout_branch: _,
        } = worktree;
        WorktreeSummary {
            path,
            branch,
            left_out_uncommitted: *left_out_uncommitted,
        }
    }
}

impl<'a> HopView<'a> {
    fn new(hop: &'a LeftBehind) -> HopView<'a> {
        let LeftBehind {
            agent,
            account,
            harness,
            why,
        } = hop;
        HopView {
            agent: agent.as_str(),
            account: account.as_str(),
            harness: harness.name(),
            why: WhyView::of(why),
        }
    }
}

impl<'a> RunRow<'a> {
    fn new(run: &'a Listed) -> RunRow<'a> {
        let Listed { record, state, route } = run;
        RunRow {
            id: record.id.as_str(),
            agent: route.agent.as_str(),
            account: route.account.as_str(),
            state: state.status().as_str(),
            started_at: record.started_at,
            cwd: &record.cwd,
            started_in: record.started_in.as_deref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{self, named};
    use brigade_backend::json;
    use brigade_backend::runs::RunError;
    use brigade_domain::limits::{Lifts, LimitInEffect, Scope, UsedUp, Window};
    use brigade_domain::roster::Origin;
    use brigade_domain::run_id::RunId;
    use serde_json::json;

    fn standing(state: State) -> Standing {
        Standing {
            record: testing::run(json!({})),
            state,
            logs: "/runs/neon-00000a".into(),
            worktree: None,
            warning: None,
            hold: None,
            account_limited: false,
        }
    }

    /// What `--json` prints of a run, after its `run` and before its `logs`.
    fn printed(standing: &Standing) -> String {
        let view = RunView::new(standing, Reader::CommandLine);
        let run = format!(r#"{{"run":{},"#, json::compact(&view.run));
        let printed = json::compact(&view);
        let rest = printed.strip_prefix(&run).unwrap();
        let (fields, _) = rest.split_once(r#","logs":"/runs/neon-00000a""#).unwrap();
        fields.to_string()
    }

    /// What `--json` prints of `record`, after the fields every run has.
    fn printed_run(record: &RunRecord) -> String {
        let printed = json::compact(&RunSummary::new(record));
        let (_, rest) = printed.split_once(r#""started_at":0,"#).unwrap();
        rest.strip_suffix('}').unwrap().to_string()
    }

    fn out_of_credits(scope: Scope, lifts: Lifts) -> LimitInEffect {
        LimitInEffect {
            scope,
            since: 1_000,
            cause: Cause::Message("out of credits".into()),
            lifts,
        }
    }

    fn used_up(window: Window) -> Cause {
        Cause::Quota(UsedUp {
            name: "Example models".into(),
            window,
        })
    }

    fn turn_off(account: &str, by: Switch, origin: Origin) -> TurnOff {
        TurnOff {
            account: account.into(),
            by,
            origin,
        }
    }

    #[test]
    fn a_finished_run_prints_its_reply_error_or_limit() {
        let model = || Scope::Model("gemini-4-neon".into());
        let probe = || Lifts::Probe(RunId::parse("neon-00000b").unwrap());
        for (outcome, fields) in [
            (
                Outcome::Done {
                    session: Some("s-1".into()),
                    message: "hi".into(),
                },
                r#""status":"done","session":"s-1","message":"hi","follow_up":{"agent":"neon","account":"agy","resume":"s-1","cwd":"/"}"#,
            ),
            (
                Outcome::Done {
                    session: None,
                    message: "hi".into(),
                },
                r#""status":"done","message":"hi""#,
            ),
            (
                Outcome::Failed {
                    error: RunError::Said("it broke".into()),
                },
                r#""status":"failed","error":"it broke""#,
            ),
            (
                Outcome::Limited(Limited::new(true, out_of_credits(Scope::Account, Lifts::Until(9_000)))),
                r#""status":"limited","ran":true,"error":"out of credits","until":9000"#,
            ),
            (
                Outcome::Limited(Limited::new(false, out_of_credits(model(), Lifts::RetryAt(2_800)))),
                r#""status":"limited","ran":false,"error":"out of credits","model":"gemini-4-neon","retry_at":2800"#,
            ),
            (
                Outcome::Limited(Limited {
                    ran: false,
                    cause: used_up(Window::Named("weekly".into())),
                    scope: model(),
                    lifts: probe(),
                }),
                r#""status":"limited","ran":false,"quota":{"name":"Example models","window":{"named":"weekly"}},"model":"gemini-4-neon","probe":"neon-00000b""#,
            ),
            (
                Outcome::Limited(Limited {
                    ran: false,
                    cause: used_up(Window::Unnamed),
                    scope: Scope::Account,
                    lifts: Lifts::Until(9_000),
                }),
                r#""status":"limited","ran":false,"quota":{"name":"Example models"},"until":9000"#,
            ),
        ] {
            assert_eq!(printed(&standing(State::Finished(outcome))), fields);
        }
    }

    #[test]
    fn a_cancelled_run_prints_who_or_what_stopped_it() {
        let turned_off = CancelReason::TurnedOff {
            routes: vec![
                TurnedOffRoute {
                    agent: named("neon"),
                    by: turn_off("agy", Switch::Enabled, Origin::User("/roster.toml".into())),
                },
                TurnedOffRoute {
                    agent: named("sol"),
                    by: turn_off("codex", Switch::DisabledAgents, Origin::BuiltIn),
                },
            ],
        };
        for (reason, fields) in [
            (CancelReason::User, r#"{"kind":"user"}"#),
            (
                CancelReason::Interrupted { signal: 2 },
                r#"{"kind":"interrupted","signal":2}"#,
            ),
            (
                CancelReason::LeaseLapsed { secs: 90 },
                r#"{"kind":"lease_lapsed","secs":90}"#,
            ),
            (
                CancelReason::WorkerSignal { signal: 15 },
                r#"{"kind":"worker_signal","signal":15}"#,
            ),
            (
                turned_off,
                r#"{"kind":"turned_off","routes":[{"agent":"neon","account":"agy","key":"enabled","file":"/roster.toml"},{"agent":"sol","account":"codex","key":"disabled_agents","file":null}]}"#,
            ),
        ] {
            assert_eq!(
                printed(&standing(State::Finished(Outcome::Cancelled { reason }))),
                format!(r#""status":"cancelled","reason":{fields}"#)
            );
        }
    }

    #[test]
    fn a_waiting_run_prints_the_route_it_waits_on_and_what_holds_it() {
        let on_model = Scope::Model("gemini-4-neon".into());
        let probe = Lifts::Probe(RunId::parse("neon-00000b").unwrap());
        for (held, fields) in [
            (Held::Full { max_runs: 2 }, r#""state":"full","max_runs":2"#),
            (
                Held::TurnedOff(turn_off(
                    "agy",
                    Switch::DisabledAgents,
                    Origin::User("/roster.toml".into()),
                )),
                r#""state":"turned_off","key":"disabled_agents","file":"/roster.toml""#,
            ),
            (
                Held::TurnedOff(turn_off("agy", Switch::Enabled, Origin::BuiltIn)),
                r#""state":"turned_off","key":"enabled","file":null"#,
            ),
            (
                Held::Limited(out_of_credits(Scope::Account, Lifts::Until(9_000))),
                r#""state":"limited","limit":{"since":1000,"message":"out of credits","until":9000}"#,
            ),
            (
                Held::Limited(out_of_credits(on_model, probe)),
                r#""state":"probing","limit":{"model":"gemini-4-neon","since":1000,"message":"out of credits","probe":"neon-00000b"}"#,
            ),
        ] {
            let mut waiting = standing(State::Waiting);
            waiting.hold = Some(Hold {
                route: waiting.record.route().clone(),
                model: "gemini-4-neon".into(),
                held,
            });
            assert_eq!(
                printed(&waiting),
                format!(
                    r#""status":"waiting","waiting_for":{{"agent":"neon","account":"agy","model":"gemini-4-neon",{fields}}}"#
                )
            );
        }
        for (state, status) in [
            (State::Waiting, "waiting"),
            (State::Running, "running"),
            (State::Lost, "lost"),
        ] {
            assert_eq!(printed(&standing(state)), format!(r#""status":"{status}""#));
        }
    }

    #[test]
    fn an_ended_run_prints_what_became_of_its_worktree() {
        let state = |worktree| WorktreeReport {
            worktree,
            agent_branch: None,
            checkout_changed: None,
        };
        let off_branch = |on_branch: Option<&str>, reason| {
            state(WorktreeState::OffBranch(OffBranch {
                commit: "4d6e8f0".into(),
                on_branch: on_branch.map(String::from),
                reason,
            }))
        };
        let agent_branch = |diverged: &[&str]| WorktreeReport {
            agent_branch: Some(AgentBranch {
                name: "fix".into(),
                made: true,
                diverged: diverged.iter().map(|commit| commit.to_string()).collect(),
            }),
            ..state(WorktreeState::Unchanged)
        };
        let checkout_changed = |change| WorktreeReport {
            checkout_changed: Some(change),
            ..state(WorktreeState::Unchanged)
        };
        for (report, fields) in [
            (
                state(WorktreeState::Committed {
                    commit: "3c5d7e9".into(),
                }),
                r#""worktree":{"state":"committed","commit":"3c5d7e9"}"#,
            ),
            (state(WorktreeState::Unchanged), r#""worktree":{"state":"unchanged"}"#),
            (
                state(WorktreeState::Uncommitted {
                    error: "git commit failed".into(),
                }),
                r#""worktree":{"state":"uncommitted","error":"git commit failed"}"#,
            ),
            (state(WorktreeState::Removed), r#""worktree":{"state":"removed"}"#),
            (
                state(WorktreeState::Kept { missing: false }),
                r#""worktree":{"state":"kept"}"#,
            ),
            (
                state(WorktreeState::Kept { missing: true }),
                r#""worktree":{"state":"kept","missing":true}"#,
            ),
            (
                off_branch(None, OffBranchReason::DetachedCommits),
                r#""worktree":{"state":"off_branch","commit":"4d6e8f0","reason":"detached_commits"}"#,
            ),
            (
                off_branch(Some("fix"), OffBranchReason::UncommittedInTheWay),
                r#""worktree":{"state":"off_branch","commit":"4d6e8f0","on_branch":"fix","reason":"uncommitted_in_the_way"}"#,
            ),
            (
                agent_branch(&[]),
                r#""worktree":{"state":"unchanged","agent_branch":{"name":"fix"}}"#,
            ),
            (
                agent_branch(&["5e7f901", "6f80a12"]),
                r#""worktree":{"state":"unchanged","agent_branch":{"name":"fix","diverged":["5e7f901","6f80a12"]}}"#,
            ),
            (
                checkout_changed(CheckoutChange::Branch {
                    was: Some("main".into()),
                    now: None,
                }),
                r#""worktree":{"state":"unchanged"},"checkout_changed":{"kind":"branch","was":"main","now":null}"#,
            ),
            (
                checkout_changed(CheckoutChange::Head {
                    was: "1f0c2d4".into(),
                    now: "2a1b3c4".into(),
                }),
                r#""worktree":{"state":"unchanged"},"checkout_changed":{"kind":"head","was":"1f0c2d4","now":"2a1b3c4"}"#,
            ),
        ] {
            let mut ended = standing(State::Finished(Outcome::Done {
                session: None,
                message: "hi".into(),
            }));
            ended.worktree = Some(report);
            let printed = json::compact(&RunView::new(&ended, Reader::CommandLine));
            assert!(
                printed.ends_with(&format!(r#""logs":"/runs/neon-00000a",{fields}}}"#)),
                "{printed}"
            );
        }
    }

    #[test]
    fn a_run_prints_the_routes_it_left_and_why() {
        for (why, fields) in [
            (
                Why::Limited {
                    cause: Cause::Message("out of credits".into()),
                },
                r#""why":"limited","message":"out of credits""#,
            ),
            (
                Why::Limited {
                    cause: used_up(Window::Minutes(300)),
                },
                r#""why":"limited","quota":{"name":"Example models","window":{"minutes":300}}"#,
            ),
            (Why::Full, r#""why":"full""#),
            (
                Why::TurnedOff {
                    by: Switch::DisabledAgents,
                    origin: Origin::User("/roster.toml".into()),
                },
                r#""why":"turned_off","key":"disabled_agents","file":"/roster.toml""#,
            ),
            (
                Why::TurnedOff {
                    by: Switch::Enabled,
                    origin: Origin::BuiltIn,
                },
                r#""why":"turned_off","key":"enabled","file":null"#,
            ),
        ] {
            let mut record = testing::run(json!({}));
            record.fell_back_from = vec![LeftBehind {
                agent: named("opus"),
                account: named("claude"),
                harness: record.route().harness.clone(),
                why,
            }];
            assert_eq!(
                printed_run(&record),
                format!(r#""fell_back_from":[{{"agent":"opus","account":"claude","harness":"agy",{fields}}}]"#)
            );
        }
    }

    #[test]
    fn a_run_prints_what_it_waited_for() {
        let run = RunId::parse("neon-00000b").unwrap();
        for (on, fields) in [
            (WaitedOn::Slot, r#""on":"slot""#),
            (WaitedOn::LimitReset, r#""on":"limit_reset""#),
            (WaitedOn::Probe { run }, r#""on":"probe","run":"neon-00000b""#),
        ] {
            let mut record = testing::run(json!({}));
            record.waited = Some(Waited { secs: 5, on });
            assert_eq!(printed_run(&record), format!(r#""waited":{{"secs":5,{fields}}}"#));
        }
    }

    #[test]
    fn a_follow_up_prints_only_the_choices_the_run_made() {
        let mut done = standing(State::Finished(Outcome::Done {
            session: Some("s-1".into()),
            message: "hi".into(),
        }));
        done.record.asked_model = Some("example-model-30b".into());
        done.record.asked_effort = Some(Effort::High);
        done.record.access = Access::Write;
        assert_eq!(
            printed(&done),
            r#""status":"done","session":"s-1","message":"hi","follow_up":{"agent":"neon","account":"agy","resume":"s-1","cwd":"/","model":"example-model-30b","effort":"high","write":true}"#
        );
    }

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
