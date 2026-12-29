//! What brigade prints. Forwarder agents hand this output back verbatim, so the
//! footer carries everything the orchestrating agent needs to continue a run.

use crate::views::capacity::{
    AccountStateView, AccountView, AgentView, BenchmarkSourceView, BenchmarkView, CauseView, LiftsView, LimitView,
    QuotaView, RefusedRouteView, RefusedView, RouteStateView, RouteView, SourceView, UsageStatusView, UsageView,
    WindowView, percent_used,
};
use crate::views::run::RunRow;
use crate::wording::{Reader, RunOption};
use brigade_backend::accounts::{Cleared, Unreadable};
use brigade_backend::install::Change;
use brigade_backend::process::signal_name;
use brigade_backend::runs::{CancelReason, FollowUp, Limited, RunRecord, WaitedOn, Why};
use brigade_backend::slots::Hold;
use brigade_backend::time::local_time;
use brigade_backend::worktree::{
    AgentBranch, CheckoutChange, OffBranch, OffBranchReason, WorktreeReport, WorktreeState, short_sha,
};
use brigade_domain::access::Access;
use brigade_domain::effort::Effort;
use brigade_domain::limits::{Lifts, Scope, WEEK_MINS};
use brigade_domain::names::AccountName;
use brigade_domain::roster::{Origin, Switch, TurnOff, turned_off_by};
use brigade_domain::routing::Held;
use brigade_domain::run_status::RunStatus;
use brigade_domain::words::listing;
use std::path::Path;

/// A detached run's wait slice. It stays under the 2 minute default timeout of
/// Claude Code's shell calls, which a forwarder may not raise.
pub const WAIT_SLICE_SECS: u64 = 100;

/// The exit code when the run is still going.
pub const EXIT_STILL_RUNNING: u8 = 3;
/// The exit code of a run that ended on a usage limit, apart from other
/// failures, because retrying it before the limit resets fails the same way.
pub const EXIT_LIMITED: u8 = 4;

pub fn done(
    record: &RunRecord,
    follow_up: Option<&FollowUp>,
    message: &str,
    worktree: Option<&WorktreeReport>,
) -> String {
    let route = record.route();
    let mut out = format!(
        "{message}\n\n{}[brigade] {} ran in {} on the {} account ({}, {}, {}) as run {}\n",
        fell_back(record),
        route.agent,
        route.harness.product(),
        route.account,
        record.model(),
        effort_label(record.runs_at().map(Effort::as_str)),
        record.access.as_str(),
        record.id,
    );
    if let Some(follow_up) = follow_up {
        out.push_str(&continue_with(follow_up));
    }
    out.push_str(&worktree_lines(record, worktree));
    out
}

fn continue_with(follow_up: &FollowUp) -> String {
    let FollowUp {
        agent,
        account,
        session,
        cwd,
        model,
        effort,
        access,
    } = follow_up;
    let mut choices = String::new();
    if let Some(model) = model {
        choices.push_str(&format!(" --model {}", shell_quote(model)));
    }
    if let Some(effort) = effort {
        choices.push_str(&format!(" --effort {effort}"));
    }
    if *access == Access::Write {
        choices.push_str(" --write");
    }
    format!(
        "[brigade] continue it with: brigade run {} --account {} {} --cwd {}{choices}\n",
        shell_quote(agent.as_str()),
        shell_quote(account.as_str()),
        resume_option(session),
        shell_quote(&cwd.to_string_lossy()),
    )
}

/// A session that starts with a dash would read as an option in a word of its own.
fn resume_option(session: &str) -> String {
    let joined_by = if session.starts_with('-') { '=' } else { ' ' };
    format!("--resume{joined_by}{}", shell_quote(session))
}

pub fn failed(record: &RunRecord, error: &str, logs: &Path, worktree: Option<&WorktreeReport>) -> String {
    format!(
        "{}[brigade] {} failed on the {} account: {error}\n{}{}[brigade] logs: {}\n",
        fell_back(record),
        record.route().agent,
        record.route().account,
        harness_session(record),
        worktree_lines(record, worktree),
        logs.display()
    )
}

/// The session a run that didn't finish left behind, so it can be resumed or
/// deleted. One from a route the run has since left names that route's account.
fn harness_session(record: &RunRecord) -> String {
    let Some(session) = &record.harness_session else {
        return String::new();
    };
    let route = record.route_at(session.route);
    let product = route.harness.product();
    let on = if session.route == record.current {
        String::new()
    } else {
        format!(" on the {} account", route.account)
    };
    let id = &session.id;
    match &record.resume {
        Some(asked) if asked != id => {
            format!("[brigade] its {product} session{on} is {id}, a new one, not {asked} as asked\n")
        }
        _ => format!("[brigade] its {product} session{on} is {id}\n"),
    }
}

/// Quoted for a POSIX shell when it needs to be, so a printed command can be
/// run as it stands.
pub fn shell_quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:@%+=,".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// Hosts often answer without loading the skill, so the advice on what to do
/// next travels in the reply itself.
/// `account_limited` is whether the whole account is limited too, beside a
/// limit on the run's model.
pub fn limited(
    record: &RunRecord,
    limited: &Limited,
    account_limited: bool,
    logs: &Path,
    worktree: Option<&WorktreeReport>,
) -> String {
    let Limited {
        ran,
        cause,
        scope,
        lifts,
    } = limited;
    let error = said(&CauseView::of(cause.clone()));
    let route = record.route();
    let (agent, harness, account) = (&route.agent, route.harness.product(), &route.account);
    let limited = limited_on(scope, account);
    let what = if *ran {
        format!("[brigade] {agent} hit a usage limit in {harness}: {error}\n")
    } else {
        format!("[brigade] {agent} didn't run: {limited} is still limited: {error}\n")
    };
    let when = match lifts {
        Lifts::Probe(probe) => {
            format!("[brigade] run {probe} is trying {limited} now, and brigade holds other runs until it ends\n")
        }
        Lifts::Until(until) => format!("[brigade] {limited} is limited until {}\n", local_time(*until)),
        Lifts::RetryAt(retry) => format!(
            "[brigade] brigade has no reset time it can use from {harness}, so it lets one run try {limited} again \
             after {}\n",
            local_time(*retry)
        ),
    };
    let shared = match scope {
        Scope::Model(model) if account_limited => {
            format!("runs on {model} share this limit, and the whole {account} account is limited too")
        }
        Scope::Model(model) => {
            format!("runs on {model} share this limit, though other models on the {account} account may not")
        }
        Scope::Account => format!("agents on the {account} account share this limit"),
    };
    // Each "don't" by name: "don't retry, switch or answer" also reads as
    // "don't retry; switch or answer".
    format!(
        "{}{what}{when}[brigade] {shared}, so don't retry it, don't switch to another agent and don't answer in its \
         place. Tell the user what it said and let them choose what to do; `brigade capacity` shows which agents are \
         free\n{}{}[brigade] logs: {}\n",
        fell_back(record),
        harness_session(record),
        worktree_lines(record, worktree),
        logs.display()
    )
}

