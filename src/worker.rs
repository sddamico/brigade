//! Takes a slot on the run's account and supervises the harness.

use crate::accounts::{
    self, AccountState, At, Availability, Cause, FIVE_HOURS_MINS, Lifts, LimitInEffect, Scope, Unreadable, Update,
    Usage, UsageStatus, WEEK_MINS, Window,
};
use crate::invocation::{self, HarnessLimit, LimitScope, ParseFailure, Request, RunUsage, UsageWindow};
use crate::json;
use crate::process::{SignalTrap, Tree, pid, signal_name, stop};
use crate::roster::{Roster, TurnOff};
use crate::run_id::RunId;
use crate::runs::{
    CancelReason, HarnessSession, LeftBehind, Limited, Outcome, POLL, Run, RunDir, RunError, RunRecord, State,
    StoredRoute, TERM_GRACE, TurnedOffRoute, Waited, WaitedOn, Warned, Why, is_going, running,
};
use crate::settings::{DEPTH_VAR, Settings};
use crate::usage;
use crate::worker_log::WorkerLog;
use crate::worktree::{self, Finish};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How often the worker saves the harness's process tree, so whoever finds the
/// worker gone can stop what it left behind.
const TREE_SAVE: Duration = Duration::from_secs(2);
/// Linux's limit on one command-line argument. agy takes the whole task as one.
const MAX_ARG_BYTES: usize = 128 * 1024;

/// How often a waiting run looks for a slot on its account. Each look takes the
/// account's lock and reads every run, so it's slower than the lease checks.
const SLOT_POLL: Duration = Duration::from_secs(2);

