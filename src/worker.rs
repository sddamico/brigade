//! Takes a slot on the run's account and supervises the harness.

use crate::accounts::{self, AccountState, Availability, Cause, Lifts, LimitInEffect, Scope, Update, Usage};
use crate::harness::Harness;
use crate::invocation::{self, ParseFailure, Request};
use crate::process::{SignalTrap, Tree, stop};
use crate::runs::{
    CancelReason, Finish, HarnessSession, LeftBehind, Limited, Outcome, POLL, Run, RunDir, RunRecord, State,
    StoredRoute, TERM_GRACE, Waited, WaitedOn, Why, is_going, running,
};
use crate::settings::{DEPTH_VAR, Settings};
use crate::worker_log::note;
use crate::worktree;
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How often the worker saves the harness's process tree, so whoever finds the
/// worker gone can stop what it left behind.
const TREE_SAVE: Duration = Duration::from_secs(2);
/// Linux's limit on one command-line argument. agy takes the whole task as one.
const MAX_ARG_BYTES: usize = 128 * 1024;

/// How often a waiting run looks for a slot on its account. Each look takes the
/// account's lock and reads every run, so it's slower than the lease checks.
const SLOT_POLL: Duration = Duration::from_secs(2);
/// Claude Code's usage windows that span every model on the account.
const ACCOUNT_WINDOWS: [&str; 2] = ["five_hour", "seven_day"];

/// The worker's job: takes a slot on the first of the run's routes that has
/// capacity, runs the harness CLI until it exits, the run is cancelled or its
/// lease lapses, and records the outcome. A limit hit during the run sends it
/// back to look at every route again.
pub fn execute(settings: &Settings, record: RunRecord, dir: &RunDir, lease: Duration) -> Outcome {
    let signals = SignalTrap::install(&[libc::SIGTERM, libc::SIGHUP]);
    let mut record = record;
    let task = dir.task();
    let mut hit: Option<Hit> = None;
    let outcome = match &task {
        Err(error) => Outcome::Failed { error: error.clone() },
        Ok(task) => loop {
            let outcome = match (take_slot(settings, &mut record, dir, lease, &signals), hit.take()) {
                (Slot::Taken, _) => {
                    let (outcome, session) = run_harness(settings, &record, dir, task, lease, &signals);
                    if let Some(id) = session.filter(|_| !matches!(outcome, Outcome::Done { .. })) {
                        record.harness_session = Some(HarnessSession {
                            route: record.current,
                            id,
                        });
                        let _ = dir.write_record(&record);
                    }
                    outcome
                }
                (Slot::Limited { left, limit }, hit) => {
                    // The run ends on the route it's on, so it didn't leave that one behind.
                    if hit.as_ref().is_some_and(|hit| hit.listed) {
                        record.fell_back_from.pop();
                    }
                    for (route, passed) in left.into_iter().enumerate() {
                        if route != record.current {
                            record.leave(passed);
                        }
                    }
                    let _ = dir.write_record(&record);
                    break Outcome::Limited(match hit {
                        Some(hit) => Limited {
                            cause: hit.cause,
                            ..Limited::new(true, limit)
                        },
                        None => Limited::new(false, limit),
                    });
                }
                (Slot::Ended(outcome), _) => break outcome,
            };
            match &outcome {
                // A run with other routes, or asked to wait, outlasts a limit it hits.
                Outcome::Limited(Limited { cause, ran: true, .. }) if record.routes.len() > 1 || record.wait => {
                    let why = Why::Limited { cause: cause.clone() };
                    let listed = record.leave(LeftBehind::new(record.route(), why));
                    // The run gives up its slot and looks at every route again.
                    if let Err(error) = dir.give_up_slot(&record) {
                        break Outcome::Failed { error };
                    }
                    hit = Some(Hit {
                        cause: cause.clone(),
                        listed,
                    });
                }
                _ => break outcome,
            }
        },
    };
    let finish = match &outcome {
        Outcome::Done { .. } => Finish::Commit {
            message: worktree::commit_message(
                task.as_deref().unwrap_or(""),
                &record.id,
                &record.route().agent,
                &record.route().account,
            ),
        },
        Outcome::Failed { .. } | Outcome::Limited(_) | Outcome::Cancelled { .. } => Finish::Tidy,
    };
    dir.finish_worktree(&record, finish);
    if let Err(error) = dir.write_outcome(&outcome) {
        return Outcome::Failed { error };
    }
    outcome
}

