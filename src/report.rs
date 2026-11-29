//! What brigade prints. Forwarder agents hand this output back verbatim, so the
//! footer carries everything the orchestrating agent needs to continue a run.

use crate::access::Access;
use crate::accounts::{Availability, Cleared, Limit};
use crate::capacity::{AccountCapacity, AgentCapacity, AgentView, RouteView};
use crate::effort::Effort;
use crate::roster::{Benchmark, BenchmarkSource, Source};
use crate::run_id::RunId;
use crate::runs::{CancelReason, Outcome, RunRecord, WaitedOn, Why};
use crate::time::local_time;
use crate::views::RunRow;
use crate::worker::{Held, Hold, RouteLimit};
use crate::worktree::{CheckoutChange, WorktreeReport, WorktreeState, short_sha};
use std::path::Path;

/// A detached run's wait slice. It stays under the 2 minute default timeout of
/// Claude Code's shell calls, which a forwarder may not raise.
pub const WAIT_SLICE_SECS: u64 = 100;

pub fn done(record: &RunRecord, session: Option<&str>, message: &str, worktree: Option<&WorktreeReport>) -> String {
    let route = record.route();
    let mut out = format!(
        "{message}\n\n{}[brigade] {} ran in {} on the {} account ({}, {}, {}) as run {}\n",
        fell_back(record),
        route.agent,
        route.harness,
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
pub fn limited(record: &RunRecord, outcome: &Outcome, logs: &Path, worktree: Option<&WorktreeReport>) -> String {
    let Outcome::Limited {
        error,
        ran,
        until,
        retry_at,
        model,
        probe,
    } = outcome
    else {
        unreachable!("only limited outcomes are reported as limited")
    };
    let route = record.route();
    let (agent, harness, account) = (&route.agent, route.harness.product(), &route.account);
    let limited = match model {
        Some(model) => format!("{model} on the {account} account"),
        None => format!("the {account} account"),
    };
    let what = if *ran {
        format!("[brigade] {agent} hit a usage limit in {harness}: {error}\n")
    } else {
        format!("[brigade] {agent} didn't run: {limited} is still limited: {error}\n")
    };
    let when = match (until, retry_at, probe) {
        (_, _, Some(probe)) => {
            format!("[brigade] run {probe} is trying {limited} now, and brigade holds other runs until it ends\n")
        }
        (Some(until), ..) => format!("[brigade] {limited} is limited until {}\n", local_time(*until)),
        (None, Some(retry), None) => format!(
            "[brigade] brigade has no reset time it can use from {harness}, so it lets one run try {limited} again \
             after {}\n",
            local_time(*retry)
        ),
        (None, None, None) => String::new(),
    };
    let shared = match model {
        Some(model) => {
            format!("runs on {model} share this limit, though other models on the {account} account may not")
        }
        None => format!("agents on the {account} account share this limit"),
    };
    format!(
        "{}{what}{when}[brigade] {shared}, so don't retry, switch to another agent or answer in its place. Tell the \
         user what it said and let them choose what to do; `brigade capacity` shows which agents are free\n{}{}\
         [brigade] logs: {}\n",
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
            Why::Limited { message } => {
                format!("[brigade] {agent} hit a usage limit on the {account} account: {message}\n")
            }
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
    let reason = match reason {
        CancelReason::User => "cancelled with brigade cancel".to_string(),
        CancelReason::Interrupted { signal: libc::SIGINT } => "interrupted".to_string(),
        CancelReason::Interrupted { signal: libc::SIGHUP } => "its terminal closed (SIGHUP)".to_string(),
        CancelReason::Interrupted { signal: libc::SIGTERM } => "brigade was told to stop (SIGTERM)".to_string(),
        CancelReason::Interrupted { signal } => format!("brigade got {}", signal_name(*signal)),
        CancelReason::LeaseLapsed { secs } => format!("nobody waited on it for {secs}s"),
        CancelReason::WorkerSignal { signal } => format!("brigade's worker got {}", signal_name(*signal)),
    };
    format!(
        "{}[brigade] run {} was cancelled: {reason}\n{}[brigade] logs: {}\n",
        fell_back(record),
        record.id,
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
        Some(WorktreeState::Unchanged) => {
            format!("[brigade] it changed nothing; its worktree {path} is on branch {branch}\n")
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
            worktree.repo.display()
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
        record.route().harness,
        id = record.id,
    )
}

/// `waited` is how long this waiter waited. The hint always offers the
/// standard slice, which fits a host's shell-call timeout.
pub fn still_running(record: &RunRecord, waited: u64) -> String {
    format!(
        "[brigade] run {id} is still running after {waited}s. Wait again with: brigade wait {id} --timeout \
         {WAIT_SLICE_SECS}\n",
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
    let what = match hold {
        None => "for a slot".to_string(),
        Some(hold) => {
            let why = match &hold.held {
                Held::Full { max_runs } => format!("which is already running as many as it takes ({max_runs})"),
                Held::Limited(RouteLimit { probe: Some(probe), .. }) => {
                    format!("which is limited while run {probe} tries it")
                }
                Held::Limited(RouteLimit { limit, .. }) => match limit.until {
                    Some(until) => format!("which is limited until {}", local_time(until)),
                    None => format!(
                        "which is limited, and brigade tries it again after {}",
                        local_time(limit.retry_at)
                    ),
                },
            };
            format!("for the {} account, {why}", hold.route.account)
        }
    };
    format!(
        "[brigade] run {id} is still waiting {what}, after {waited}s. Wait again with: brigade wait {id} --timeout \
         {WAIT_SLICE_SECS}\n",
        id = record.id,
    )
}

pub fn lost(record: &RunRecord, logs: &Path) -> String {
    format!(
        "[brigade] run {} stopped without a result; its worker process is gone\n{}[brigade] logs: {}\n",
        record.id,
        worktree_lines(record, None),
        logs.display(),
    )
}

/// One line per agent (what it's best for, its score, its fallback), then one
/// per route: the account, harness and model it runs on there, and whether it
/// would take a run now.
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
        if said.is_empty() {
            out.push_str(&format!("{}\n", agent.name));
        } else {
            out.push_str(&format!("{}:{said}\n", agent.name));
        }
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
    let state = match &route.availability {
        Availability::Free => "free".to_string(),
        Availability::Full => "full".to_string(),
        Availability::Limited { limit, .. } => format!("{}: {}", limited_until(limit), limit.message),
        Availability::Probing { limit, probe, .. } => format!("{}: {}", probing(probe), limit.message),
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
                .map(|q| format!("{} {:.0}% used", q.name, q.used * 100.0))
                .collect();
            let age = now.saturating_sub(read_at) / 60;
            format!("; {} (read {age} min ago)", used.join(", "))
        }
        _ => String::new(),
    };
    format!(
        "{} account: {} ({}, {}{source}{serves}): {state}{slots}{quotas}",
        route.account,
        route.description,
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
        let state = match (&account.limit, &account.probe) {
            (Some(_), Some(probe)) => probing(probe),
            (Some(limit), None) => limited_until(limit),
            (None, _) if !account.agents.is_empty() && account.agents.iter().all(|a| on_model(a).is_some()) => {
                "every model limited".to_string()
            }
            (None, _) if account.agents.is_empty() => "no agents".to_string(),
            (None, _) if !account.free => "full".to_string(),
            (None, _) => "free".to_string(),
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
        if let Some(limit) = &account.limit {
            out.push_str(&format!("  {}\n", limit.message));
        }
        for agent in &account.agents {
            if let Some((limit, probe)) = on_model(agent) {
                let state = match probe {
                    Some(probe) => probing(probe),
                    None => limited_until(limit),
                };
                out.push_str(&format!(
                    "  {} ({}): {state}: {}\n",
                    agent.name, agent.model, limit.message
                ));
            }
        }
        if let Some(usage) = &account.usage {
            let window = usage.window.as_deref().unwrap_or("usage");
            let used = usage
                .utilization
                .map(|u| format!("{:.0}% used", u * 100.0))
                .unwrap_or_else(|| usage.status.clone());
            let resets = usage
                .resets_at
                .map(|r| format!(", resets {}", local_time(r)))
                .unwrap_or_default();
            let age = now.saturating_sub(usage.at) / 60;
            out.push_str(&format!("  {window} window {used}{resets} (as of {age} min ago)\n"));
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
                    quota.name,
                    quota.used * 100.0
                ));
            }
        }
    }
    out
}

fn limited_until(limit: &Limit) -> String {
    match limit.until {
        Some(until) => format!("limited until {}", local_time(until)),
        None => format!("limited, tries again after {}", local_time(limit.retry_at)),
    }
}

/// The limit on an agent's model alone holding it back, and the run trying it
/// if one is. A limit on the whole account is the account's to show.
fn on_model(agent: &AgentCapacity) -> Option<(&Limit, Option<&RunId>)> {
    match &agent.availability {
        Availability::Limited { limit, model: Some(_) } => Some((limit, None)),
        Availability::Probing {
            limit,
            model: Some(_),
            probe,
        } => Some((limit, Some(probe))),
        _ => None,
    }
}

fn probing(probe: &RunId) -> String {
    format!("probing, run {probe} is trying it now")
}

/// What `capacity --clear` forgot.
pub fn cleared(account: &str, cleared: &Cleared) -> String {
    let counted = |n: usize, what: &str| match n {
        0 => None,
        1 => Some(format!("1 {what}")),
        n => Some(format!("{n} {what}s")),
    };
    let forgot: Vec<String> = [
        counted(cleared.limits, "limit"),
        counted(cleared.quotas, "used-up quota"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if forgot.is_empty() {
        return format!("the {account} account had no limit or used-up quota to forget");
    }
    let forgot: Vec<&str> = forgot.iter().map(String::as_str).collect();
    format!("forgot {} on the {account} account", listing(&forgot, "and"))
}

pub fn runs(rows: &[RunRow], now: u64) -> String {
    let mut out = String::new();
    for row in rows {
        out.push_str(&format!(
            "{}  {}  {}  {}  {}\n",
            row.id,
            row.agent,
            row.account,
            row.state,
            age(now.saturating_sub(row.started_at)),
        ));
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
    use super::{Cleared, cleared, listing, shell_quote};

    #[test]
    fn clear_counts_what_it_forgot() {
        assert_eq!(
            cleared("agy", &Cleared { limits: 2, quotas: 1 }),
            "forgot 2 limits and 1 used-up quota on the agy account"
        );
        assert_eq!(
            cleared("agy", &Cleared { limits: 0, quotas: 3 }),
            "forgot 3 used-up quotas on the agy account"
        );
        assert_eq!(
            cleared("agy", &Cleared { limits: 0, quotas: 0 }),
            "the agy account had no limit or used-up quota to forget"
        );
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