/// Every route the run left behind and why, one line each, and how long it
/// waited for capacity. Where it went is the run's own line.
fn fell_back(record: &RunRecord) -> String {
    let mut out = String::new();
    for from in &record.fell_back_from {
        let (agent, account) = (&from.agent, &from.account);
        out.push_str(&match &from.why {
            // True whether the run hit the limit there or passed over one
            // brigade already knew of, without spending a call.
            Why::Limited { cause } => format!(
                "[brigade] {agent} on the {account} account is limited: {}\n",
                said(&CauseView::of(cause.clone()))
            ),
            Why::Full => format!(
                "[brigade] {agent} on the {account} account was passed over: the account was running as many runs \
                 as it takes\n"
            ),
            Why::TurnedOff { by, origin } => {
                let turn_off = TurnOff {
                    account: account.to_string(),
                    by: *by,
                    origin: origin.clone(),
                };
                format!(
                    "[brigade] {agent} on the {account} account was passed over: it's turned off by {}\n",
                    turned_off_by(&[turn_off], None)
                )
            }
        });
    }
    if let Some(waited) = &record.waited {
        let took = match waited.secs {
            0..120 => format!("{}s", waited.secs),
            secs => format!("{} min", secs / 60),
        };
        let on = match &waited.on {
            WaitedOn::Slot => "for a free slot".to_string(),
            WaitedOn::LimitReset => "for a usage limit to reset".to_string(),
            WaitedOn::Probe { run } => format!("for run {run} to try a usage limit"),
        };
        out.push_str(&format!("[brigade] it waited {took} {on} before it ran\n"));
    }
    out
}

pub fn cancelled(record: &RunRecord, reason: &CancelReason, logs: &Path, worktree: Option<&WorktreeReport>) -> String {
    let how = match reason {
        CancelReason::User => "with `brigade cancel`".to_string(),
        CancelReason::Interrupted { signal: libc::SIGINT } => "because brigade was interrupted (SIGINT)".to_string(),
        CancelReason::Interrupted { signal: libc::SIGHUP } => "because its terminal closed (SIGHUP)".to_string(),
        CancelReason::Interrupted { signal: libc::SIGTERM } => "because brigade was told to stop (SIGTERM)".to_string(),
        CancelReason::Interrupted { signal } => format!("because brigade got {}", signal_name(*signal)),
        CancelReason::LeaseLapsed { secs } => format!("because nobody waited on it for {secs}s"),
        CancelReason::WorkerSignal { signal } => format!("because brigade's worker got {}", signal_name(*signal)),
        CancelReason::TurnedOff { routes } => {
            let mut by: Vec<TurnOff> = Vec::new();
            for route in routes {
                if !by.contains(&route.by) {
                    by.push(route.by.clone());
                }
            }
            let routes: Vec<String> = routes
                .iter()
                .map(|route| format!("{} on the {} account", route.agent, route.by.account))
                .collect();
            let routes: Vec<&str> = routes.iter().map(String::as_str).collect();
            format!(
                "because the roster turned off {}, all it could run on, by {}",
                listing(&routes, "and"),
                turned_off_by(&by, None)
            )
        }
    };
    format!(
        "{}[brigade] run {} was cancelled {how}\n{}{}[brigade] logs: {}\n",
        fell_back(record),
        record.id,
        harness_session(record),
        worktree_lines(record, worktree),
        logs.display()
    )
}

/// Where a run's changes ended up, so an orchestrator relaying only the text
/// still knows what to merge or clean up.
fn worktree_lines(record: &RunRecord, report: Option<&WorktreeReport>) -> String {
    let Some(worktree) = &record.worktree else {
        return String::new();
    };
    let (path, branch) = (worktree.path.display(), &worktree.branch);
    let mut out = match report.and_then(|r| r.checkout_changed.as_ref()) {
        Some(change) => format!(
            "[brigade] warning: the user's checkout {} changed during the run: {}. Unless the user did that, the \
             agent worked there instead of in its worktree. Check that checkout before carrying on\n",
            worktree.checkout.display(),
            checkout_change(change),
        ),
        None => String::new(),
    };
    let state = report.map(|r| &r.worktree);
    out.push_str(&match state {
        Some(WorktreeState::Committed { commit }) => {
            format!("[brigade] its changes are committed as {commit} on branch {branch}, in worktree {path}\n")
        }
        Some(WorktreeState::Unchanged) => {
            format!("[brigade] it changed nothing; its worktree {path} is on branch {branch}\n")
        }
        Some(WorktreeState::Uncommitted { error }) => {
            format!("[brigade] its changes are uncommitted in worktree {path} on branch {branch}, because {error}\n")
        }
        Some(WorktreeState::Removed) => {
            format!("[brigade] it left no changes, so its worktree and branch {branch} were removed\n")
        }
        Some(WorktreeState::Kept { missing: true }) => {
            format!(
                "[brigade] its worktree {path} isn't there any more, and brigade didn't remove it; look for anything it \
                 committed on branch {branch}, or one the agent made\n"
            )
        }
        Some(WorktreeState::Kept { missing: false }) | None => {
            format!("[brigade] its worktree {path} on branch {branch} is still there\n")
        }
        Some(WorktreeState::OffBranch(OffBranch {
            commit,
            on_branch,
            reason,
        })) => match reason {
            OffBranchReason::DetachedCommits => format!(
                "[brigade] its changes are committed as {commit} in worktree {path}, but not on branch {branch}: the \
                 agent committed on a detached HEAD, which checking out {branch} would leave on no branch\n"
            ),
            OffBranchReason::UncommittedInTheWay => format!(
                "[brigade] its changes are in worktree {path}, at {commit} on {}, but not on branch {branch}: \
                 checking out {branch} would overwrite what the agent left uncommitted there\n",
                head_of(on_branch)
            ),
        },
    });
    if let Some(AgentBranch {
        name: own,
        made,
        diverged,
    }) = report.and_then(|r| r.agent_branch.as_ref())
    {
        let nothing_there = matches!(state, Some(WorktreeState::Unchanged | WorktreeState::Removed));
        // Only a branch the agent made is one to delete: another may be the user's.
        out.push_str(&match (diverged.as_slice(), made) {
            (commits @ [_, ..], made) => {
                let (did, what) = match made {
                    true => ("made", "what it committed there"),
                    false => ("switched to", "what's on it"),
                };
                let commits: Vec<&str> = commits.iter().map(String::as_str).collect();
                format!(
                    "[brigade] the agent also {did} branch {own}, which went another way; {branch} doesn't have {what} \
                     ({}), so merge or cherry-pick that if it's wanted\n",
                    listing(&commits, "and")
                )
            }
            ([], true) if nothing_there => format!(
                "[brigade] the agent also made branch {own}, with nothing committed on it; delete it if it isn't needed\n"
            ),
            ([], true) => format!(
                "[brigade] the agent also made branch {own}; anything it committed there is on {branch} too, so delete it \
                 once {branch} is merged\n"
            ),
            ([], false) if nothing_there => {
                format!("[brigade] the agent also switched to branch {own}, and committed nothing there\n")
            }
            ([], false) => format!(
                "[brigade] the agent also switched to branch {own}; anything it committed there is on {branch} too\n"
            ),
        });
    }
    if worktree.left_out_uncommitted && state != Some(&WorktreeState::Removed) {
        out.push_str(&format!(
            "[brigade] note: the worktree started from HEAD, so uncommitted changes in {} aren't in it\n",
            worktree.checkout.display()
        ));
    }
    out
}