/// The limit a run hit on its route, which it ends with if it looks again
/// and no route can take it, and whether noting the route as left behind
/// added it to the record.
struct Hit {
    cause: Cause,
    listed: bool,
}

enum Slot {
    /// The run took a slot; its record names the route it's on.
    Taken,
    /// Every route is limited and the run won't wait: why each route couldn't
    /// take it, and the limit on the route the run is on.
    Limited {
        left: Vec<LeftBehind>,
        limit: LimitInEffect,
    },
    Ended(Outcome),
}

/// What keeps a route from taking a run now.
#[derive(Clone, Debug, PartialEq)]
pub enum Held {
    /// Its account is running as many runs as it takes.
    Full {
        max_runs: u32,
    },
    Limited(LimitInEffect),
}

impl Held {
    /// What keeps a route with this availability from taking a run; None
    /// when nothing does.
    fn of(availability: Availability, max_runs: Option<u32>) -> Option<Held> {
        match availability {
            Availability::Free => None,
            Availability::Full => max_runs.map(|max_runs| Held::Full { max_runs }),
            Availability::Limited(limit) => Some(Held::Limited(limit)),
        }
    }

    fn why(&self) -> Why {
        match self {
            Held::Full { .. } => Why::Full,
            Held::Limited(limit) => Why::Limited {
                cause: limit.cause.clone(),
            },
        }
    }

    /// What a run that waited on a route held this way waited for.
    fn waited_on(&self) -> WaitedOn {
        match self {
            Held::Full { .. } => WaitedOn::Slot,
            Held::Limited(LimitInEffect {
                lifts: Lifts::Probe(run),
                ..
            }) => WaitedOn::Probe { run: run.clone() },
            Held::Limited(_) => WaitedOn::LimitReset,
        }
    }
}

/// What holds a run none of whose routes can take it.
#[derive(Debug, PartialEq)]
enum Holding {
    /// A slot on `routes[route]`, which is full. A slot frees up whenever a
    /// run there ends, so a full route holds the run before any limit does.
    Slot { route: usize, max_runs: u32 },
    /// Every route is limited: each one's limit, in order.
    Limits(Vec<LimitInEffect>),
}

fn holding(looked: Vec<Held>) -> Holding {
    let mut limits = Vec::new();
    for (route, held) in looked.into_iter().enumerate() {
        match held {
            Held::Full { max_runs } => return Holding::Slot { route, max_runs },
            Held::Limited(limit) => limits.push(limit),
        }
    }
    Holding::Limits(limits)
}

/// The route a waiting run waits on, and what holds it there.
#[derive(Debug, PartialEq)]
pub struct Hold<'a> {
    pub route: &'a StoredRoute,
    /// The model the run would use there.
    pub model: &'a str,
    pub held: Held,
}

/// What a waiting run waits on now, by the rule its worker looks by; None when
/// a route is free and the worker takes it on its next look.
pub fn waiting_for<'a>(settings: &Settings, record: &'a RunRecord) -> Result<Option<Hold<'a>>, String> {
    let mut looked = Vec::new();
    for route in 0..record.routes.len() {
        let state = accounts::load(settings, &record.routes[route].account)?;
        let availability = availability(settings, record, route, &state, settings.now());
        match Held::of(availability, record.routes[route].max_runs) {
            Some(held) => looked.push(held),
            None => return Ok(None),
        }
    }
    let (route, held) = match holding(looked) {
        Holding::Slot { route, max_runs } => (route, Held::Full { max_runs }),
        // A run that waits out its limits waits on its first route's.
        Holding::Limits(mut limits) => (0, Held::Limited(limits.swap_remove(0))),
    };
    Ok(Some(Hold {
        route: &record.routes[route],
        model: record.model_on(route),
        held,
    }))
}