/// The worker's job: takes a slot on the first of the run's routes that has
/// capacity, its fallback's only once every route of its own agent is
/// limited, runs the harness CLI until it exits, the run is cancelled or its
/// lease lapses, and records the outcome. A limit hit during the run sends it
/// back to look at its routes again.
pub fn execute(settings: &Settings, record: RunRecord, dir: &RunDir, lease: Duration) {
    let log = &WorkerLog::new(settings);
    let signals = SignalTrap::install(&[libc::SIGTERM, libc::SIGHUP]);
    let mut record = record;
    let task = dir.task();
    // The limit the run hit on its route, which it ends with if it looks
    // again and no route can take it.
    let mut hit: Option<Cause> = None;
    let outcome = match &task {
        Err(error) => Outcome::Failed {
            error: error.clone().into(),
        },
        Ok(task) => loop {
            let outcome = match (
                take_slot(settings, &mut record, hit.as_ref(), dir, lease, &signals, log),
                hit.take(),
            ) {
                (Slot::Taken, _) => {
                    let (outcome, session) = run_harness(settings, &record, dir, task, lease, &signals, log);
                    if let Some(id) = session.filter(|_| !matches!(outcome, Outcome::Done { .. })) {
                        record.harness_session = Some(HarnessSession {
                            route: record.current,
                            id,
                        });
                        save(dir, &record, log);
                    }
                    outcome
                }
                (Slot::Limited { left, route, limit }, hit) => {
                    record.end_on(route, left);
                    save(dir, &record, log);
                    break Outcome::Limited(match hit {
                        Some(cause) => Limited {
                            cause,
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
                    // The run gives up its slot and looks at every route again.
                    if let Err(error) = dir.give_up_slot(&record, left_on_hitting(&record, cause)) {
                        break Outcome::Failed { error: error.into() };
                    }
                    hit = Some(cause.clone());
                }
                Outcome::Limited(_) | Outcome::Done { .. } | Outcome::Failed { .. } | Outcome::Cancelled { .. } => {
                    break outcome;
                }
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
    noted(dir.finish_worktree(&record, finish), log);
    if let Err(error) = noted(dir.write_outcome(&outcome), log) {
        log.note(&format!("couldn't record the run's outcome: {error}"));
    }
}

/// What `warned` came to, once its warnings are in the worker's log.
fn noted<T>(warned: Warned<T>, log: &WorkerLog) -> T {
    for warning in &warned.warnings {
        log.note(&warning.to_string());
    }
    warned.value
}

/// Saves what a run that's ending came to know: the session to resume, or the
/// route it ends on. The outcome is still to be written, so a failure is only
/// the log's to tell.
fn save(dir: &RunDir, record: &RunRecord, log: &WorkerLog) {
    if let Err(error) = dir.write_record(record) {
        log.note(&format!("couldn't save the run's record: {error}"));
    }
}

enum Slot {
    /// The run took a slot; its record names the route it's on.
    Taken,
    /// Every route is limited or turned off and the run won't wait: the
    /// limited route the run ends on, with its limit, and why each route
    /// couldn't take it.
    Limited {
        left: Vec<LeftBehind>,
        route: usize,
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
    /// The roster turned the route's agent or account off since the run
    /// started.
    TurnedOff(TurnOff),
}

impl Held {
    /// What keeps a route with this availability from taking a run; None
    /// when nothing does.
    fn of(availability: Availability) -> Option<Held> {
        match availability {
            Availability::Free => None,
            Availability::Full { max_runs } => Some(Held::Full { max_runs }),
            Availability::Limited(limit) => Some(Held::Limited(limit)),
        }
    }

    fn why(&self) -> Why {
        match self {
            Held::Full { .. } => Why::Full,
            Held::Limited(limit) => Why::Limited {
                cause: limit.cause.clone(),
            },
            Held::TurnedOff(turn_off) => Why::TurnedOff {
                by: turn_off.by,
                origin: turn_off.origin.clone(),
            },
        }
    }

    /// What a run that waited on a route held this way waited for.
    fn waited_on(&self) -> WaitedOn {
        match self {
            Held::Full { .. } | Held::TurnedOff(_) => WaitedOn::Slot,
            Held::Limited(LimitInEffect {
                lifts: Lifts::Probe(run),
                ..
            }) => WaitedOn::Probe { run: run.clone() },
            Held::Limited(_) => WaitedOn::LimitReset,
        }
    }
}

/// What holds a run none of whose routes can take it, given what held each
/// route it looked at.
#[derive(Debug, PartialEq)]
enum Holding {
    /// A slot on `routes[route]`, which is full. A slot frees up whenever a
    /// run there ends, so a full route holds the run before any limit does.
    Slot { route: usize, max_runs: u32 },
    /// Every route is limited or turned off: each limited route and its
    /// limit, in order.
    Limits(Vec<(usize, LimitInEffect)>),
    /// The roster turned off every route: each one and what turned it off.
    TurnedOff(Vec<(usize, TurnOff)>),
}

/// What keeps a route from taking a run, as `look_over` reads it, for the
/// worker's own `Held` and for what a listing shows of a route.
pub(crate) trait Holds {
    /// Whether it's the account running as many runs as it takes, which a
    /// run waits out, rather than a limit.
    fn is_full(&self) -> bool;
}

impl Holds for Held {
    fn is_full(&self) -> bool {
        matches!(self, Held::Full { .. })
    }
}

/// How a look at a run's routes came out.
pub(crate) enum Look<H> {
    /// A route had capacity. The worker's look took its slot, and the run's
    /// record names the route.
    Free,
    /// What held each route looked at, in order.
    Held(Vec<H>),
}

/// Looks at a run's routes in order, the first `own` of which are its own
/// agent's and the rest its fallback's, until `look_at` finds one that nothing
/// holds. `look_at` gets the route and what held the ones before it.
///
/// The fallback's routes are looked at only once every own route is limited.
/// A full route frees a slot when a run on it ends, so the run waits there
/// rather than hand its task to another agent.
pub(crate) fn look_over<H: Holds, E>(
    own: usize,
    routes: usize,
    mut look_at: impl FnMut(usize, &[H]) -> Result<Option<H>, E>,
) -> Result<Look<H>, E> {
    let mut looked = Vec::new();
    for route in 0..routes {
        if route == own && looked.iter().any(Holds::is_full) {
            break;
        }
        match look_at(route, &looked)? {
            Some(held) => looked.push(held),
            None => return Ok(Look::Free),
        }
    }
    Ok(Look::Held(looked))
}

impl Holding {
    /// Whether a run held this way waits rather than ends: a full route frees
    /// up as runs on it end, but only a run asked to wait outlasts its limits,
    /// and none outlasts the roster turning off all it could run on.
    fn waits(&self, wait: bool) -> bool {
        match self {
            Holding::Slot { .. } => true,
            Holding::Limits(_) => wait,
            Holding::TurnedOff(_) => false,
        }
    }
}

fn holding(looked: Vec<Held>) -> Holding {
    let (mut limits, mut turned_off) = (Vec::new(), Vec::new());
    for (route, held) in looked.into_iter().enumerate() {
        match held {
            Held::Full { max_runs } => return Holding::Slot { route, max_runs },
            Held::Limited(limit) => limits.push((route, limit)),
            Held::TurnedOff(turn_off) => turned_off.push((route, turn_off)),
        }
    }
    if limits.is_empty() {
        Holding::TurnedOff(turned_off)
    } else {
        Holding::Limits(limits)
    }
}

/// What the roster has turned off of each of the run's routes. A run keeps
/// the routes it was planned with, so one the user turns off while the run
/// waits stops being one it can take; a route that only changed is still
/// taken as planned. A roster that doesn't load, as while the user is
/// editing it, turns nothing off.
fn turned_off(settings: &Settings, routes: &[StoredRoute]) -> Vec<Option<TurnOff>> {
    let roster = Roster::load(&settings.roster_file).ok();
    routes
        .iter()
        .map(|route| roster.as_ref()?.turned_off_on(&route.account, &route.agent).cloned())
        .collect()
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
/// its worker's next look takes a free route, or ends the run because every
/// route is limited and it won't wait them out.
pub fn waiting_for<'a>(settings: &Settings, record: &'a RunRecord) -> Result<Option<Hold<'a>>, Unreadable> {
    Ok(holding_now(settings, record)?
        .filter(|holding| match holding {
            Holding::Slot { .. } | Holding::TurnedOff(_) => true,
            Holding::Limits(_) => record.wait,
        })
        .map(|holding| hold_on(record, holding)))
}

/// What a run that hasn't taken a slot yet will wait on: None when a route is
/// free, and also when every route is limited and the run won't wait them out,
/// since its worker then ends it as limited.
pub fn will_wait_for<'a>(settings: &Settings, record: &'a RunRecord) -> Result<Option<Hold<'a>>, Unreadable> {
    Ok(holding_now(settings, record)?
        .filter(|holding| holding.waits(record.wait))
        .map(|holding| hold_on(record, holding)))
}

fn holding_now(settings: &Settings, record: &RunRecord) -> Result<Option<Holding>, Unreadable> {
    let turned_off = turned_off(settings, &record.routes);
    let looked = look_over(record.own_routes(), record.routes.len(), |route, _| {
        if let Some(Some(turn_off)) = turned_off.get(route) {
            return Ok(Some(Held::TurnedOff(turn_off.clone())));
        }
        let state = accounts::load(settings, &record.route_at(route).account)?;
        let availability = availability(settings, record, route, &state, settings.now());
        Ok(Held::of(availability))
    })?;
    Ok(match looked {
        Look::Free => None,
        Look::Held(looked) => Some(holding(looked)),
    })
}

fn hold_on(record: &RunRecord, holding: Holding) -> Hold<'_> {
    let (route, held) = match holding {
        Holding::Slot { route, max_runs } => (route, Held::Full { max_runs }),
        // A run that waits out its limits waits on its first limited route's.
        Holding::Limits(mut limits) => {
            let (route, limit) = limits.swap_remove(0);
            (route, Held::Limited(limit))
        }
        // Its worker cancels it on its next look.
        Holding::TurnedOff(mut turned_off) => {
            let (route, turn_off) = turned_off.swap_remove(0);
            (route, Held::TurnedOff(turn_off))
        }
    };
    Hold {
        route: record.route_at(route),
        model: record.model_on(route),
        held,
    }
}

/// What holds a run in `state` back now: nothing, unless it's waiting.
pub fn hold<'a>(settings: &Settings, record: &'a RunRecord, state: &State) -> Result<Option<Hold<'a>>, Unreadable> {
    match state {
        State::Waiting => waiting_for(settings, record),
        State::Running | State::Finished(_) | State::Lost => Ok(None),
    }
}

/// The route a run is counted and listed under: the one holding it while it
/// waits, otherwise the one it's on.
pub fn listed_on<'a>(settings: &Settings, run: &'a Run) -> Result<&'a StoredRoute, Unreadable> {
    let hold = hold(settings, &run.record, &run.state)?;
    Ok(hold.map_or(run.record.route(), |hold| hold.route))
}

