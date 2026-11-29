//! What brigade prints. Forwarder agents hand this output back verbatim, so the
//! footer carries everything the orchestrating agent needs to continue a run.

use crate::access::Access;
use crate::accounts::{
    Cause, Cleared, FIVE_HOURS_MINS, Lifts, Scope, Unreadable, Usage, UsageStatus, WEEK_MINS, Window,
};
use crate::capacity::{AccountAvailability, AccountCapacity, AgentView, RouteState, RouteView};
use crate::effort::Effort;
use crate::roster::{Benchmark, BenchmarkSource, Source};
use crate::run_status::RunStatus;
use crate::runs::{CancelReason, Limited, RunRecord, WaitedOn, Why};
use crate::time::local_time;
use crate::views::RunRow;
use crate::worker::{Held, Hold};
use crate::worktree::{CheckoutChange, WorktreeReport, WorktreeState, short_sha};
use std::path::Path;

/// A detached run's wait slice. It stays under the 2 minute default timeout of
/// Claude Code's shell calls, which a forwarder may not raise.
pub const WAIT_SLICE_SECS: u64 = 100;

/// The exit code when the run is still going.
pub const EXIT_STILL_RUNNING: u8 = 3;
/// The exit code of a run that ended on a usage limit, apart from other
/// failures, because retrying it before the limit resets fails the same way.
pub const EXIT_LIMITED: u8 = 4;