/// The route a run is counted and listed under: the one holding it while it
/// waits, otherwise the one it's on.
pub fn listed_on<'a>(settings: &Settings, run: &'a Run) -> Result<&'a StoredRoute, String> {
    Ok(match run.state {
        State::Waiting => waiting_for(settings, &run.record)?.map_or(run.record.route(), |hold| hold.route),
        _ => run.record.route(),
    })
}

/// Takes a slot on the first route that has capacity, looking at every route
/// each time. Waits while a route is full, or when the run asked to wait out
/// its limits.
fn take_slot(settings: &Settings, record: &mut RunRecord, dir: &RunDir, lease: Duration, signals: &SignalTrap) -> Slot {
    let started = Instant::now();
    let mut next_look = started;
    // What held each route at the last look, once the run has waited.
    let mut last: Option<Vec<Held>> = None;
    loop {
        if let Some(reason) = stop_reason(dir, lease, signals) {
            return Slot::Ended(Outcome::Cancelled { reason });
        }
        if Instant::now() >= next_look {
            let waited = last.as_deref().map(|last| (last, started.elapsed().as_secs()));
            let looked = match look(settings, record, dir, waited) {
                Ok(Look::Took) => return Slot::Taken,
                Ok(Look::Held(looked)) => looked,
                Err(error) => return Slot::Ended(Outcome::Failed { error }),
            };
            if let Holding::Limits(mut limits) = holding(looked.clone())
                && !record.wait
            {
                return Slot::Limited {
                    left: left_behind(record, &looked),
                    limit: limits.swap_remove(record.current),
                };
            }
            last = Some(looked);
            next_look = Instant::now() + SLOT_POLL;
        }
        std::thread::sleep(POLL);
    }
}

enum Look {
    /// The run took a slot; its record names the route it's on.
    Took,
    /// What held each route.
    Held(Vec<Held>),
}

/// One look at every route, in order, taking a slot on the first that has
/// capacity. `waited` is what held each route at the run's last look and how
/// long it has waited since it started looking.
fn look(
    settings: &Settings,
    record: &mut RunRecord,
    dir: &RunDir,
    waited: Option<(&[Held], u64)>,
) -> Result<Look, String> {
    let mut looked = Vec::new();
    for route in 0..record.routes.len() {
        let left = left_behind(record, &looked);
        let waited = waited.map(|(last, secs)| Waited {
            secs,
            on: last[route].waited_on(),
        });
        let taking = |record: &mut RunRecord| {
            record.switch(route, left);
            if let Some(waited) = waited {
                record.add_wait(waited);
            }
            dir.take_slot(record)
        };
        match claim(settings, record, route, taking)? {
            None => return Ok(Look::Took),
            Some(held) => looked.push(held),
        }
    }
    Ok(Look::Held(looked))
}

/// Why each of the first routes, in order, couldn't take the run.
fn left_behind(record: &RunRecord, looked: &[Held]) -> Vec<LeftBehind> {
    record
        .routes
        .iter()
        .zip(looked)
        .map(|(route, held)| LeftBehind::new(route, held.why()))
        .collect()
}

/// `routes[route]`'s availability to the run, given its account's state.
fn availability(settings: &Settings, record: &RunRecord, route: usize, state: &AccountState, now: u64) -> Availability {
    let (model, route) = (record.model_on(route), &record.routes[route]);
    let running = || running(settings).get(&route.account).copied().unwrap_or(0);
    state.availability(model, Some(&record.id), &running, route.max_runs, now, &|id| {
        is_going(settings, id)
    })
}

/// What keeps `routes[route]` from taking the run, read in one update of
/// the account's state so two runs can't both take the last slot. None when
/// nothing does: the run becomes the probe of any backoff on the route that
/// ran out, and `taking` moves it to the route and takes the slot, still in
/// that update, so a run counting the account's runs next sees this one on it.
fn claim(
    settings: &Settings,
    record: &mut RunRecord,
    route: usize,
    taking: impl FnOnce(&mut RunRecord) -> Result<(), String>,
) -> Result<Option<Held>, String> {
    let now = settings.now();
    let account = record.routes[route].account.clone();
    let claimed = accounts::update(settings, &account, |state| {
        let held = Held::of(
            availability(settings, record, route, state, now),
            record.routes[route].max_runs,
        );
        if held.is_none() {
            state.claim_probe(record.model_on(route), &record.id, now);
            taking(record)?;
        }
        Ok(held)
    });
    // A probe nobody can see would let every waiting run try the limit too,
    // so the claim only counts once it's in the file.
    claimed.saved()?
}