/// What a checkout's HEAD is on: a branch, or None for a detached HEAD.
fn head_of(branch: &Option<String>) -> String {
    match branch {
        Some(branch) => format!("branch {branch}"),
        None => "a detached HEAD".to_string(),
    }
}

fn checkout_change(change: &CheckoutChange) -> String {
    match change {
        CheckoutChange::Branch { was, now } => format!("it's on {} now, not {}", head_of(now), head_of(was)),
        CheckoutChange::Head { was, now } => format!("its HEAD moved from {} to {}", short_sha(was), short_sha(now)),
    }
}

fn effort_label(effort: Option<&str>) -> String {
    match effort {
        Some(effort) => format!("effort {effort}"),
        None => "the harness's default effort".to_string(),
    }
}

/// `hold` is what the run will wait on; None when it runs, or ends, at once.
/// The run id stays the fourth word, where scripts read it.
pub fn started(record: &RunRecord, hold: Option<&Hold>) -> String {
    let place = match &record.worktree {
        Some(worktree) => format!(
            ", in worktree {} on branch {}",
            worktree.path.display(),
            worktree.branch
        ),
        None => String::new(),
    };
    let waiting = match hold {
        Some(hold) => format!("; it is waiting {}", what_holds(Some(hold))),
        None => String::new(),
    };
    format!(
        "[brigade] started run {id} ({} in {}{place}){waiting}. Wait for it with: brigade wait {id} --timeout \
         {WAIT_SLICE_SECS}\n",
        record.route().agent,
        record.route().harness.product(),
        id = record.id,
    )
}

/// `waited` is how long this waiter waited. The hint always offers the
/// standard slice, which fits a host's shell-call timeout.
pub fn still_running(record: &RunRecord, waited: u64) -> String {
    format!(
        "[brigade] run {id} is still running; this wait gave up after {waited}s. Wait again with: brigade wait {id} \
         --timeout {WAIT_SLICE_SECS}\n",
        id = record.id,
    )
}

pub fn already_finished(record: &RunRecord) -> String {
    format!(
        "[brigade] run {} had already finished, so there was nothing to cancel\n",
        record.id
    )
}

/// For a cancel whose worker is alive but hasn't stopped within the grace
/// period, such as one still tidying a large worktree.
pub fn still_stopping(record: &RunRecord) -> String {
    format!(
        "[brigade] run {id} is still stopping: its worker has the cancel and is tidying up. See how it ended with: \
         brigade wait {id} --timeout {WAIT_SLICE_SECS}\n",
        id = record.id,
    )
}

/// `hold` is what the run waits on; None when a route has just freed up.
pub fn still_waiting(record: &RunRecord, hold: Option<&Hold>, waited: u64) -> String {
    format!(
        "[brigade] run {id} is still waiting {}; this wait gave up after {waited}s. Wait again with: brigade wait \
         {id} --timeout {WAIT_SLICE_SECS}\n",
        what_holds(hold),
        id = record.id,
    )
}

/// What a foreground run says while something holds it, so whoever started
/// it knows it hasn't hung. None when nothing does.
pub fn waiting(record: &RunRecord, hold: Option<&Hold>) -> Option<String> {
    hold.map(|hold| format!("[brigade] run {} is waiting {}\n", record.id, what_holds(Some(hold))))
}

/// What a waiting run waits for, by the scope of what holds it: "for the agy
/// account, ...", or "for gemini-4-neon on the agy account, ..." when the
/// limit is on that model alone.
fn what_holds(hold: Option<&Hold>) -> String {
    let Some(hold) = hold else {
        return "for a slot".to_string();
    };
    let account = &hold.route.account;
    match &hold.held {
        Held::Full { max_runs } => {
            format!("for the {account} account, which is already running as many as it takes ({max_runs})")
        }
        Held::TurnedOff(turn_off) => format!(
            "for {} on the {account} account, which is turned off by {}, so brigade is cancelling it",
            hold.route.agent,
            turned_off_by(std::slice::from_ref(turn_off), None)
        ),
        Held::Limited(limit) => {
            let on = limited_on(&limit.scope, account);
            match &limit.lifts {
                Lifts::Probe(probe) => format!("for {on}, which is probing while run {probe} tries its limit"),
                Lifts::Until(until) => format!("for {on}, which is limited until {}", local_time(*until)),
                Lifts::RetryAt(retry) => format!(
                    "for {on}, which is limited, and brigade tries it again after {}",
                    local_time(*retry)
                ),
            }
        }
    }
}

/// What a limit covers, as replies name it.
fn limited_on(scope: &Scope, account: &AccountName) -> String {
    match scope {
        Scope::Model(model) => format!("{model} on the {account} account"),
        Scope::Account => format!("the {account} account"),
    }
}

pub fn lost(record: &RunRecord, logs: &Path) -> String {
    format!(
        "[brigade] run {} stopped without a result; its worker process is gone\n{}[brigade] logs: {}\n",
        record.id,
        worktree_lines(record, None),
        logs.display(),
    )
}

/// One line per agent (its class, what it is, what it's best for, its score,
/// its fallback), then one per route: the account, product and model it runs on
/// there, and whether it would take a run now.
pub fn agents(agents: &[AgentView], now: u64) -> String {
    let mut sources: Vec<&BenchmarkSourceView> = Vec::new();
    for benchmark in agents.iter().filter_map(|a| a.benchmark.as_ref()) {
        if !sources.iter().any(|s| s.key == benchmark.source.key) {
            sources.push(&benchmark.source);
        }
    }
    let mut out = String::new();
    for source in &sources {
        out.push_str(&format!(
            "Scores ({}): {} ({}), read {}.\n",
            source.key, source.name, source.url, source.read
        ));
    }
    if !sources.is_empty() {
        out.push('\n');
    }
    for agent in agents {
        let best_for = agent
            .best_for
            .as_deref()
            .map(|b| format!(" Best for {b}."))
            .unwrap_or_default();
        let class = agent.class.map(|class| format!(" ({class})")).unwrap_or_default();
        let score = agent.benchmark.as_ref().map(score).unwrap_or_default();
        let fallback = match &agent.fallback {
            Some(fallback) => format!(" Falls back to {fallback} on a usage limit."),
            None => String::new(),
        };
        // A roster may end a description with its own punctuation or leave it off.
        let stop = if agent.description.ends_with(['.', '?', '!']) {
            ""
        } else {
            "."
        };
        out.push_str(&format!(
            "{}{class}: {}{stop}{best_for}{score}{fallback}{}\n",
            agent.name,
            agent.description,
            agent
                .refused
                .as_ref()
                .map(|why| refused(agent, why))
                .unwrap_or_default()
        ));
        for route in &agent.routes {
            out.push_str(&format!("  {}\n", route_line(route, now)));
        }
    }
    out
}