pub fn done(record: &RunRecord, session: Option<&str>, message: &str, worktree: Option<&WorktreeReport>) -> String {
    let route = record.route();
    let mut out = format!(
        "{message}\n\n{}[brigade] {} ran in {} on the {} account ({}, {}, {}) as run {}\n",
        fell_back(record),
        route.agent,
        route.harness.product(),
        route.account,
        record.model(),
        effort_label(record.effort()),
        record.access.as_str(),
        record.id,
    );
    if let Some(session) = session {
        // A resumed session keeps whatever this run chose over the roster.
        let mut choices = String::new();
        if record.model() != route.model {
            choices.push_str(&format!(" --model {}", shell_quote(record.model())));
        }
        if let Some(effort) = record.effort().filter(|_| record.effort() != route.effort) {
            choices.push_str(&format!(" --effort {effort}"));
        }
        if record.access == Access::Write {
            choices.push_str(" --write");
        }
        out.push_str(&format!(
            "[brigade] continue it with: brigade run {} --account {} --resume {} --cwd {}{choices}\n",
            shell_quote(&route.agent),
            shell_quote(&route.account),
            shell_quote(session),
            shell_quote(&record.cwd.to_string_lossy()),
        ));
    }
    out.push_str(&worktree_lines(record, worktree));
    out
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
    let route = &record.routes[session.route];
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

/// Words as an English list: "a", "a and b", "a, b and c" with `last` as the
/// final joiner.
pub fn listing(words: &[&str], last: &str) -> String {
    match words {
        [] => String::new(),
        [only] => only.to_string(),
        [rest @ .., final_word] => format!("{} {last} {final_word}", rest.join(", ")),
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
pub fn limited(record: &RunRecord, limited: &Limited, logs: &Path, worktree: Option<&WorktreeReport>) -> String {
    let Limited {
        ran,
        cause,
        scope,
        lifts,
    } = limited;
    let error = said(cause);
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
                said(cause)
            ),
            Why::Full => format!(
                "[brigade] {agent} on the {account} account was passed over: the account was running as many runs \
                 as it takes\n"
            ),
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

fn signal_name(signal: i32) -> String {
    match signal {
        libc::SIGINT => "SIGINT".to_string(),
        libc::SIGHUP => "SIGHUP".to_string(),
        libc::SIGTERM => "SIGTERM".to_string(),
        other => format!("signal {other}"),
    }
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
        Some(WorktreeState::Committed { commit, agent_branch }) => {
            let mut out =
                format!("[brigade] its changes are committed as {commit} on branch {branch}, in worktree {path}\n");
            if let Some(own) = agent_branch {
                out.push_str(&format!(
                    "[brigade] the agent also made branch {own} at the same commit; delete it too once {branch} is merged\n"
                ));
            }
            out
        }
        Some(WorktreeState::Unchanged { agent_branch }) => {
            let mut out = format!("[brigade] it changed nothing; its worktree {path} is on branch {branch}\n");
            if let Some(own) = agent_branch {
                out.push_str(&format!(
                    "[brigade] the agent also made branch {own}, with nothing committed on it; delete it if it isn't needed\n"
                ));
            }
            out
        }
        Some(WorktreeState::Uncommitted { error }) => format!(
            "[brigade] its changes are uncommitted in worktree {path} on branch {branch}, because {error}\n"
        ),
        Some(WorktreeState::Removed) => {
            format!("[brigade] it left no changes, so its worktree and branch {branch} were removed\n")
        }
        Some(WorktreeState::Kept) | None => {
            format!("[brigade] its worktree {path} on branch {branch} is still there\n")
        }
    });
    if worktree.left_out_uncommitted && state != Some(&WorktreeState::Removed) {
        out.push_str(&format!(
            "[brigade] note: the worktree started from HEAD, so uncommitted changes in {} aren't in it\n",
            worktree.checkout.display()
        ));
    }
    out
}

fn checkout_change(change: &CheckoutChange) -> String {
    let on = |branch: &Option<String>| match branch {
        Some(branch) => format!("branch {branch}"),
        None => "a detached HEAD".to_string(),
    };
    match change {
        CheckoutChange::Branch { was, now } => format!("it's on {} now, not {}", on(now), on(was)),
        CheckoutChange::Head { was, now } => format!("its HEAD moved from {} to {}", short_sha(was), short_sha(now)),
    }
}

fn effort_label(effort: Option<Effort>) -> String {
    match effort {
        Some(effort) => format!("effort {effort}"),
        None => "the harness's default effort".to_string(),
    }
}

pub fn started(record: &RunRecord) -> String {
    let place = match &record.worktree {
        Some(worktree) => format!(
            ", in worktree {} on branch {}",
            worktree.path.display(),
            worktree.branch
        ),
        None => String::new(),
    };
    format!(
        "[brigade] started run {id} ({} in {}{place}). Wait for it with: brigade wait {id} --timeout {WAIT_SLICE_SECS}\n",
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
        "[brigade] run {} had already finished, so there was nothing to cancel",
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
fn limited_on(scope: &Scope, account: &str) -> String {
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

/// One line per agent (what it is, what it's best for, its score, its
/// fallback), then one per route: the account, product and model it runs on
/// there, and whether it would take a run now.
pub fn agents(agents: &[AgentView], user_file: &Path, now: u64) -> String {
    let mut sources: Vec<&BenchmarkSource> = Vec::new();
    for benchmark in agents.iter().filter_map(|a| a.benchmark.as_ref()) {
        if !sources.iter().any(|s| s.key == benchmark.source.key) {
            sources.push(&benchmark.source);
        }
    }
    let mut out = String::new();
    for source in &sources {
        out.push_str(&format!(
            "Scores ({}) are from the {} ({}), read {}.\n",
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
        let score = agent.benchmark.as_ref().map(score).unwrap_or_default();
        let fallback = match &agent.fallback {
            Some(fallback) => format!(" Falls back to {fallback} on a usage limit."),
            None => String::new(),
        };
        let said = format!("{best_for}{score}{fallback}");
        let stop = if said.is_empty() || agent.description.ends_with('.') {
            ""
        } else {
            "."
        };
        out.push_str(&format!("{}: {}{stop}{said}\n", agent.name, agent.description));
        for route in &agent.routes {
            out.push_str(&format!("  {}\n", route_line(route, user_file, now)));
        }
    }
    out
}

fn route_line(route: &RouteView, user_file: &Path, now: u64) -> String {
    let source = match route.source {
        Source::BuiltIn => String::new(),
        Source::User => format!(", from {}", user_file.display()),
    };
    let serves = match route.serving.as_slice() {
        [] => String::new(),
        ids => format!(", serving {}", ids.join(", ")),
    };
    let state = match &route.state {
        RouteState::Free => "free".to_string(),
        RouteState::Full => "full".to_string(),
        RouteState::Held(held) => format!("{}: {}", held_until(&held.limit().lifts), said(&held.limit().cause)),
    };
    let slots = match route.max_runs {
        Some(max) => format!(", {} of {max} runs going", route.running),
        None => String::new(),
    };
    let quotas = match route.quotas_read_at {
        Some(read_at) if !route.quotas.is_empty() => {
            let used: Vec<String> = route
                .quotas
                .iter()
                .map(|q| format!("{} {:.0}% used", quota_label(&q.name, &q.window), q.used * 100.0))
                .collect();
            let age = now.saturating_sub(read_at) / 60;
            format!("; {} (read {age} min ago)", used.join(", "))
        }
        _ => String::new(),
    };
    format!(
        "{} account: {} ({}, {}{source}{serves}): {state}{slots}{quotas}",
        route.account,
        route.product,
        route.model,
        effort_label(route.effort),
    )
}

fn score(benchmark: &Benchmark) -> String {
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

pub fn capacity(accounts: &[AccountCapacity], now: u64) -> String {
    let mut out = String::new();
    for account in accounts {
        let slots = match account.max_runs {
            Some(max) => format!("{} of {max} runs going", account.running),
            None => format!("{} running", account.running),
        };
        let state = match &account.state {
            AccountAvailability::Held(held) => held_until(&held.limit().lifts),
            AccountAvailability::EveryModelLimited => "every model limited".to_string(),
            AccountAvailability::NoAgents => "no agents".to_string(),
            AccountAvailability::Full => "full".to_string(),
            AccountAvailability::Free => "free".to_string(),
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
        if let AccountAvailability::Held(held) = &account.state {
            out.push_str(&format!("  {}\n", said(&held.limit().cause)));
        }
        for agent in &account.agents {
            // A limit on the whole account is the account's to show.
            if let RouteState::Held(held) = &agent.state
                && let limit = held.limit()
                && !limit.model.is_account()
            {
                out.push_str(&format!(
                    "  {} ({}): {}: {}\n",
                    agent.name,
                    agent.model,
                    held_until(&limit.lifts),
                    said(&limit.cause)
                ));
            }
        }
        if let Some(usage) = &account.usage {
            out.push_str(&format!("  {}\n", usage_line(usage, now)));
        }
        if let Some(read_at) = account.quotas_read_at {
            let age = now.saturating_sub(read_at) / 60;
            for quota in &account.quotas {
                let resets = quota
                    .resets_at
                    .map(|r| format!(", resets {}", local_time(r)))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "  {}: {:.0}% used{resets} (read {age} min ago)\n",
                    quota_label(&quota.name, &quota.window),
                    quota.used * 100.0
                ));
            }
        }
    }
    out
}

/// What a limit in effect says for itself: the harness's own words, or which
/// quota is used up.
fn said(cause: &Cause) -> String {
    match cause {
        Cause::Message(message) => message.clone(),
        Cause::Quota(quota) => format!("{} is used up", quota_label(&quota.name, &quota.window)),
    }
}

/// What people call a quota: "codex, 5-hour", "Gemini Models, weekly".
fn quota_label(name: &str, window: &Window) -> String {
    match window_label(window) {
        Some(window) => format!("{name}, {window}"),
        None => name.to_string(),
    }
}

/// What people call a window: "5-hour", "weekly", or the harness's own word.
fn window_label(window: &Window) -> Option<String> {
    match window {
        Window::Minutes(FIVE_HOURS_MINS) => Some("5-hour".to_string()),
        Window::Minutes(WEEK_MINS) => Some("weekly".to_string()),
        Window::Minutes(mins) => Some(format!("{mins}-minute")),
        Window::Named(window) => Some(window.clone()),
        Window::Unnamed => None,
    }
}

/// The account's latest usage report: "weekly window: 82% used, resets ...".
fn usage_line(usage: &Usage, now: u64) -> String {
    let window = window_label(&usage.window).map_or_else(|| "usage".to_string(), |window| format!("{window} window"));
    let used = match (usage.utilization, &usage.status) {
        (Some(used), _) => format!("{:.0}% used", used * 100.0),
        (None, UsageStatus::Allowed) => "within its limit".to_string(),
        (None, UsageStatus::AllowedWarning) => "close to its limit".to_string(),
        (None, UsageStatus::Rejected) => "used up".to_string(),
        (None, UsageStatus::Other(status)) => status.clone(),
    };
    let resets = usage
        .resets_at
        .map(|r| format!(", resets {}", local_time(r)))
        .unwrap_or_default();
    let age = now.saturating_sub(usage.at) / 60;
    format!("{window}: {used}{resets} (as of {age} min ago)")
}

/// A limit holding a route or an account back, by when it lifts.
fn held_until(lifts: &Lifts) -> String {
    match lifts {
        Lifts::Until(until) => format!("limited until {}", local_time(*until)),
        Lifts::RetryAt(retry) => format!("limited, tries again after {}", local_time(*retry)),
        Lifts::Probe(probe) => format!("probing, run {probe} is trying it now"),
    }
}

/// What `capacity --clear` did.
pub fn cleared(account: &str, cleared: &Cleared) -> String {
    let forgot = match cleared {
        Cleared::Forgot(forgot) => forgot,
        Cleared::Replaced(Unreadable { file, error, .. }) => {
            return format!(
                "replaced the {account} account's state in {}, which brigade couldn't read ({error}), so every limit \
                 and quota it held is forgotten",
                file.display()
            );
        }
    };
    let counted = |n: usize, what: &str| match n {
        0 => None,
        1 => Some(format!("1 {what}")),
        n => Some(format!("{n} {what}s")),
    };
    let forgot: Vec<String> = [counted(forgot.limits, "limit"), counted(forgot.quotas, "used-up quota")]
        .into_iter()
        .flatten()
        .collect();
    if forgot.is_empty() {
        return format!("the {account} account had no limit or used-up quota to forget");
    }
    let forgot: Vec<&str> = forgot.iter().map(String::as_str).collect();
    format!("forgot {} on the {account} account", listing(&forgot, "and"))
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
        .map(|column| table.iter().map(|line| line[column].chars().count()).max().unwrap_or(0))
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
        AgentView, Cause, Cleared, Unreadable, Window, agents, cleared, listing, quota_label, said, shell_quote,
        usage_line,
    };
    use crate::accounts::{Forgot, Usage, UsageStatus, UsedUp};
    use std::path::Path;

    #[test]
    fn an_agents_line_has_one_period_between_its_description_and_the_rest() {
        let line = |description: &str, best_for: Option<&str>| {
            let agent = AgentView {
                name: "reader".into(),
                description: description.into(),
                best_for: best_for.map(String::from),
                benchmark: None,
                served_model: None,
                fallback: None,
                free: false,
                routes: Vec::new(),
            };
            agents(&[agent], Path::new("roster.toml"), 0)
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
        assert_eq!(line("A test agent", None), "reader: A test agent\n");
    }

    #[test]
    fn a_usage_report_reads_its_window_as_quotas_do_and_its_status_in_words() {
        let usage = Usage {
            at: 0,
            status: UsageStatus::Rejected,
            window: Window::Minutes(300),
            utilization: None,
            resets_at: None,
        };
        assert_eq!(usage_line(&usage, 120), "5-hour window: used up (as of 2 min ago)");
        let weekly = Usage {
            status: UsageStatus::AllowedWarning,
            window: Window::Minutes(10_080),
            utilization: Some(0.82),
            ..usage
        };
        assert_eq!(usage_line(&weekly, 120), "weekly window: 82% used (as of 2 min ago)");
    }

    #[test]
    fn a_300_minute_window_reads_as_5_hour() {
        assert_eq!(quota_label("codex", &Window::Minutes(300)), "codex, 5-hour");
        assert_eq!(quota_label("codex", &Window::Minutes(10_080)), "codex, weekly");
        assert_eq!(quota_label("codex", &Window::Minutes(90)), "codex, 90-minute");
        assert_eq!(
            quota_label("Gemini Models", &Window::Named("5h".into())),
            "Gemini Models, 5h"
        );
        assert_eq!(
            quota_label("Current week (all models)", &Window::Unnamed),
            "Current week (all models)"
        );
    }

    #[test]
    fn a_limit_from_a_quota_reads_as_that_quota_being_used_up() {
        let quota = Cause::Quota(UsedUp {
            name: "codex".into(),
            window: Window::Minutes(300),
        });
        assert_eq!(said(&quota), "codex, 5-hour is used up");
        assert_eq!(said(&Cause::Message("credits too low".into())), "credits too low");
    }

    #[test]
    fn clear_counts_what_it_forgot() {
        let forgot = |limits, quotas| cleared("agy", &Cleared::Forgot(Forgot { limits, quotas }));
        assert_eq!(forgot(2, 1), "forgot 2 limits and 1 used-up quota on the agy account");
        assert_eq!(forgot(0, 3), "forgot 3 used-up quotas on the agy account");
        assert_eq!(forgot(0, 0), "the agy account had no limit or used-up quota to forget");
    }

    #[test]
    fn clear_says_when_it_replaced_state_it_couldnt_read() {
        let replaced = Cleared::Replaced(Unreadable {
            account: "agy".into(),
            file: "/state/accounts/agy.json".into(),
            error: "missing field `message`".into(),
        });
        assert_eq!(
            cleared("agy", &replaced),
            "replaced the agy account's state in /state/accounts/agy.json, which brigade couldn't read (missing \
             field `message`), so every limit and quota it held is forgotten"
        );
    }

    /// The `[brigade]` lines a run's reply ends with.
    mod replies {
        use crate::accounts::{Cause, Lifts, LimitInEffect, Scope};
        use crate::custom::OutputSpec;
        use crate::custom::tests::{muse, pointers};
        use crate::harness::Harness;
        use crate::report::{cancelled, done, failed, limited, started, still_running, still_waiting, waiting};
        use crate::run_id::RunId;
        use crate::runs::tests::{neon, record};
        use crate::runs::{CancelReason, HarnessSession, LeftBehind, Limited, RunRecord, StoredRoute, Why};
        use crate::worker::{Held, Hold};
        use std::path::Path;

        fn limit(scope: Scope, lifts: Lifts) -> LimitInEffect {
            LimitInEffect {
                scope,
                since: 0,
                cause: Cause::Message("out of credits".into()),
                lifts,
            }
        }

        fn held_by(run: &RunRecord, limit: LimitInEffect) -> Hold<'_> {
            Hold {
                route: &run.routes[0],
                model: run.model(),
                held: Held::Limited(limit),
            }
        }

        #[test]
        fn every_reply_line_names_the_harness_by_its_product() {
            let poet = StoredRoute {
                agent: "poet".into(),
                account: "studio".into(),
                harness: Harness::Custom(Box::new(muse(OutputSpec::Json(pointers())))),
                model: "poet-model".into(),
                ..neon()
            };
            let run = RunRecord {
                harness_session: Some(HarnessSession {
                    route: 0,
                    id: "s-1".into(),
                }),
                ..record("poet-00000a", vec![poet])
            };
            let logs = Path::new("/runs/poet-00000a");
            let replies = [
                done(&run, Some("s-1"), "hi", None),
                started(&run),
                failed(&run, "it broke", logs, None),
                cancelled(&run, &CancelReason::User, logs, None),
                limited(
                    &run,
                    &Limited::new(true, limit(Scope::Account, Lifts::RetryAt(0))),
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
            let run = record("neon-00000a", vec![neon()]);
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
            let run = record("neon-00000a", vec![neon()]);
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
            let run = record("neon-00000a", vec![neon()]);
            for line in [still_running(&run, 5), still_waiting(&run, None, 5)] {
                assert!(
                    line.contains("; this wait gave up after 5s. Wait again with: "),
                    "{line}"
                );
            }
        }

        #[test]
        fn the_limited_advice_rules_out_retrying_switching_and_answering_each_by_name() {
            let run = record("neon-00000a", vec![neon()]);
            let held = Limited::new(true, limit(Scope::Account, Lifts::Until(0)));
            let reply = limited(&run, &held, Path::new("/runs/neon-00000a"), None);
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
            let opus = StoredRoute {
                agent: "opus".into(),
                account: "claude".into(),
                ..neon()
            };
            let why = Why::Limited {
                cause: Cause::Message("session limit".into()),
            };
            let run = RunRecord {
                current: 1,
                fell_back_from: vec![LeftBehind::new(&opus, why)],
                ..record("opus-00000a", vec![opus.clone(), neon()])
            };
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
        use crate::{run_id::RunId, run_status::RunStatus, views::RunRow};
        let (short, long) = (
            RunId::parse("neon-0a1b2c").unwrap(),
            RunId::parse("hydrogen-3d4e5f").unwrap(),
        );
        let row = |id, agent, account, state, started_at| RunRow {
            id,
            agent,
            account,
            state,
            started_at,
            cwd: Path::new("/work"),
        };
        let rows = [
            row(&short, "neon", "agy", RunStatus::Done, 940),
            row(&long, "hydrogen", "one-slot-account", RunStatus::Waiting, 999),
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
        use crate::run_status::RunStatus;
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