/// Takes a slot on the first route that has capacity, looking at the run's
/// routes afresh each time. Waits while a route is full, or when the run asked
/// to wait out its limits. `hit` is the limit it hit on its route, if it's
/// looking again.
fn take_slot(
    settings: &Settings,
    record: &mut RunRecord,
    hit: Option<&Cause>,
    dir: &RunDir,
    lease: Duration,
    signals: &SignalTrap,
    log: &WorkerLog,
) -> Slot {
    let started = Instant::now();
    let mut last_look: Option<Instant> = None;
    // What held each route at the last look, once the run has waited.
    let mut last: Option<Vec<Held>> = None;
    loop {
        if let Some(reason) = stop_reason(dir, lease, signals, log) {
            return Slot::Ended(Outcome::Cancelled { reason });
        }
        if last_look.is_none_or(|at| at.elapsed() >= SLOT_POLL) {
            let waited = last.as_deref().map(|last| (last, started.elapsed().as_secs()));
            let looked = match look(settings, record, hit, dir, waited) {
                Ok(Look::Free) => return Slot::Taken,
                Ok(Look::Held(looked)) => looked,
                Err(error) => return Slot::Ended(Outcome::Failed { error }),
            };
            let held = holding(looked.clone());
            if !held.waits(record.wait) {
                match held {
                    Holding::Limits(mut limits) => {
                        // It ends on the route it's on when that one is limited.
                        let on = limits.iter().position(|(route, _)| *route == record.current);
                        let (route, limit) = limits.swap_remove(on.unwrap_or(0));
                        return Slot::Limited {
                            left: left_behind(record, hit, &looked),
                            route,
                            limit,
                        };
                    }
                    Holding::TurnedOff(turned_off) => {
                        let routes = turned_off
                            .into_iter()
                            .map(|(route, by)| TurnedOffRoute {
                                agent: record.route_at(route).agent.clone(),
                                by,
                            })
                            .collect();
                        return Slot::Ended(Outcome::Cancelled {
                            reason: CancelReason::TurnedOff { routes },
                        });
                    }
                    Holding::Slot { .. } => {}
                }
            }
            if last.is_none() {
                log.note("waiting: none of the run's routes has capacity");
            }
            last = Some(looked);
            last_look = Some(Instant::now());
        }
        std::thread::sleep(POLL);
    }
}

