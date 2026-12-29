//! Takes a slot for a run on the first of its routes that has capacity, and says
//! what holds one that waits. `brigade_domain::routing` has the rule; what it's
//! asked about is read here, and a slot claimed under the account's lock.

use crate::accounts::{self, Unreadable};
use crate::roster_file;
use crate::runs::{
    CancelReason, LeftBehind, Outcome, POLL, RunDir, RunError, RunRecord, StoredRoute, TurnedOffRoute, Waited,
    WaitedOn, Why, is_going, running,
};
use crate::settings::Settings;
use crate::usage;
use crate::worker_log::WorkerLog;
use brigade_domain::limits::{AccountState, At, Availability, Cause, Lifts, LimitInEffect, Quota};
use brigade_domain::names::AccountName;
use brigade_domain::roster::TurnOff;
use brigade_domain::routing::{Held, Holding, Look, holding, look_over};
use brigade_domain::run_id::RunId;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// How often a waiting run looks for a slot on its account. Each look takes the
/// account's lock and reads every run, so it's slower than the lease checks.
const SLOT_POLL: Duration = Duration::from_secs(2);

/// How long a waiting run leaves an account's quotas alone after it couldn't
/// read them, or couldn't record what it read.
const REREAD: Duration = Duration::from_secs(10 * 60);

/// How a run's search for a slot came out.
pub(crate) enum Slot {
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

/// What the roster has turned off of each of the run's routes. A run keeps
/// the routes it was planned with, so one the user turns off while the run
/// waits stops being one it can take; a route that only changed is still
/// taken as planned. A roster that doesn't load, as while the user is
/// editing it, turns nothing off.
fn turned_off(settings: &Settings, routes: &[StoredRoute]) -> Vec<Option<TurnOff>> {
    let roster = roster_file::load(&settings.roster_file).ok();
    routes
        .iter()
        .map(|route| roster.as_ref()?.turned_off_on(&route.account, &route.agent).cloned())
        .collect()
}

/// The route a waiting run waits on, and what holds it there.
#[derive(Debug, PartialEq)]
pub struct Hold {
    pub route: StoredRoute,
    /// The model the run would use there.
    pub model: String,
    pub held: Held,
}

/// What a waiting run waits on now, by the rule its worker looks by; None when
/// its worker's next look takes a free route, or ends the run because every
/// route is limited and it won't wait them out.
pub(crate) fn waiting_for(settings: &Settings, record: &RunRecord) -> Result<Option<Hold>, Unreadable> {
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
pub(crate) fn will_wait_for(settings: &Settings, record: &RunRecord) -> Result<Option<Hold>, Unreadable> {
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
        Look::Free(_) => None,
        Look::Held(looked) => Some(holding(looked)),
    })
}

fn hold_on(record: &RunRecord, holding: Holding) -> Hold {
    let (route, held) = holding.waits_on();
    Hold {
        route: record.route_at(route).clone(),
        model: record.model_on(route).to_string(),
        held,
    }
}