fn stop_reason(dir: &RunDir, lease: Duration, signals: &SignalTrap) -> Option<CancelReason> {
    if let Some(signal) = signals.signal() {
        return Some(CancelReason::WorkerSignal { signal });
    }
    dir.cancel_reason().or_else(|| {
        dir.lease_lapsed(lease)
            .then_some(CancelReason::LeaseLapsed { secs: lease.as_secs() })
    })
}

/// Runs the harness once, and returns the outcome and the session the harness
/// reported, if any.
fn run_harness(
    settings: &Settings,
    record: &RunRecord,
    dir: &RunDir,
    task: &str,
    lease: Duration,
    signals: &SignalTrap,
) -> (Outcome, Option<String>) {
    let outcome = run_harness_once(settings, record, dir, task, lease, signals);
    // A run probes a limit for one attempt. Getting through or hitting the
    // same limit again already settled it; however else the attempt ended,
    // even on another limit, the next run may try it.
    record_on_account(settings, &record.route().account, |state| {
        state.release_probe(&record.id)
    });
    let stdout = fs::read_to_string(dir.harness_logs().stdout).unwrap_or_default();
    (outcome, invocation::session(&record.route().harness, &stdout))
}

fn run_harness_once(
    settings: &Settings,
    record: &RunRecord,
    dir: &RunDir,
    task: &str,
    lease: Duration,
    signals: &SignalTrap,
) -> Outcome {
    let logs = dir.fresh_harness_logs();
    let route = record.route();
    let resolved = match record.resolve(&settings.env) {
        Ok(resolved) => resolved,
        Err(error) => {
            return Outcome::Failed {
                error: error.to_string(),
            };
        }
    };
    let invocation = invocation::build(Request {
        harness: &route.harness,
        resolved,
        effort: record.effort(),
        access: record.access,
        cwd: &record.cwd,
        resume: record.resume.as_deref(),
        task,
        last_message_file: &logs.last_message,
        worktree: record.worktree.as_ref(),
    });

    if let Some(arg) = invocation.args.iter().find(|a| a.len() >= MAX_ARG_BYTES) {
        return Outcome::Failed {
            error: format!(
                "`{}` takes the task as a command-line argument, and this one is {} bytes, where the system \
                 takes fewer than {MAX_ARG_BYTES}; put the long part in a file and point the task at it",
                invocation.program,
                arg.len(),
            ),
        };
    }
    let (stdout, stderr) = match (fs::File::create(&logs.stdout), fs::File::create(&logs.stderr)) {
        (Ok(out), Ok(err)) => (out, err),
        (Err(e), _) | (_, Err(e)) => {
            return Outcome::Failed {
                error: format!("can't create the run's logs: {e}"),
            };
        }
    };
    let mut command = Command::new(&invocation.program);
    command
        .args(&invocation.args)
        .envs(invocation.env.iter().map(|(k, v)| (k, v)))
        .env(DEPTH_VAR, record.depth.to_string())
        .current_dir(&invocation.cwd)
        .stdin(if invocation.stdin.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0);
    #[cfg(target_os = "linux")]
    // SAFETY: prctl is async-signal-safe. The harness dies with the worker
    // rather than running on unwatched if the worker is killed.
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == ErrorKind::NotFound && !invocation.cwd.is_dir() => {
            return Outcome::Failed {
                error: format!("can't run in {}: it no longer exists", invocation.cwd.display()),
            };
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Outcome::Failed {
                error: format!("`{}` isn't on PATH", invocation.program),
            };
        }
        Err(e) => {
            return Outcome::Failed {
                error: format!("can't start `{}`: {e}", invocation.program),
            };
        }
    };
    let _ = dir.save_harness(child.id());
    note(&format!("started `{}` as pid {}", invocation.program, child.id()));
    if let Some(mut stdin) = child.stdin.take() {
        let prompt = invocation.stdin.clone();
        // A harness that exits early closes the pipe; its exit status tells the story.
        std::thread::spawn(move || {
            let _ = stdin.write_all(prompt.as_bytes());
        });
    }

    let mut next_save = Instant::now();
    let status = loop {
        if Instant::now() >= next_save {
            let _ = dir.save_tree(&Tree::of(child.id() as i32).saved());
            next_save = Instant::now() + TREE_SAVE;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                return Outcome::Failed {
                    error: format!("lost track of `{}`: {e}", invocation.program),
                };
            }
        }
        if let Some(reason) = stop_reason(dir, lease, signals) {
            note(&format!(
                "stopping it: {}",
                serde_json::to_string(&reason).expect("cancel reasons serialize")
            ));
            stop(&mut child, TERM_GRACE);
            return Outcome::Cancelled { reason };
        }
        std::thread::sleep(POLL);
    };
    note(&format!("it exited with {status}"));

    let stdout = fs::read_to_string(&logs.stdout).unwrap_or_default();
    let stderr = fs::read_to_string(&logs.stderr).unwrap_or_default();
    let last_message = fs::read_to_string(&logs.last_message).ok();
    let usage = invocation::usage(&route.harness, &stdout);
    let attempt = match invocation::parse(
        &route.harness,
        &stdout,
        &stderr,
        last_message.as_deref(),
        status.success(),
    ) {
        Ok(reply) => Attempt::Ended(match (&record.resume, &reply.session) {
            (Some(asked), Some(got)) if asked != got => Outcome::Failed {
                error: format!(
                    "{} didn't continue session {asked}; it started session {got} instead, so the earlier \
                     conversation isn't in it",
                    route.harness.product()
                ),
            },
            _ => Outcome::Done {
                session: reply.session,
                message: reply.message,
            },
        }),
        // The harness's own error already says it all; its stderr would repeat it.
        Err(ParseFailure::Limited(error)) => Attempt::HitLimit { error },
        Err(ParseFailure::Reported(error)) => Attempt::Ended(Outcome::Failed { error }),
        Err(ParseFailure::NoResult(error)) if status.success() => Attempt::Ended(Outcome::Failed { error }),
        Err(ParseFailure::NoResult(error)) => {
            let tail = tail_lines(&stderr, 20);
            let detail = if tail.is_empty() {
                String::new()
            } else {
                format!("\n{tail}")
            };
            Attempt::Ended(Outcome::Failed {
                error: format!("`{}` exited with {status}: {error}{detail}", invocation.program),
            })
        }
    };
    note_account(settings, record, attempt, usage)
}