/// One look at the run's routes, taking a slot on the first that has
/// capacity. `hit` is the limit the run hit on the route it's on, if it's
/// looking again, and `waited` what held each route at its last look and how
/// long it has waited since it started looking.
fn look(
    settings: &Settings,
    record: &mut RunRecord,
    hit: Option<&Cause>,
    dir: &RunDir,
    waited: Option<(&[Held], u64)>,
) -> Result<Look<Held>, RunError> {
    let turned_off = turned_off(settings, &record.routes);
    look_over(record.own_routes(), record.routes.len(), |route, looked| {
        if let Some(Some(turn_off)) = turned_off.get(route) {
            return Ok(Some(Held::TurnedOff(turn_off.clone())));
        }
        let left = left_behind(record, hit, looked);
        let waited = waited.map(|(last, secs)| Waited {
            secs,
            on: waited_on(last, route),
        });
        let taking = |record: &mut RunRecord| {
            record.switch(route, left);
            if let Some(waited) = waited {
                record.add_wait(waited);
            }
            dir.take_slot(record)
        };
        claim(settings, record, route, taking)
    })
}

/// What a run that takes `routes[route]` waited for, given what held each
/// route at its last look: what held that route, or a slot when the look
/// stopped before it, as it does at the fallback's routes while an own route
/// is full.
fn waited_on(last: &[Held], route: usize) -> WaitedOn {
    last.get(route).map_or(WaitedOn::Slot, Held::waited_on)
}

/// What the run leaves behind if it moves on: the route it's on, if it hit a
/// limit there, and then each route it looked at, in order.
fn left_behind(record: &RunRecord, hit: Option<&Cause>, looked: &[Held]) -> Vec<LeftBehind> {
    let looked = record.routes.iter().zip(looked);
    hit.map(|cause| left_on_hitting(record, cause))
        .into_iter()
        .chain(looked.map(|(route, held)| LeftBehind::new(route, held.why())))
        .collect()
}