/// Why a run that names only the agent is refused, and the option that runs
/// without the route that needs the variable. An agent's only route says what
/// it needs on its own line, and that is all there is to say.
fn refused(agent: &AgentView, refused: &RefusedView) -> String {
    let RefusedView {
        agent: needs_it,
        account,
        needs,
        route,
    } = refused;
    let runs_without = |option: String| format!(": {option} runs without it");
    let (whose, without) = match route {
        RefusedRouteView::First if agent.routes.len() == 1 => return String::new(),
        RefusedRouteView::First => ("its route", String::new()),
        RefusedRouteView::Later { first_account } => (
            "its route",
            runs_without(RunOption::Account.given_for(first_account, Reader::CommandLine)),
        ),
        RefusedRouteView::Fallback => (
            needs_it.as_str(),
            runs_without(RunOption::NoFallback.named_for(Reader::CommandLine)),
        ),
    };
    format!(" A run is refused while {whose} on the {account} account {needs}{without}.")
}

fn route_line(route: &RouteView, now: u64) -> String {
    let source = match route.source {
        SourceView::BuiltIn => "",
        SourceView::User => ", from your roster",
    };
    let serves = match route.serving.as_slice() {
        [] => String::new(),
        ids => format!(", serving {}", ids.join(", ")),
    };
    let slots = match route.max_runs {
        Some(max) => format!(", {} of {max} runs going", route.running),
        None => String::new(),
    };
    let state = match &route.state {
        RouteStateView::Free => format!("free{slots}"),
        RouteStateView::Full => format!("full{slots}"),
        RouteStateView::UnsetVar { var: _, needs } => format!("{needs}{slots}"),
        // The harness's message runs to the end of what it says, so the
        // slots come before it.
        RouteStateView::Held(held) => format!(
            "{}{slots}: {}",
            held_until(&held.limit().lifts),
            said(&held.limit().cause)
        ),
    };
    let quotas = match route.quotas_read_at {
        Some(read_at) if !route.quotas.is_empty() => {
            // Quota names have commas of their own.
            let used: Vec<String> = route.quotas.iter().map(quota_used).collect();
            format!("; {} ({})", used.join("; "), read(now, read_at))
        }
        _ => String::new(),
    };
    format!(
        "{} account: {} ({}, {}{source}{serves}): {state}{quotas}",
        route.account,
        route.product,
        route.model,
        effort_label(route.effort),
    )
}

fn score(benchmark: &BenchmarkView) -> String {
    let effort = benchmark.effort.map(|e| format!(" at effort {e}")).unwrap_or_default();
    let per_task = match (benchmark.cost_per_task, benchmark.minutes_per_task) {
        (Some(cost), Some(minutes)) => format!(", ${cost:.2} and {minutes:.0} min a task"),
        (Some(cost), None) => format!(", ${cost:.2} a task"),
        (None, Some(minutes)) => format!(", {minutes:.0} min a task"),
        (None, None) => String::new(),
    };
    format!(
        " Scores {} ({}){effort}{per_task}.",
        benchmark.intelligence, benchmark.source.key
    )
}

pub fn capacity(accounts: &[AccountView], now: u64) -> String {
    let mut out = String::new();
    for account in accounts {
        let slots = match account.max_runs {
            Some(max) => format!("{} of {max} runs going", account.running),
            None => format!("{} running", account.running),
        };
        let state = match &account.state {
            AccountStateView::Held(held) => held_until(&held.limit().lifts),
            AccountStateView::EveryModelLimited => "every model limited".to_string(),
            AccountStateView::EveryAgentUnsetVar => {
                "every agent needs a variable that isn't set or is blank".to_string()
            }
            AccountStateView::NoAgents => "no agents".to_string(),
            AccountStateView::TurnedOff { file } => {
                let origin = file.clone().map_or(Origin::BuiltIn, Origin::User);
                format!("turned off by {} in {origin}", Switch::Enabled)
            }
            AccountStateView::Full => "full".to_string(),
            AccountStateView::Free => "free".to_string(),
        };
        let names: Vec<&str> = account.agents.iter().map(|a| a.name.as_str()).collect();
        let agents = match names.as_slice() {
            [] => String::new(),
            names => format!(" ({})", names.join(", ")),
        };
        out.push_str(&format!("{}{agents}: {state}, {slots}", account.account));
        if !account.serving.is_empty() {
            out.push_str(&format!(", serving {}", account.serving.join(", ")));
        }
        if account.waiting > 0 {
            out.push_str(&format!(", {} waiting", account.waiting));
        }
        out.push('\n');
        if let AccountStateView::Held(held) = &account.state {
            out.push_str(&format!("  {}\n", said(&held.limit().cause)));
        }
        for agent in &account.agents {
            let held = match &agent.state {
                RouteStateView::UnsetVar { var: _, needs } => needs.clone(),
                // A limit on the whole account is the account's to show.
                RouteStateView::Held(held) if held.limit().model.is_some() => held_by(held.limit()),
                RouteStateView::Free | RouteStateView::Full | RouteStateView::Held(_) => continue,
            };
            out.push_str(&format!("  {} ({}): {held}\n", agent.name, agent.model));
        }
        for held in &account.other_limits {
            let limit = held.limit();
            if let Some(model) = &limit.model {
                out.push_str(&format!(
                    "  {model} (no agent on this account uses it): {}\n",
                    held_by(limit)
                ));
            }
        }
        if let Some(usage) = &account.usage {
            out.push_str(&format!("  {}\n", usage_line(usage, now)));
        }
        if let Some(read_at) = account.quotas_read_at {
            for quota in &account.quotas {
                let resets = quota
                    .resets_at
                    .map(|r| format!(", resets {}", local_time(r)))
                    .unwrap_or_default();
                out.push_str(&format!("  {}{resets} ({})\n", quota_used(quota), read(now, read_at)));
            }
        }
    }
    out
}

/// What a limit in effect says for itself: the harness's own words, or which
/// quota is used up.
fn said(cause: &CauseView) -> String {
    match cause {
        CauseView::Message(message) => message.clone(),
        CauseView::Quota(quota) => format!("{} is used up", quota_label(&quota.name, quota.window.as_ref())),
    }
}

/// How much of a quota is gone: "codex, 5-hour: 40% used".
fn quota_used(quota: &QuotaView) -> String {
    format!(
        "{}: {}",
        quota_label(&quota.name, quota.window.as_ref()),
        percent_used(quota.used)
    )
}

/// What people call a quota: "codex, 5-hour", "Gemini Models, weekly".
fn quota_label(name: &str, window: Option<&WindowView>) -> String {
    match window.map(window_label) {
        Some(window) => format!("{name}, {window}"),
        None => name.to_string(),
    }
}

/// What people call a window: "5-hour", "weekly", or the harness's own word
/// when it doesn't say how long the window is.
fn window_label(window: &WindowView) -> String {
    let minutes = match window {
        WindowView::Minutes(minutes) => *minutes,
        WindowView::Named(word) => match hours(word) {
            Some(hours) => hours.saturating_mul(60),
            None => return word.clone(),
        },
    };
    match minutes {
        WEEK_MINS => "weekly".to_string(),
        whole if whole % 60 == 0 => format!("{}-hour", whole / 60),
        minutes => format!("{minutes}-minute"),
    }
}