/// How a harness attempt ended, as its reply showed.
enum Attempt {
    Ended(Outcome),
    /// On a usage limit, which the account's state then says when it lifts.
    HitLimit {
        error: String,
    },
}

/// Records what the attempt showed about the run's account, and gives the
/// run's outcome: for a limit it hit, with when the limit lifts.
fn note_account(settings: &Settings, record: &RunRecord, attempt: Attempt, usage: Option<Usage>) -> Outcome {
    let route = record.route();
    let now = settings.now();
    let note_usage = |state: &mut AccountState| {
        if let Some(usage) = &usage {
            state.usage = Some(Usage {
                at: now,
                ..usage.clone()
            });
        }
    };
    match attempt {
        Attempt::Ended(outcome) => {
            record_on_account(settings, &route.account, |state| {
                note_usage(state);
                if let Outcome::Done { .. } = &outcome {
                    state.record_success(record.model());
                }
            });
            outcome
        }
        Attempt::HitLimit { error } => {
            let rejected = usage.as_ref().filter(|u| u.status == "rejected");
            // Claude Code names the window it hit. Its five-hour and seven-day
            // windows cover the whole account; anything else, and every other
            // harness's limit, is taken to be the model's own.
            let claude_window = rejected
                .and_then(|u| u.window.as_deref())
                .is_some_and(|w| ACCOUNT_WINDOWS.contains(&w));
            // A ChatGPT plan's usage limit covers every model on it, unless
            // Codex says which model it's for.
            let codex_plan = route.harness == Harness::Codex && !error.contains("usage limit for");
            let scope = if claude_window || codex_plan {
                Scope::Account
            } else {
                Scope::Model(record.model().to_string())
            };
            // A reset already past, as from a clock or time zone that differs
            // from the harness's, is no reset time at all.
            let until = rejected
                .and_then(|u| u.resets_at)
                .or_else(|| accounts::reset_in_message(&error, now))
                .or_else(|| claude_reset_in(record, &error, settings.local_zone.as_deref(), now))
                .filter(|until| *until > now);
            let limit = record_on_account(settings, &route.account, |state| {
                note_usage(state);
                state.record_limit(&scope, &error, until, now)
            });
            Outcome::Limited(Limited::new(true, limit))
        }
    }
}