/// The route the run is on, left over the limit it hit there.
fn left_on_hitting(record: &RunRecord, cause: &Cause) -> LeftBehind {
    LeftBehind::new(record.route(), Why::Limited { cause: cause.clone() })
}

/// `routes[route]`'s availability to the run, given its account's state.
fn availability(settings: &Settings, record: &RunRecord, route: usize, state: &AccountState, now: u64) -> Availability {
    let (model, route) = (record.model_meant_on(route), record.route_at(route));
    let running = || running(settings).get(&route.account).copied().unwrap_or(0);
    let alive = |id: &RunId| is_going(settings, id);
    state.availability(model, Some(&record.id), &running, route.max_runs, At::new(now, &alive))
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
) -> Result<Option<Held>, RunError> {
    let now = settings.now();
    let account = record.route_at(route).account.clone();
    let claimed = accounts::update(settings, &account, |state| {
        let held = Held::of(availability(settings, record, route, state, now));
        if held.is_none() {
            state.claim_probe(record.model_meant_on(route), &record.id, now);
            taking(record)?;
        }
        Ok(held)
    });
    // A probe nobody can see would let every waiting run try the limit too,
    // so the claim only counts once it's in the file.
    claimed.saved()?.map_err(RunError::Said)
}

fn stop_reason(dir: &RunDir, lease: Duration, signals: &SignalTrap, log: &WorkerLog) -> Option<CancelReason> {
    if let Some(signal) = signals.signal() {
        return Some(CancelReason::WorkerSignal { signal });
    }
    noted(dir.cancel_reason(), log).or_else(|| {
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
    log: &WorkerLog,
) -> (Outcome, Option<String>) {
    let ran = run_harness_once(settings, record, dir, task, lease, signals, log);
    // A run probes a limit for one attempt. Getting through or hitting the
    // same limit again already settled it; however else the attempt ended,
    // even on another limit, the next run may try it.
    record_on_account(settings, &record.route().account, log, |state| {
        state.release_probe(&record.id)
    });
    ran
}

/// How the harness process ended.
enum HarnessExit {
    Exited(ExitStatus),
    Stopped(CancelReason),
}

fn run_harness_once(
    settings: &Settings,
    record: &RunRecord,
    dir: &RunDir,
    task: &str,
    lease: Duration,
    signals: &SignalTrap,
    log: &WorkerLog,
) -> (Outcome, Option<String>) {
    let failed = |error: String| (Outcome::Failed { error: error.into() }, None);
    let logs = noted(dir.fresh_harness_logs(), log);
    let route = record.route();
    let resolved = match record.resolve(&settings.env) {
        Ok(resolved) => resolved,
        Err(error) => return failed(error.to_string()),
    };
    let invocation = invocation::build(
        Request {
            harness: &route.harness,
            resolved,
            effort: record.effort(),
            access: record.access,
            cwd: &record.cwd,
            resume: record.resume.as_deref(),
            task,
            worktree: record.worktree.as_ref(),
        },
        dir.path(),
    );

    if let Some(arg) = invocation.args.iter().find(|a| a.len() >= MAX_ARG_BYTES) {
        return failed(format!(
            "`{}` takes the task as a command-line argument, and this one is {} bytes, where the system \
             takes fewer than {MAX_ARG_BYTES}; put the long part in a file and point the task at it",
            invocation.program,
            arg.len(),
        ));
    }
    let (stdout, stderr) = match (fs::File::create(&logs.stdout), fs::File::create(&logs.stderr)) {
        (Ok(out), Ok(err)) => (out, err),
        (Err(e), _) | (_, Err(e)) => return failed(format!("can't create the run's logs: {e}")),
    };
    let mut command = Command::new(&invocation.program);
    command
        .args(&invocation.args)
        .envs(invocation.env.iter().map(|(k, v)| (k, v)))
        .env(DEPTH_VAR, record.depth.to_string())
        .current_dir(&invocation.cwd)
        .stdin(match invocation.stdin {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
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
    let started = settings.now();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == ErrorKind::NotFound && !invocation.cwd.is_dir() => {
            return failed(format!(
                "can't run in {}: it no longer exists",
                invocation.cwd.display()
            ));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return failed(format!("`{}` isn't on PATH", invocation.program));
        }
        Err(e) => return failed(format!("can't start `{}`: {e}", invocation.program)),
    };
    // Without its pid or its tree, nobody could stop the harness if this
    // worker died.
    if let Err(error) = dir.save_harness(child.id()) {
        log.note(&format!("couldn't save the harness's pid: {error}"));
    }
    log.note(&format!("started `{}` as pid {}", invocation.program, child.id()));
    if let (Some(mut pipe), Some(prompt)) = (child.stdin.take(), invocation.stdin.clone()) {
        std::thread::spawn(move || {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a harness that exits early closes the pipe, and its exit status tells the story"
            )]
            let _ = pipe.write_all(prompt.as_bytes());
        });
    }

    let mut saved = Vec::new();
    let mut last_save: Option<Instant> = None;
    let exit = loop {
        if last_save.is_none_or(|at| at.elapsed() >= TREE_SAVE) {
            saved = match Tree::of(pid(child.id())) {
                Ok(tree) => tree.saved(),
                Err(error) => {
                    note_unlisted(&error, log);
                    Vec::new()
                }
            };
            if let Err(error) = dir.save_tree(&saved) {
                log.note(&format!("couldn't save the harness's process tree: {error}"));
            }
            last_save = Some(Instant::now());
        }
        match child.try_wait() {
            Ok(Some(status)) => break HarnessExit::Exited(status),
            Ok(None) => {}
            Err(e) => return failed(format!("lost track of `{}`: {e}", invocation.program)),
        }
        if let Some(reason) = stop_reason(dir, lease, signals, log) {
            log.note(&format!("stopping it: {}", json::compact(&reason)));
            let stopped = stop(&mut child, TERM_GRACE);
            if let Some(error) = &stopped.unlisted {
                note_unlisted(error, log);
            }
            log.note(match stopped.on_sigterm {
                true => "it stopped on SIGTERM",
                false => "it was still running after SIGTERM, so it got SIGKILL",
            });
            break HarnessExit::Stopped(reason);
        }
        std::thread::sleep(POLL);
    };

    let succeeded = matches!(exit, HarnessExit::Exited(status) if status.success());
    let output = invocation::read_output(&invocation, &logs.stdout, &logs.stderr, succeeded);
    let parsed = invocation::parse(&route.harness, &output, settings.now(), settings.local_zone.as_deref());
    let status = match exit {
        HarnessExit::Exited(status) => status,
        // A stopped harness may already have named the conversation it began.
        HarnessExit::Stopped(reason) => return (Outcome::Cancelled { reason }, parsed.session),
    };
    log.note(&format!("it {}", ending(status)));
    // A harness a signal killed never got to stop the commands it was
    // running. One that exits by itself chose what to leave, such as a server
    // the task asked it to start.
    if status.signal().is_some()
        && let Err(error) = Tree::kill_left(&saved, pid(child.id()), None)
    {
        log.note(&format!("couldn't stop what it left running: {error}"));
    }
    let attempt = match parsed.result {
        Ok(reply) => Attempt::Ended(match (&record.resume, &parsed.session) {
            (Some(asked), Some(got)) if asked != got => Outcome::Failed {
                error: format!(
                    "{} didn't continue session {asked}; it started session {got} instead, so the earlier \
                     conversation isn't in it",
                    route.harness.product()
                )
                .into(),
            },
            _ => Outcome::Done {
                session: parsed.session.clone(),
                message: reply.message,
            },
        }),
        // The harness's own error already says it all; its stderr would repeat it.
        Err(ParseFailure::Limited(limit)) => Attempt::HitLimit(limit),
        Err(ParseFailure::Reported(error)) => Attempt::Ended(Outcome::Failed { error: error.into() }),
        Err(ParseFailure::NoResult(error)) if status.success() => {
            Attempt::Ended(Outcome::Failed { error: error.into() })
        }
        Err(ParseFailure::NoResult(error)) => {
            let tail = tail_lines(&output.stderr, 20);
            let detail = if tail.is_empty() {
                String::new()
            } else {
                format!("\n{tail}")
            };
            Attempt::Ended(Outcome::Failed {
                error: format!("`{}` {}: {error}{detail}", invocation.program, ending(status)).into(),
            })
        }
    };
    (
        note_account(settings, record, attempt, started, parsed.usage, log),
        parsed.session,
    )
}

/// Says in the worker's log, the first time, that the harness's processes can't
/// be listed.
fn note_unlisted(error: &str, log: &WorkerLog) {
    static NOTED: AtomicBool = AtomicBool::new(false);
    if !NOTED.swap(true, Ordering::SeqCst) {
        log.note(&format!(
            "can't list the harness's processes, so only its process group is stopped: {error}"
        ));
    }
}

/// How a harness that wasn't stopped ended, to follow its name: "exited with
/// code 1", "was killed by SIGKILL".
fn ending(status: ExitStatus) -> String {
    match (status.signal(), status.code()) {
        (Some(signal), _) => format!("was killed by {}", signal_name(signal)),
        (None, Some(code)) => format!("exited with code {code}"),
        (None, None) => format!("ended with {status}"),
    }
}

/// How a harness attempt ended, as its reply showed.
enum Attempt {
    Ended(Outcome),
    /// On a usage limit, which the account's state then says when it lifts.
    HitLimit(HarnessLimit),
}

/// Records what the attempt, which began at `started`, showed about the run's
/// account, and gives the run's outcome: for a limit it hit, with when the
/// limit lifts.
fn note_account(
    settings: &Settings,
    record: &RunRecord,
    attempt: Attempt,
    started: u64,
    usage: Option<RunUsage>,
    log: &WorkerLog,
) -> Outcome {
    let route = record.route();
    let model = record.model_meant_on(record.current);
    let now = settings.now();
    let usage = usage.map(|usage| stored_usage(usage, now));
    match attempt {
        Attempt::Ended(outcome) => {
            record_on_account(settings, &route.account, log, |state| {
                if let Some(usage) = &usage {
                    state.record_usage(usage.clone(), model, started);
                }
                if let Outcome::Done { .. } = &outcome {
                    state.record_success(model, started);
                }
            });
            outcome
        }
        Attempt::HitLimit(limit) => {
            let scope = match limit.scope {
                LimitScope::Account => Scope::Account,
                LimitScope::Model => Scope::Model(model.to_string()),
            };
            let in_effect = record_on_account(settings, &route.account, log, |state| {
                if let Some(usage) = &usage {
                    state.usage = Some(usage.clone());
                }
                state.record_limit(&scope, &limit.message, limit.resets_at, now)
            });
            let held = match limit.resets_at {
                Some(_) => None,
                None => holding_after_quotas(settings, record, model, now, log),
            };
            Outcome::Limited(Limited {
                cause: Cause::Message(limit.message),
                ..Limited::new(true, held.unwrap_or(in_effect))
            })
        }
    }
}

/// After a limit hit that gave no reset time, reads the account's quotas, as
/// `capacity --refresh` does, and records them, so that a used-up quota
/// covering `model` holds runs back until it resets instead of only for the
/// backoff. Returns what holds a run on `model` back once they're recorded;
/// None when the account's quotas can't be read, which leaves the backoff.
fn holding_after_quotas(
    settings: &Settings,
    record: &RunRecord,
    model: &str,
    now: u64,
    log: &WorkerLog,
) -> Option<LimitInEffect> {
    let roster = Roster::load(&settings.roster_file)
        .map_err(|error| {
            log.note(&format!(
                "couldn't load the roster to read the account's usage: {error}"
            ))
        })
        .ok()?;
    let account = roster.account(&record.route().account)?;
    let quotas = usage::read(settings, &roster, account, now)?
        .map_err(|error| log.note(&format!("couldn't read the {} account's usage: {error}", account.name)))
        .ok()?;
    let alive = |id: &RunId| is_going(settings, id);
    record_on_account(settings, &account.name, log, |state| {
        state.record_quotas(quotas.clone(), now);
        state.holding(model, Some(&record.id), At::new(now, &alive))
    })
}

/// What the account's state keeps of the harness's usage report.
fn stored_usage(reported: RunUsage, at: u64) -> Usage {
    Usage {
        at,
        status: match reported.status {
            invocation::UsageStatus::Allowed => UsageStatus::Allowed,
            invocation::UsageStatus::AllowedWarning => UsageStatus::AllowedWarning,
            invocation::UsageStatus::Rejected => UsageStatus::Rejected,
            invocation::UsageStatus::Other(status) => UsageStatus::Other(status),
        },
        window: match reported.window {
            Some(UsageWindow::FiveHour) => Window::Minutes(FIVE_HOURS_MINS),
            Some(UsageWindow::SevenDay) => Window::Minutes(WEEK_MINS),
            Some(UsageWindow::Other(window)) => Window::Named(window),
            None => Window::Unnamed,
        },
        utilization: reported.utilization,
        resets_at: reported.resets_at,
    }
}

/// Changes the stored state of a run's account as an attempt ends. The run's
/// outcome doesn't wait on the change reaching the file: a failure goes to
/// the worker's log, and the caller still gets what `f` made of the attempt,
/// worked out against no earlier state when the account's can't be read.
fn record_on_account<T>(settings: &Settings, account: &str, log: &WorkerLog, f: impl Fn(&mut AccountState) -> T) -> T {
    match accounts::update(settings, account, &f) {
        Update::Saved(recorded) => recorded,
        Update::Unsaved { value, error } => {
            log.note(&format!("couldn't save the {account} account's state: {error}"));
            value
        }
        Update::NotRun(error) => {
            log.note(&format!("couldn't record what the run showed: {error}"));
            f(&mut AccountState::default())
        }
    }
}

fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let skipped = lines.len().saturating_sub(n);
    lines.get(skipped..).unwrap_or_default().join("\n")
}