/// Takes a slot on the first route that has capacity, looking at the run's
/// routes afresh each time. Waits while a route is full, or when the run asked
/// to wait out its limits. `hit` is the limit it hit on its route, if it's
/// looking again, and `stopped` why the run is to stop looking, if it is.
pub(crate) fn take_slot(
    settings: &Settings,
    record: &mut RunRecord,
    hit: Option<&Cause>,
    dir: &RunDir,
    stopped: impl Fn() -> Option<CancelReason>,
    log: &WorkerLog,
) -> Slot {
    let started = Instant::now();
    let mut last_look: Option<Instant> = None;
    // What held each route at the last look, once the run has waited.
    let mut last: Option<Vec<Held>> = None;
    let mut failed: BTreeMap<AccountName, Instant> = BTreeMap::new();
    loop {
        if let Some(reason) = stopped() {
            return Slot::Ended(Outcome::Cancelled { reason });
        }
        if last_look.is_none_or(|at| at.elapsed() >= SLOT_POLL) {
            let waited = last.as_deref().map(|last| (last, started.elapsed().as_secs()));
            let looked = match look(settings, record, hit, dir, waited) {
                Ok(Look::Free(_)) => return Slot::Taken,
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
            let newer = reread_quotas(settings, record, &looked, &mut failed, log);
            last = Some(looked);
            // Newer quotas may have freed a route, so it looks again at once.
            last_look = (!newer).then(Instant::now);
            if newer {
                continue;
            }
        }
        std::thread::sleep(POLL);
    }
}

/// Reads again the quotas of each account whose limit holds one of the run's
/// routes back though the quota behind it has reset, so a waiting run doesn't
/// sit out the rest of a backoff. Whether an account has newer quotas for it,
/// which may have freed a route. `failed` is when a read of an account's last
/// came to nothing.
fn reread_quotas(
    settings: &Settings,
    record: &RunRecord,
    looked: &[Held],
    failed: &mut BTreeMap<AccountName, Instant>,
    log: &WorkerLog,
) -> bool {
    let mut newer = false;
    let limited = looked
        .iter()
        .enumerate()
        .filter(|(_, held)| matches!(held, Held::Limited(_)));
    for (route, _) in limited {
        let (account, model) = (&record.route_at(route).account, record.model_meant_on(route));
        // State that can't be read ends the run at its next look.
        let wanted = || accounts::load(settings, account).is_ok_and(|state| state.wants_quotas(model, settings.now()));
        if failed.get(account).is_some_and(|at| at.elapsed() < REREAD) || !wanted() {
            continue;
        }
        let read = match accounts::turn_to_read_quotas(settings, account) {
            // Another run is reading them.
            Ok(None) => continue,
            // Or has just read them, when they're no longer wanted.
            Ok(Some(_turn)) => !wanted() || record_quotas_now(settings, account, log),
            Err(error) => {
                log.note(&format!("couldn't read the {account} account's usage: {error}"));
                false
            }
        };
        if read {
            newer = true;
        } else {
            failed.insert(account.clone(), Instant::now());
        }
    }
    newer
}

/// Reads the account's quotas and records them. Whether both worked; the log
/// says what didn't.
fn record_quotas_now(settings: &Settings, account: &AccountName, log: &WorkerLog) -> bool {
    log.note(&format!(
        "the quota behind the {account} account's limit has reset: reading its usage"
    ));
    let now = settings.now();
    let Some(quotas) = read_quotas(settings, account, now, log) else {
        return false;
    };
    accounts::update(settings, account, |state| state.record_quotas(quotas, now))
        .saved()
        .map_err(|error| {
            log.note(&format!(
                "couldn't record the {account} account's usage: {}",
                log.change(&error)
            ))
        })
        .is_ok()
}

/// The account's quotas as its harness gives them now. None when they can't
/// be read, with why in the log, or when its harness reports none.
pub(crate) fn read_quotas(settings: &Settings, account: &AccountName, now: u64, log: &WorkerLog) -> Option<Vec<Quota>> {
    let roster = roster_file::load(&settings.roster_file)
        .map_err(|error| {
            log.note(&format!(
                "couldn't load the roster to read the account's usage: {error}"
            ))
        })
        .ok()?;
    let account = roster.account(account)?;
    usage::read(settings, &roster, account, now, &|| false)?
        .map_err(|error| log.note(&format!("couldn't read the {} account's usage: {error}", account.name)))
        .ok()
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
    match last.get(route) {
        None | Some(Held::Full { .. } | Held::TurnedOff(_)) => WaitedOn::Slot,
        Some(Held::Limited(LimitInEffect {
            lifts: Lifts::Probe(run),
            ..
        })) => WaitedOn::Probe { run: run.clone() },
        Some(Held::Limited(_)) => WaitedOn::LimitReset,
    }
}

/// Why a run left a route held this way.
fn why(held: &Held) -> Why {
    match held {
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

/// What the run leaves behind if it moves on: the route it's on, if it hit a
/// limit there, and then each route it looked at, in order.
fn left_behind(record: &RunRecord, hit: Option<&Cause>, looked: &[Held]) -> Vec<LeftBehind> {
    let looked = record.routes.iter().zip(looked);
    hit.map(|cause| left_on_hitting(record, cause))
        .into_iter()
        .chain(looked.map(|(route, held)| LeftBehind::new(route, why(held))))
        .collect()
}

/// The route the run is on, left over the limit it hit there.
pub(crate) fn left_on_hitting(record: &RunRecord, cause: &Cause) -> LeftBehind {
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
    claimed.saved()?.map_err(|error| RunError::File { error })
}

#[cfg(test)]
mod route_choice;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{named, neon, settings, waiting_run, waiting_run_on};
    use crate::runs::State;
    use brigade_domain::limits::{Reset, Scope};
    use std::process::Command;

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
        let limit = accounts::update(settings, &route.account, |state| {
            state.record_limit(&scope, "credits too low", None, settings.now())
        });
        match limit.saved().unwrap().lifts {
            Lifts::RetryAt(at) => at,
            lifts @ (Lifts::Until(_) | Lifts::Probe(_)) => panic!("a limit with no reset time backs off: {lifts:?}"),
        }
    }

    #[test]
    fn runs_looking_at_an_accounts_last_slot_at_once_take_it_once() {
        let one_at_a_time = |account: &str| StoredRoute {
            account: named(account),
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
                            matches!(look(&settings, &mut record, None, run, None), Ok(Look::Free(_)))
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
        accounts::update(&settings, &neon.account, |state| state.release_probe(probe))
            .saved()
            .unwrap();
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