/// Changes the stored state of a run's account as an attempt ends. The run's
/// outcome doesn't wait on the change reaching the file: a failure goes to
/// the worker's log, and the caller still gets what `f` made of the attempt,
/// worked out against no earlier state when the account's can't be read.
fn record_on_account<T>(settings: &Settings, account: &str, f: impl Fn(&mut AccountState) -> T) -> T {
    match accounts::update(settings, account, &f) {
        Update::Saved(recorded) => recorded,
        Update::Unsaved { value, error } => {
            note(&format!("couldn't save the {account} account's state: {error}"));
            value
        }
        Update::NotRun(error) => {
            note(&format!("couldn't record what the run showed: {error}"));
            f(&mut AccountState::default())
        }
    }
}

/// Claude Code's limit message names its reset ("resets 1am
/// (America/New_York)") even when no rate-limit event came with a time.
fn claude_reset_in(record: &RunRecord, error: &str, local_zone: Option<&str>, now: u64) -> Option<u64> {
    if record.route().harness != Harness::Claude {
        return None;
    }
    let (_, when) = error.rsplit_once("resets ")?;
    accounts::claude_reset(when, now, local_zone)
}

fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::Reset;
    use crate::run_id::RunId;
    use crate::runs::State;
    use crate::runs::tests::{neon, settings, waiting_run, waiting_run_on};

    /// Claims the slot on the run's first route as the worker does: what holds
    /// it back, or None once it has taken the slot.
    fn claim_first_route(settings: &Settings, dir: &RunDir) -> Option<Held> {
        let mut record = dir.record().unwrap();
        claim(settings, &mut record, 0, |record| dir.take_slot(record)).unwrap()
    }

    /// Records a backoff limit on the route's model now, as a run that hit
    /// it does, and returns when it runs out.
    fn backoff(settings: &Settings, route: &StoredRoute) -> u64 {
        let scope = Scope::Model(route.model.clone());
        let limit = record_on_account(settings, &route.account, |state| {
            state.record_limit(&scope, "credits too low", None, settings.now())
        });
        match limit.lifts {
            Lifts::RetryAt(at) => at,
            lifts => panic!("a limit with no reset time backs off: {lifts:?}"),
        }
    }

    #[test]
    fn runs_looking_at_an_accounts_last_slot_at_once_take_it_once() {
        let one_at_a_time = |account: &str| StoredRoute {
            account: account.into(),
            max_runs: Some(1),
            ..neon()
        };
        let (open, elsewhere) = (one_at_a_time("open"), one_at_a_time("elsewhere"));
        for round in 0..300 {
            let dir = tempfile::tempdir().unwrap();
            let (settings, _) = settings(dir.path());
            let (_, going) = waiting_run(&settings, &elsewhere);
            going.take_slot(&going.record().unwrap()).unwrap();
            // Two runs that last ran elsewhere, now full, look at the open
            // account at once. Each counts elsewhere until its record names
            // the open account, so that has to happen before the other can
            // look.
            let runs: Vec<RunDir> = (0..2)
                .map(|_| {
                    let (_, run) = waiting_run_on(&settings, vec![open.clone(), elsewhere.clone()]);
                    let record = RunRecord {
                        current: 1,
                        ..run.record().unwrap()
                    };
                    run.give_up_slot(&record).unwrap();
                    run
                })
                .collect();
            let took = std::thread::scope(|scope| {
                let looks: Vec<_> = runs
                    .iter()
                    .map(|run| {
                        scope.spawn(|| {
                            let mut record = run.record().unwrap();
                            matches!(look(&settings, &mut record, run, None), Ok(Look::Took))
                        })
                    })
                    .collect();
                looks
                    .into_iter()
                    .map(|look| look.join().unwrap())
                    .filter(|took| *took)
                    .count()
            });
            assert_eq!(took, 1, "round {round}: the open account takes one run at a time");
        }
    }

    #[test]
    fn a_run_waits_on_the_first_full_route_before_any_limit() {
        let limited = |probe: Option<&str>| LimitInEffect {
            scope: Scope::Account,
            since: 0,
            cause: Cause::Message("out of usage".into()),
            lifts: match probe {
                Some(id) => Lifts::Probe(RunId::parse(id).unwrap()),
                None => Lifts::RetryAt(60),
            },
        };
        assert_eq!(
            holding(vec![
                Held::Limited(limited(None)),
                Held::Full { max_runs: 1 },
                Held::Full { max_runs: 2 },
            ]),
            Holding::Slot { route: 1, max_runs: 1 },
            "a slot frees up when any run ends, and a limit may not for hours"
        );
        assert_eq!(
            holding(vec![
                Held::Limited(limited(Some("neon-000002"))),
                Held::Limited(limited(None))
            ]),
            Holding::Limits(vec![limited(Some("neon-000002")), limited(None)])
        );
    }

    #[test]
    fn when_a_backoff_runs_out_one_run_probes_and_the_rest_are_held() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let neon = neon();
        let ran_out = backoff(&settings, &neon);
        let runs: Vec<(RunId, RunDir)> = (0..3).map(|_| waiting_run(&settings, &neon)).collect();
        let try_claim = |(_, dir): &(RunId, RunDir)| claim_first_route(&settings, dir);
        let backed_off = |held: Option<Held>| {
            matches!(
                held,
                Some(Held::Limited(LimitInEffect {
                    lifts: Lifts::RetryAt(_),
                    ..
                }))
            )
        };

        clock.set(ran_out - 1);
        for run in &runs {
            assert!(backed_off(try_claim(run)), "the backoff holds every run");
        }

        clock.set(ran_out);
        let (probe, probe_dir) = &runs[0];
        assert_eq!(try_claim(&runs[0]), None);
        assert_eq!(probe_dir.state(), State::Running);
        for run in &runs[1..] {
            match try_claim(run) {
                Some(Held::Limited(LimitInEffect {
                    lifts: Lifts::Probe(holder),
                    ..
                })) => assert_eq!(&holder, probe),
                other => panic!("the run should be held by the probe: {other:?}"),
            }
            assert_eq!(run.1.state(), State::Waiting);
        }

        // The probe hits the limit again, as the worker records it.
        clock.set(ran_out + 60);
        backoff(&settings, &neon);
        record_on_account(&settings, &neon.account, |state| state.release_probe(probe));
        for run in &runs[1..] {
            assert!(backed_off(try_claim(run)), "the new backoff holds the rest");
        }
    }

    #[test]
    fn a_run_that_finds_the_account_full_doesnt_become_the_probe() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let mut neon = neon();
        neon.max_runs = Some(1);
        clock.set(backoff(&settings, &neon));
        let (_, going) = waiting_run(&settings, &neon);
        going.take_slot(&going.record().unwrap()).unwrap();
        let (_, run_dir) = waiting_run(&settings, &neon);

        assert_eq!(claim_first_route(&settings, &run_dir), Some(Held::Full { max_runs: 1 }));
        let state = accounts::load(&settings, &neon.account).unwrap();
        assert!(
            matches!(state.models[&neon.model].reset, Reset::Backoff { probe: None, .. }),
            "{state:?}"
        );
    }
}