#[cfg(test)]
mod route_choice;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::Reset;
    use crate::fixtures::{neon, settings, waiting_run, waiting_run_on};
    use crate::roster::{Origin, Switch};
    use crate::run_id::RunId;
    use crate::runs::State;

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
        let limit = record_on_account(settings, &route.account, &WorkerLog::new(settings), |state| {
            state.record_limit(&scope, "credits too low", None, settings.now())
        });
        match limit.lifts {
            Lifts::RetryAt(at) => at,
            lifts @ (Lifts::Until(_) | Lifts::Probe(_)) => panic!("a limit with no reset time backs off: {lifts:?}"),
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
                    run.give_up_slot(&record, LeftBehind::new(record.route(), Why::Full))
                        .unwrap();
                    run
                })
                .collect();
            let took = std::thread::scope(|scope| {
                let looks: Vec<_> = runs
                    .iter()
                    .map(|run| {
                        scope.spawn(|| {
                            let mut record = run.record().unwrap();
                            matches!(look(&settings, &mut record, None, run, None), Ok(Look::Free))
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
            Holding::Limits(vec![(0, limited(Some("neon-000002"))), (1, limited(None))])
        );
    }

    #[test]
    fn a_run_ends_as_turned_off_only_once_the_roster_turned_off_every_route() {
        let turned_off = |account: &str| TurnOff {
            account: account.into(),
            by: Switch::DisabledAgents,
            origin: Origin::User("roster.toml".into()),
        };
        let limit = LimitInEffect {
            scope: Scope::Account,
            since: 0,
            cause: Cause::Message("out of usage".into()),
            lifts: Lifts::RetryAt(60),
        };
        let one_off = holding(vec![Held::TurnedOff(turned_off("agy")), Held::Limited(limit.clone())]);
        assert_eq!(
            one_off,
            Holding::Limits(vec![(1, limit)]),
            "the routes left still hold the run, as limits it may wait out"
        );
        assert!(one_off.waits(true));
        let every_one = holding(vec![
            Held::TurnedOff(turned_off("agy")),
            Held::TurnedOff(turned_off("work")),
        ]);
        assert_eq!(
            every_one,
            Holding::TurnedOff(vec![(0, turned_off("agy")), (1, turned_off("work"))])
        );
        assert!(!every_one.waits(true), "nothing it could wait for is left");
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
        let log = WorkerLog::new(&settings);
        record_on_account(&settings, &neon.account, &log, |state| state.release_probe(probe));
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

    #[test]
    fn a_probe_whose_worker_died_lets_the_next_run_probe() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let neon = neon();
        clock.set(backoff(&settings, &neon));
        let (_, probe) = waiting_run(&settings, &neon);
        assert_eq!(claim_first_route(&settings, &probe), None);
        let mut gone = Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        probe.write_pid(gone.id()).unwrap();
        let (_, next) = waiting_run(&settings, &neon);
        assert_eq!(claim_first_route(&settings, &next), None);
    }
}