/// The length of a window a harness names by its hours, as agy's "5h" is.
fn hours(word: &str) -> Option<u64> {
    word.strip_suffix('h')?.parse().ok()
}

/// The account's latest usage report: "weekly window: 82% used, resets ...".
fn usage_line(usage: &UsageView, now: u64) -> String {
    let window = usage.window.as_ref().map_or_else(
        || "usage".to_string(),
        |window| format!("{} window", window_label(window)),
    );
    let used = match (usage.utilization, &usage.status) {
        (Some(used), _) => percent_used(used),
        (None, UsageStatusView::Allowed) => "within its limit".to_string(),
        (None, UsageStatusView::AllowedWarning) => "close to its limit".to_string(),
        (None, UsageStatusView::Rejected) => "used up".to_string(),
        (None, UsageStatusView::Other(status)) => status.clone(),
    };
    let resets = usage
        .resets_at
        .map(|r| format!(", resets {}", local_time(r)))
        .unwrap_or_default();
    format!("{window}: {used}{resets} ({})", read(now, usage.at))
}

/// How long ago brigade got a quota or usage reading from its harness.
fn read(now: u64, at: u64) -> String {
    format!("read {}", age(now.saturating_sub(at)))
}

/// A limit on one model, by when it lifts and what it says for itself.
fn held_by(limit: &LimitView) -> String {
    format!("{}: {}", held_until(&limit.lifts), said(&limit.cause))
}

/// A limit holding a route or an account back, by when it lifts.
fn held_until(lifts: &LiftsView) -> String {
    match lifts {
        LiftsView::Until(until) => format!("limited until {}", local_time(*until)),
        LiftsView::RetryAt(retry) => format!("limited, tries again after {}", local_time(*retry)),
        LiftsView::Probe(probe) => format!("probing, run {probe} is trying it now"),
    }
}

/// What `capacity --clear` did.
pub fn cleared(account: &str, cleared: &Cleared) -> String {
    let forgot = match cleared {
        Cleared::Forgot(forgot) => forgot,
        Cleared::Replaced(Unreadable { file, error, .. }) => {
            return format!(
                "replaced the {account} account's state in {}, which brigade couldn't read ({error}), so every limit \
                 and quota it held is forgotten\n",
                file.display()
            );
        }
    };
    let counted = |n: usize, what: &str| match n {
        0 => None,
        1 => Some(format!("1 {what}")),
        n => Some(format!("{n} {what}s")),
    };
    let forgot: Vec<String> = [
        counted(forgot.limits, "limit"),
        counted(forgot.quotas, "used-up quota"),
        forgot.used_up_window.then(|| "the used-up usage window".to_string()),
    ]
    .into_iter()
    .flatten()
    .collect();
    if forgot.is_empty() {
        return format!("the {account} account had no limit or used-up quota to forget\n");
    }
    let forgot: Vec<&str> = forgot.iter().map(String::as_str).collect();
    format!("forgot {} on the {account} account\n", listing(&forgot, "and"))
}

/// What `runs --prune` did.
pub fn pruned(deleted: usize) -> String {
    let runs = if deleted == 1 { "run" } else { "runs" };
    format!("deleted {deleted} finished {runs}\n")
}

/// What `install-agents` did with one file.
pub fn installed(change: &Change) -> String {
    match change {
        Change::Wrote(path) => format!("wrote {}\n", path.display()),
        Change::Removed(path) => format!("removed {}\n", path.display()),
        Change::NotOurs(path) => format!("left {} alone: brigade didn't write it\n", path.display()),
    }
}

pub fn installs_up_to_date() -> &'static str {
    "the subagents for your roster's agents are up to date\n"
}

/// `turned_off` is whether the roster has agents of its own and turns them
/// all off, rather than having none.
pub fn none_to_install(turned_off: bool) -> &'static str {
    if turned_off {
        "your roster's own agents are all turned off, so there are no subagents to install\n"
    } else {
        "your roster has no agents of its own, so there are no subagents to install\n"
    }
}

/// `state` is the filter the listing was asked for, named when it found nothing.
pub fn runs(rows: &[RunRow], state: Option<RunStatus>, now: u64) -> String {
    if rows.is_empty() {
        return match state {
            Some(state) => format!("no {state} runs\n"),
            None => "no runs\n".to_string(),
        };
    }
    let header = ["RUN", "AGENT", "ACCOUNT", "STATE", "STARTED"].map(String::from);
    let table: Vec<[String; 5]> = std::iter::once(header)
        .chain(rows.iter().map(|row| {
            [
                row.id.to_string(),
                row.agent.to_string(),
                row.account.to_string(),
                row.state.to_string(),
                age(now.saturating_sub(row.started_at)),
            ]
        }))
        .collect();
    let widths: Vec<usize> = (0..5)
        .map(|column| {
            table
                .iter()
                .filter_map(|line| line.get(column))
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for line in &table {
        let cells: Vec<String> = line
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
}

fn age(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s ago"),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AccountStateView, AccountView, AgentView, BenchmarkSourceView, BenchmarkView, CauseView, Cleared, Lifts,
        QuotaView, RouteStateView, RouteView, Scope, SourceView, Unreadable, UsageStatusView, UsageView, WindowView,
        age, agents, capacity, cleared, listing, percent_used, quota_label, quota_used, route_line, said, shell_quote,
        usage_line,
    };
    use crate::testing::{named, settings};
    use crate::views::capacity::{AccountAgentView, LimitHold, UsedUpView, agents_report};
    use crate::wording::Reader;
    use brigade_backend::accounts;
    use brigade_backend::roster_file;
    use brigade_domain::limits::{Cause, Forgot, LimitInEffect};
    use brigade_domain::run_id::RunId;
    use brigade_domain::vars::Env;

    fn route(state: RouteStateView) -> RouteView {
        RouteView {
            account: "lab".into(),
            harness: "claude".into(),
            product: "Claude Code".into(),
            model: "example-model-30b".into(),
            effort: None,
            efforts: Vec::new(),
            source: SourceView::BuiltIn,
            state,
            running: 0,
            max_runs: None,
            quotas: Vec::new(),
            quotas_read_at: None,
            serving: Vec::new(),
        }
    }

    fn account(state: AccountStateView) -> AccountView {
        AccountView {
            account: "lab".into(),
            agents: Vec::new(),
            max_runs: None,
            running: 0,
            waiting: 0,
            state,
            other_limits: Vec::new(),
            usage: None,
            quotas: Vec::new(),
            quotas_read_at: None,
            serving: Vec::new(),
        }
    }

    fn quota(name: &str, window: WindowView, used: f64) -> QuotaView {
        QuotaView {
            name: name.into(),
            window: Some(window),
            used,
            resets_at: None,
            models: None,
        }
    }

    fn held(model: &str) -> LimitHold {
        LimitHold::of(LimitInEffect {
            scope: Scope::Model(model.into()),
            since: 0,
            cause: Cause::Message("out of usage.".into()),
            lifts: Lifts::Probe(RunId::parse("reader-000001").unwrap()),
        })
    }

    #[test]
    fn an_agents_description_ends_in_its_own_punctuation_or_one_period() {
        let line = |description: &str, best_for: Option<&str>| {
            let agent = AgentView {
                name: "reader".into(),
                description: description.into(),
                best_for: best_for.map(String::from),
                class: None,
                benchmark: None,
                served_model: None,
                fallback: None,
                free: false,
                refused: None,
                routes: Vec::new(),
            };
            agents(&[agent], 0)
        };
        assert_eq!(
            line("A test agent", Some("reading")),
            "reader: A test agent. Best for reading.\n"
        );
        assert_eq!(
            line("A test agent.", Some("reading")),
            "reader: A test agent. Best for reading.\n",
            "a description that ends in a period gets no second one"
        );
        assert_eq!(line("A test agent", None), "reader: A test agent.\n");
        assert_eq!(line("A test agent.", None), "reader: A test agent.\n");
        assert_eq!(line("Is it a test agent?", None), "reader: Is it a test agent?\n");
        assert_eq!(
            line("A test agent!", Some("reading")),
            "reader: A test agent! Best for reading.\n"
        );
    }

    #[test]
    fn a_usage_report_reads_its_window_as_quotas_do_and_its_status_in_words() {
        let usage = UsageView {
            at: 0,
            status: UsageStatusView::Rejected,
            window: Some(WindowView::Minutes(300)),
            utilization: None,
            resets_at: None,
        };
        assert_eq!(usage_line(&usage, 120), "5-hour window: used up (read 2m ago)");
        let weekly = UsageView {
            status: UsageStatusView::AllowedWarning,
            window: Some(WindowView::Minutes(10_080)),
            utilization: Some(0.82),
            ..usage
        };
        assert_eq!(usage_line(&weekly, 120), "weekly window: 82% used (read 2m ago)");
    }

    #[test]
    fn an_age_reads_the_same_in_every_listing() {
        const TWO_DAYS: u64 = 2 * 24 * 60 * 60;
        let usage = UsageView {
            at: 0,
            status: UsageStatusView::Allowed,
            window: Some(WindowView::Minutes(300)),
            utilization: Some(0.5),
            resets_at: None,
        };
        assert_eq!(usage_line(&usage, TWO_DAYS), "5-hour window: 50% used (read 2d ago)");

        let read = AccountView {
            quotas: vec![quota("codex", WindowView::Minutes(300), 0.4)],
            quotas_read_at: Some(0),
            ..account(AccountStateView::Free)
        };
        assert_eq!(
            capacity(&[read], TWO_DAYS),
            "lab: free, 0 running\n  codex, 5-hour: 40% used (read 2d ago)\n"
        );

        let on_route = RouteView {
            quotas: vec![quota("codex", WindowView::Minutes(300), 0.4)],
            quotas_read_at: Some(0),
            ..route(RouteStateView::Free)
        };
        assert!(
            route_line(&on_route, TWO_DAYS).ends_with("(read 2d ago)"),
            "{}",
            route_line(&on_route, TWO_DAYS)
        );

        assert_eq!(age(TWO_DAYS), "2d ago", "as a run's start time reads in `runs`");
    }

    #[test]
    fn a_route_lines_quotas_are_set_apart_from_the_commas_in_their_names() {
        let line = route_line(
            &RouteView {
                quotas: vec![
                    quota("codex", WindowView::Minutes(300), 1.0),
                    quota("codex", WindowView::Minutes(10_080), 0.4),
                ],
                quotas_read_at: Some(0),
                max_runs: Some(1),
                state: RouteStateView::Held(held("example-model-30b")),
                ..route(RouteStateView::Free)
            },
            0,
        );
        assert_eq!(
            line,
            "lab account: Claude Code (example-model-30b, the harness's default effort): probing, run \
             reader-000001 is trying it now, 0 of 1 runs going: out of usage.; codex, 5-hour: 100% used; codex, \
             weekly: 40% used (read 0s ago)",
            "the slots come before the harness's message, which may end its own sentence"
        );
    }

    #[test]
    fn a_users_route_says_its_from_their_roster_not_where_the_file_is() {
        let users = RouteView {
            source: SourceView::User,
            ..route(RouteStateView::Free)
        };
        assert_eq!(
            route_line(&users, 0),
            "lab account: Claude Code (example-model-30b, the harness's default effort, from your roster): free"
        );
    }

    #[test]
    fn a_route_that_needs_an_unset_variable_says_which() {
        let unset = || RouteStateView::UnsetVar {
            var: "LAB_MODEL".into(),
            needs: "needs $LAB_MODEL, which isn't set".into(),
        };
        assert_eq!(
            route_line(&route(unset()), 0),
            "lab account: Claude Code (example-model-30b, the harness's default effort): needs $LAB_MODEL, which \
             isn't set"
        );
        let listed = AccountView {
            agents: vec![AccountAgentView {
                name: "reader".into(),
                model: "$LAB_MODEL".into(),
                state: unset(),
            }],
            ..account(AccountStateView::EveryAgentUnsetVar)
        };
        assert_eq!(
            capacity(&[listed], 0),
            "lab (reader): every agent needs a variable that isn't set or is blank, 0 running\n  reader ($LAB_MODEL): needs \
             $LAB_MODEL, which isn't set\n"
        );
    }

    #[test]
    fn a_limit_on_a_model_no_agent_uses_has_a_line_under_its_account() {
        let listed = AccountView {
            other_limits: vec![held("example-model-70b")],
            ..account(AccountStateView::Free)
        };
        assert_eq!(
            capacity(&[listed], 0),
            "lab: free, 0 running\n  example-model-70b (no agent on this account uses it): probing, run reader-000001 \
             is trying it now: out of usage.\n"
        );
    }

    /// The first agent's line, with `$LAB_MODEL` as `lab_model` has it and a
    /// usage limit on the spare account.
    fn first_agents_line(roster: &str, lab_model: Option<&str>) -> String {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = settings(dir.path());
        settings.env = Env::from_pairs(lab_model.map(|model| ("LAB_MODEL", model)));
        accounts::update(&settings, &named("spare"), |state| {
            state.record_limit(&Scope::Account, "out of usage", Some(9_000), 1_000);
        })
        .saved()
        .unwrap();
        let roster = roster_file::from_toml(roster, None).unwrap();
        let report = agents_report(&settings, &roster, Vec::new(), Reader::CommandLine).unwrap();
        agents(&report.agents, 1_000).lines().next().unwrap().to_string()
    }

    /// An account that offers `agent` on `model`.
    fn offers(account: &str, agent: &str, model: &str) -> String {
        format!(
            "[[account]]\nname = \"{account}\"\nharness = \"claude\"\n[[account.agent]]\nname = \"{agent}\"\n\
             model = \"{model}\"\ndescription = \"A test agent\"\n"
        )
    }

    #[test]
    fn an_agent_whose_fallback_needs_an_unset_variable_says_why_a_run_is_refused() {
        let roster = [
            offers("home", "reader", "example-model-30b"),
            offers("spare", "writer", "example-model-70b"),
            offers("lab", "writer", "$LAB_MODEL"),
            "[fallbacks]\nreader = \"writer\"\n".into(),
        ]
        .concat();
        assert_eq!(
            first_agents_line(&roster, None),
            "reader: A test agent. Falls back to writer on a usage limit. A run is refused while writer on the lab \
             account needs $LAB_MODEL, which isn't set: --no-fallback runs without it."
        );
        assert_eq!(
            first_agents_line(&roster, Some("example-model-9b")),
            "reader: A test agent. Falls back to writer on a usage limit.",
            "a limit on writer refuses nothing"
        );
    }

    #[test]
    fn an_agent_whose_own_route_needs_an_unset_variable_says_why_a_run_is_refused() {
        let on_spare = || offers("spare", "reader", "example-model-30b");
        let on_lab = || offers("lab", "reader", "$LAB_MODEL");
        let spare_first = [on_spare(), on_lab()].concat();
        assert_eq!(
            first_agents_line(&spare_first, None),
            "reader: A test agent. A run is refused while its route on the lab account needs $LAB_MODEL, which \
             isn't set: --account spare runs without it."
        );
        assert_eq!(
            first_agents_line(&[on_lab(), on_spare()].concat(), None),
            "reader: A test agent. A run is refused while its route on the lab account needs $LAB_MODEL, which \
             isn't set.",
            "a run tries its first route first, so pinning that account leaves nothing out"
        );
        assert_eq!(
            first_agents_line(&spare_first, Some("example-model-9b")),
            "reader: A test agent.",
            "a limit on its first route refuses nothing"
        );
        assert_eq!(
            first_agents_line(&on_lab(), None),
            "reader: A test agent.",
            "its one route line already says what it needs"
        );
    }

    #[test]
    fn a_benchmark_source_is_named_as_the_roster_writes_it() {
        let agent = AgentView {
            name: "reader".into(),
            description: "A test agent".into(),
            best_for: None,
            class: None,
            benchmark: Some(BenchmarkView {
                source: BenchmarkSourceView {
                    key: "mine".into(),
                    name: "My own runs of the index's tasks".into(),
                    url: "https://example.com/evals".into(),
                    read: "2026-11-20".into(),
                },
                intelligence: 30.0,
                cost_per_task: None,
                minutes_per_task: None,
                effort: None,
            }),
            served_model: None,
            fallback: None,
            free: true,
            refused: None,
            routes: Vec::new(),
        };
        assert_eq!(
            agents(&[agent], 0),
            "Scores (mine): My own runs of the index's tasks (https://example.com/evals), read 2026-11-20.\n\n\
             reader: A test agent. Scores 30 (mine).\n"
        );
    }

    #[test]
    fn only_a_used_up_window_reads_as_100_percent_used() {
        assert_eq!(
            percent_used(0.996),
            "99% used",
            "it still has room, and its route is free"
        );
        assert_eq!(percent_used(1.0), "100% used");
        assert_eq!(
            percent_used(0.29),
            "29% used",
            "below that it reads to the nearest percent"
        );
        assert_eq!(percent_used(0.826), "83% used");

        let nearly = quota("codex", WindowView::Minutes(300), 0.996);
        assert_eq!(quota_used(&nearly), "codex, 5-hour: 99% used");
        let usage = UsageView {
            at: 0,
            status: UsageStatusView::AllowedWarning,
            window: Some(WindowView::Minutes(300)),
            utilization: Some(0.996),
            resets_at: None,
        };
        assert_eq!(usage_line(&usage, 0), "5-hour window: 99% used (read 0s ago)");
    }

    #[test]
    fn a_window_reads_by_its_length_whichever_way_the_harness_gave_it() {
        assert_eq!(quota_label("codex", Some(&WindowView::Minutes(300))), "codex, 5-hour");
        assert_eq!(
            quota_label("codex", Some(&WindowView::Minutes(10_080))),
            "codex, weekly"
        );
        assert_eq!(quota_label("codex", Some(&WindowView::Minutes(90))), "codex, 90-minute");
        assert_eq!(
            quota_label("Gemini Models", Some(&WindowView::Named("5h".into()))),
            "Gemini Models, 5-hour",
            "agy's word for the window Codex gives as 300 minutes"
        );
        assert_eq!(
            quota_label("Gemini Models", Some(&WindowView::Named("weekly".into()))),
            "Gemini Models, weekly"
        );
        assert_eq!(
            quota_label("Opus", Some(&WindowView::Named("seven_day_opus".into()))),
            "Opus, seven_day_opus",
            "a word that gives no length stays the harness's own"
        );
        assert_eq!(
            quota_label("Current week (all models)", None),
            "Current week (all models)"
        );
    }

    #[test]
    fn a_limit_from_a_quota_reads_as_that_quota_being_used_up() {
        let quota = CauseView::Quota(UsedUpView {
            name: "codex".into(),
            window: Some(WindowView::Minutes(300)),
        });
        assert_eq!(said(&quota), "codex, 5-hour is used up");
        assert_eq!(said(&CauseView::Message("credits too low".into())), "credits too low");
    }

    #[test]
    fn clear_counts_what_it_forgot() {
        let forgot = |limits, quotas, used_up_window| {
            let forgot = Forgot {
                limits,
                quotas,
                used_up_window,
            };
            cleared("agy", &Cleared::Forgot(forgot))
        };
        assert_eq!(
            forgot(2, 1, false),
            "forgot 2 limits and 1 used-up quota on the agy account\n"
        );
        assert_eq!(forgot(0, 3, false), "forgot 3 used-up quotas on the agy account\n");
        assert_eq!(
            forgot(1, 0, true),
            "forgot 1 limit and the used-up usage window on the agy account\n"
        );
        assert_eq!(
            forgot(0, 0, false),
            "the agy account had no limit or used-up quota to forget\n"
        );
    }

    #[test]
    fn clear_says_when_it_replaced_state_it_couldnt_read() {
        let replaced = Cleared::Replaced(Unreadable {
            account: named("agy"),
            file: "/state/accounts/agy.json".into(),
            error: "missing field `message`".into(),
        });
        assert_eq!(
            cleared("agy", &replaced),
            "replaced the agy account's state in /state/accounts/agy.json, which brigade couldn't read (missing \
             field `message`), so every limit and quota it held is forgotten\n"
        );
    }

    /// The `[brigade]` lines a run's reply ends with.
    mod replies {
        use crate::report::{cancelled, done, failed, limited, started, still_running, still_waiting, waiting};
        use crate::testing;
        use brigade_backend::runs::{CancelReason, Limited, Outcome, RunRecord, State};
        use brigade_backend::slots::Hold;
        use brigade_domain::limits::{Cause, Lifts, LimitInEffect, Scope};
        use brigade_domain::routing::Held;
        use brigade_domain::run_id::RunId;
        use serde_json::json;
        use std::path::Path;

        fn limit(scope: Scope, lifts: Lifts) -> LimitInEffect {
            LimitInEffect {
                scope,
                since: 0,
                cause: Cause::Message("out of credits".into()),
                lifts,
            }
        }

        fn held_by(run: &RunRecord, limit: LimitInEffect) -> Hold {
            Hold {
                route: run.routes[0].clone(),
                model: run.model().to_string(),
                held: Held::Limited(limit),
            }
        }

        #[test]
        fn every_reply_line_names_the_harness_by_its_product() {
            let run = testing::run(json!({
                "id": "poet-00000a",
                "routes": [{
                    "agent": "poet",
                    "account": "studio",
                    "harness": {
                        "name": "muse",
                        "product": "Muse Code",
                        "program": "muse-code",
                        "args": ["exec", "--model", "{model}"],
                        "output": { "format": "text" },
                    },
                    "model": "poet-model",
                    "efforts": [],
                }],
                "harness_session": { "route": 0, "id": "s-1" },
            }));
            let logs = Path::new("/runs/poet-00000a");
            let ended = State::Finished(Outcome::Done {
                session: Some("s-1".into()),
                message: "hi".into(),
            });
            let replies = [
                done(&run, run.follow_up(&ended).as_ref(), "hi", None),
                started(&run, None),
                failed(&run, "it broke", logs, None),
                cancelled(&run, &CancelReason::User, logs, None),
                limited(
                    &run,
                    &Limited::new(true, limit(Scope::Account, Lifts::RetryAt(0))),
                    false,
                    logs,
                    None,
                ),
            ];
            for reply in replies {
                assert!(reply.contains("Muse Code"), "{reply}");
                assert!(!reply.contains("muse"), "names the harness by its name: {reply}");
            }
        }

        #[test]
        fn a_run_waiting_on_one_models_limit_names_the_model() {
            let run = testing::run(json!({}));
            let on_model = held_by(&run, limit(Scope::Model("gemini-4-neon".into()), Lifts::Until(0)));
            let line = still_waiting(&run, Some(&on_model), 1);
            assert!(
                line.contains("is still waiting for gemini-4-neon on the agy account, which is limited until "),
                "{line}"
            );
            let line = waiting(&run, Some(&on_model)).unwrap();
            assert!(
                line.contains("is waiting for gemini-4-neon on the agy account, which is limited until "),
                "{line}"
            );
            let on_account = held_by(&run, limit(Scope::Account, Lifts::Until(0)));
            let line = still_waiting(&run, Some(&on_account), 1);
            assert!(
                line.contains("is still waiting for the agy account, which is limited until "),
                "{line}"
            );
        }

        #[test]
        fn a_run_waiting_on_a_probe_reads_as_probing() {
            let run = testing::run(json!({}));
            let probe = RunId::parse("neon-00000b").unwrap();
            let hold = held_by(&run, limit(Scope::Model("gemini-4-neon".into()), Lifts::Probe(probe)));
            let line = still_waiting(&run, Some(&hold), 1);
            assert!(
                line.contains(
                    "for gemini-4-neon on the agy account, which is probing while run neon-00000b tries its limit;"
                ),
                "{line}"
            );
            assert!(!line.contains("limited"), "{line}");
        }

        #[test]
        fn a_wait_that_gives_up_says_the_time_was_its_own() {
            let run = testing::run(json!({}));
            for line in [still_running(&run, 5), still_waiting(&run, None, 5)] {
                assert!(
                    line.contains("; this wait gave up after 5s. Wait again with: "),
                    "{line}"
                );
            }
        }

        #[test]
        fn the_limited_advice_rules_out_retrying_switching_and_answering_each_by_name() {
            let run = testing::run(json!({}));
            let held = Limited::new(true, limit(Scope::Account, Lifts::Until(0)));
            let reply = limited(&run, &held, false, Path::new("/runs/neon-00000a"), None);
            for rule in [
                "don't retry it",
                "don't switch to another agent",
                "don't answer in its place",
            ] {
                assert!(reply.contains(rule), "{reply}");
            }
        }

        #[test]
        fn a_route_left_for_a_limit_isnt_said_to_have_been_hit() {
            let run = testing::run(json!({
                "id": "opus-00000a",
                "routes": [
                    {
                        "agent": "opus",
                        "account": "claude",
                        "harness": "claude",
                        "model": "example-model",
                        "efforts": [],
                    },
                    testing::neon(),
                ],
                "current": 1,
                "fell_back_from": [{
                    "agent": "opus",
                    "account": "claude",
                    "harness": "claude",
                    "why": "limited",
                    "message": "session limit",
                }],
            }));
            let reply = done(&run, None, "the answer", None);
            assert!(
                reply.contains("[brigade] opus on the claude account is limited: session limit\n"),
                "{reply}"
            );
            assert!(!reply.contains("hit"), "{reply}");
        }
    }

    #[test]
    fn runs_are_listed_in_aligned_columns_under_a_header() {
        use crate::views::run::RunRow;
        use brigade_domain::run_status::RunStatus;
        use std::path::Path;
        let (short, long) = ("neon-0a1b2c", "hydrogen-3d4e5f");
        let row = |id, agent, account, state, started_at| RunRow {
            id,
            agent,
            account,
            state,
            started_at,
            cwd: Path::new("/work"),
            started_in: None,
        };
        let rows = [
            row(short, "neon", "agy", RunStatus::Done.as_str(), 940),
            row(long, "hydrogen", "one-slot-account", RunStatus::Waiting.as_str(), 999),
        ];
        assert_eq!(
            super::runs(&rows, None, 1000),
            format!(
                "RUN              AGENT     ACCOUNT           STATE    STARTED\n\
                 neon-0a1b2c      neon      agy               done     {}\n\
                 hydrogen-3d4e5f  hydrogen  one-slot-account  waiting  {}\n",
                super::age(60),
                super::age(1),
            )
        );
    }

    #[test]
    fn a_listing_with_no_runs_says_so() {
        use brigade_domain::run_status::RunStatus;
        assert_eq!(super::runs(&[], None, 0), "no runs\n");
        assert_eq!(super::runs(&[], Some(RunStatus::Limited), 0), "no limited runs\n");
    }

    #[test]
    fn listing_joins_the_last_word_with_its_own_joiner() {
        assert_eq!(listing(&["claude"], "and"), "claude");
        assert_eq!(listing(&["claude", "agy"], "and"), "claude and agy");
        assert_eq!(
            listing(&["claude", "agy", "claude-work"], "and"),
            "claude, agy and claude-work"
        );
        assert_eq!(listing(&["opus", "fable", "sonnet"], "or"), "opus, fable or sonnet");
    }

    #[test]
    fn shell_quote_leaves_plain_paths_and_quotes_the_rest() {
        assert_eq!(shell_quote("/home/me/work-1"), "/home/me/work-1");
        assert_eq!(shell_quote("/home/me/my project"), "'/home/me/my project'");
        assert_eq!(shell_quote("/tmp/it's"), "'/tmp/it'\\''s'");
        assert_eq!(shell_quote("/tmp/$HOME"), "'/tmp/$HOME'");
    }
}
