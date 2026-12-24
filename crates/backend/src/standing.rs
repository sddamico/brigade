//! Where runs stand, for the frontends to show: a run's state with everything
//! there is to say about it, and the runs of a listing. A run's worker changes
//! it while it's read, so the order of the reads is what keeps the parts true
//! together, and nobody else pairs a run's state with what holds it.

use crate::accounts::{self, Unreadable};
use crate::runs::{self, Limited, OpenError, Outcome, Run, RunDir, RunRecord, State, StoredRoute, Warning};
use crate::settings::Settings;
use crate::slots::{self, Hold};
use crate::worktree::WorktreeReport;
use brigade_domain::limits::{At, Scope};
use brigade_domain::run_status::RunStatus;
use std::path::PathBuf;

/// A run where it stands, with everything there is to say about it.
#[derive(Debug)]
pub struct Standing {
    pub record: RunRecord,
    pub state: State,
    /// The run's directory, with the harness's logs.
    pub logs: PathBuf,
    /// What became of its worktree, once it ended.
    pub worktree: Option<WorktreeReport>,
    /// Why `worktree` is missing, when what became of it can't be read.
    pub warning: Option<Warning>,
    /// What holds it back, while it waits.
    pub hold: Option<Hold>,
    /// For a run a limit on its model ended: whether its whole account is
    /// limited now too.
    pub account_limited: bool,
}

/// Why a run's standing couldn't be read.
#[derive(Debug, PartialEq)]
pub enum StandingError {
    Record(OpenError),
    /// The state of an account holding a waiting run back.
    Account(Unreadable),
}

/// Where the run in `dir` stands now.
pub fn standing(settings: &Settings, dir: &RunDir) -> Result<Standing, StandingError> {
    let state = dir.state();
    let record = dir.record().map_err(StandingError::Record)?;
    let (record, state, hold) = settle(settings, dir, record, state)?;
    // A worker records what became of the worktree before the outcome.
    let (worktree, warning) = match dir.worktree_report() {
        Ok(worktree) => (worktree, None),
        Err(error) => (None, Some(Warning::WorktreeUnknown(error))),
    };
    Ok(Standing {
        account_limited: account_limited_too(settings, &record, &state),
        record,
        state,
        logs: dir.path().to_path_buf(),
        worktree,
        warning,
        hold,
    })
}

/// Where a run that `runs::start` just started in `dir` stands: waiting, with
/// what holds it, when it will wait for a route, and otherwise running, since
/// its worker takes a free route on its first look, or ends it as limited.
pub fn started(settings: &Settings, record: RunRecord, dir: &RunDir) -> Standing {
    // An account state that can't be read leaves the hold out rather than
    // the run's id: the run has started, and a caller without its id can only
    // start it again.
    let hold = slots::will_wait_for(settings, &record).unwrap_or_default();
    // Read after the hold, as in `settle`.
    let (state, hold) = match (dir.state(), hold) {
        (State::Waiting, Some(hold)) => (State::Waiting, Some(hold)),
        _ => (State::Running, None),
    };
    Standing {
        record,
        state,
        logs: dir.path().to_path_buf(),
        worktree: None,
        warning: None,
        hold,
        account_limited: false,
    }
}

/// A run as a listing shows it.
#[derive(Debug)]
pub struct Listed {
    pub record: RunRecord,
    pub state: State,
    /// The route it's counted and listed under: the one holding it while it
    /// waits, otherwise the one it's on.
    pub route: StoredRoute,
}

/// The runs in `status`, or every run when none is asked for, oldest first.
pub fn list_in(settings: &Settings, status: Option<RunStatus>) -> Result<Vec<Listed>, Unreadable> {
    let mut listed = Vec::new();
    for Run { record, dir, state } in runs::list_in(settings, status) {
        let (record, state, hold) = match settle(settings, &dir, record, state) {
            Ok(settled) => settled,
            // It was pruned meanwhile.
            Err(StandingError::Record(_)) => continue,
            Err(StandingError::Account(error)) => return Err(error),
        };
        if status.is_none_or(|status| state.status() == status) {
            let route = hold.map_or_else(|| record.route().clone(), |hold| hold.route);
            listed.push(Listed { record, state, route });
        }
    }
    Ok(listed)
}

/// What holds the run in `dir` back, given its state and then its record as
/// just read, with the state and record that are true along with it.
fn settle(
    settings: &Settings,
    dir: &RunDir,
    record: RunRecord,
    state: State,
) -> Result<(RunRecord, State, Option<Hold>), StandingError> {
    if state != State::Waiting {
        return Ok((record, state, None));
    }
    let hold = slots::waiting_for(settings, &record);
    // A worker that took its slot while the hold was read counts its run on
    // the account, which can read as the run holding itself.
    match dir.state() {
        State::Waiting => Ok((record, State::Waiting, hold.map_err(StandingError::Account)?)),
        // A worker names the route it takes in the record before it takes the slot.
        moved_on @ (State::Running | State::Finished(_) | State::Lost) => {
            Ok((dir.record().map_err(StandingError::Record)?, moved_on, None))
        }
    }
}

fn account_limited_too(settings: &Settings, record: &RunRecord, state: &State) -> bool {
    let State::Finished(Outcome::Limited(Limited {
        scope: Scope::Model(_), ..
    })) = state
    else {
        return false;
    };
    // An account state brigade can't read leaves the reply as it would be
    // without it, rather than keeping the reply from printing.
    accounts::load(settings, &record.route().account).is_ok_and(|account| {
        account
            .account_limit(At::new(settings.now(), &|id| runs::is_going(settings, id)))
            .is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{FixedClock, named, neon, settings, waiting_run_on};
    use crate::json;
    use crate::lock::write_atomic;
    use crate::runs::{LeftBehind, RunError, Why};
    use crate::worktree::WorktreeState;
    use brigade_domain::routing::Held;
    use brigade_domain::run_id::RunId;
    use std::fs;

    const FULL: Held = Held::Full { max_runs: 1 };

    /// neon on `account`, which serves one run at a time.
    fn one_at_a_time(account: &str) -> StoredRoute {
        StoredRoute {
            account: named(account),
            max_runs: Some(1),
            ..neon()
        }
    }

    /// Has the run's worker do `act` partway through the next reading of what
    /// holds the run, once its account's state has been read.
    fn meanwhile(
        settings: &Settings,
        clock: &FixedClock,
        run: &RunId,
        act: impl FnOnce(RunRecord, RunDir) + Send + 'static,
    ) {
        let (record, worker) = RunDir::open(settings, run).unwrap();
        clock.when_next_read(move || act(record, worker));
    }

    fn held(run: &Standing) -> Option<&Held> {
        run.hold.as_ref().map(|hold| &hold.held)
    }

    /// Hits a limit on `account` until `until`.
    fn hit(settings: &Settings, account: &str, scope: Scope, until: u64) -> Limited {
        let limit = accounts::update(settings, &named(account), |state| {
            state.record_limit(&scope, "out of credits", Some(until), settings.now())
        });
        Limited::new(true, limit.saved().unwrap())
    }

    fn damage(settings: &Settings, account: &str) {
        hit(settings, account, Scope::Account, 0);
        let file = settings.state_dir.join(format!("accounts/{account}.json"));
        write_atomic(&file, b"{").unwrap();
    }

    #[test]
    fn a_waiting_run_stands_with_the_route_holding_it() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (_, going) = waiting_run_on(&settings, vec![one_at_a_time("full")]);
        going.take_slot(&going.record().unwrap()).unwrap();
        hit(&settings, "limited", Scope::Account, 2_000);
        let (id, run) = waiting_run_on(&settings, vec![one_at_a_time("limited"), one_at_a_time("full")]);

        let stands = standing(&settings, &run).unwrap();
        assert_eq!((&stands.state, held(&stands)), (&State::Waiting, Some(&FULL)));
        assert_eq!(stands.hold.unwrap().route.account, named("full"));
        let listed = list_in(&settings, Some(RunStatus::Waiting)).unwrap();
        let listed: Vec<_> = listed
            .iter()
            .map(|run| (&run.record.id, run.route.account.as_str()))
            .collect();
        assert_eq!(listed, [(&id, "full")]);
    }

    #[test]
    fn a_run_that_takes_its_slot_meanwhile_doesnt_hold_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let (id, run) = waiting_run_on(&settings, vec![one_at_a_time("only")]);
        meanwhile(&settings, &clock, &id, |record, worker| {
            worker.take_slot(&record).unwrap()
        });

        let stands = standing(&settings, &run).unwrap();
        assert_eq!((&stands.state, held(&stands)), (&State::Running, None));
    }

    #[test]
    fn a_started_run_that_takes_its_slot_meanwhile_doesnt_hold_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let (id, run) = waiting_run_on(&settings, vec![one_at_a_time("only")]);
        meanwhile(&settings, &clock, &id, |record, worker| {
            worker.take_slot(&record).unwrap()
        });

        let stands = started(&settings, run.record().unwrap(), &run);
        assert_eq!((&stands.state, held(&stands)), (&State::Running, None));
    }

    #[test]
    fn a_run_that_gives_up_its_slot_meanwhile_doesnt_hold_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let (id, run) = waiting_run_on(&settings, vec![one_at_a_time("own"), one_at_a_time("limited")]);
        run.take_slot(&run.record().unwrap()).unwrap();
        hit(&settings, "limited", Scope::Account, 2_000);
        // Whatever looked at what holds it would by then have found its first
        // account full, with the run itself.
        let (record, worker) = RunDir::open(&settings, &id).unwrap();
        let at_the_second_route = clock.clone();
        clock.when_next_read(move || {
            at_the_second_route.when_next_read(move || {
                let left = LeftBehind::new(record.route(), Why::Full);
                worker.give_up_slot(&record, left).unwrap();
            });
        });

        assert_eq!(held(&standing(&settings, &run).unwrap()), None);
    }

    #[test]
    fn a_run_that_takes_another_route_meanwhile_is_shown_on_that_one() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let routes = vec![one_at_a_time("first"), one_at_a_time("second")];
        let (id, run) = waiting_run_on(&settings, routes);
        let take_second = |record: RunRecord, worker: RunDir| {
            worker.take_slot(&RunRecord { current: 1, ..record }).unwrap();
        };
        meanwhile(&settings, &clock, &id, take_second);
        let stands = standing(&settings, &run).unwrap();
        assert_eq!(stands.state, State::Running);
        assert_eq!(stands.record.route().account, named("second"));
    }

    #[test]
    fn a_run_that_ends_meanwhile_stands_finished_with_what_became_of_its_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let (id, run) = waiting_run_on(&settings, vec![one_at_a_time("only")]);
        let report = WorktreeReport {
            worktree: WorktreeState::Removed,
            agent_branch: None,
            checkout_changed: None,
        };
        let outcome = Outcome::Failed {
            error: RunError::NeverStarted,
        };
        let (written, ended) = (json::pretty(&report), outcome.clone());
        meanwhile(&settings, &clock, &id, move |_, worker| {
            write_atomic(&worker.path().join("worktree.json"), written.as_bytes()).unwrap();
            worker.write_outcome(&ended).value.unwrap();
        });

        let stands = standing(&settings, &run).unwrap();
        assert_eq!(stands.state, State::Finished(outcome));
        assert_eq!(stands.worktree, Some(report));
    }

    #[test]
    fn a_listed_run_that_takes_its_slot_meanwhile_is_listed_as_running_on_it() {
        for (asked, listed) in [
            (None, vec![(RunStatus::Running, "second")]),
            (Some(RunStatus::Waiting), vec![]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (settings, clock) = settings(dir.path());
            let routes = vec![one_at_a_time("first"), one_at_a_time("second")];
            let (id, _) = waiting_run_on(&settings, routes);
            meanwhile(&settings, &clock, &id, |record, worker| {
                worker.take_slot(&RunRecord { current: 1, ..record }).unwrap();
            });
            let runs = list_in(&settings, asked).unwrap();
            let runs: Vec<_> = runs
                .iter()
                .map(|run| (run.state.status(), run.route.account.as_str()))
                .collect();
            assert_eq!(runs, listed, "asked for {asked:?}");
        }
    }

    #[test]
    fn an_account_that_cant_be_read_only_matters_to_a_run_waiting_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let (id, run) = waiting_run_on(&settings, vec![one_at_a_time("damaged"), one_at_a_time("other")]);
        damage(&settings, "damaged");
        match standing(&settings, &run) {
            Err(StandingError::Account(error)) => assert_eq!(error.account, named("damaged")),
            other => panic!("what holds it can't be read: {other:?}"),
        }
        assert_eq!(list_in(&settings, None).unwrap_err().account, named("damaged"));

        // It gets to run once its first route has been read, and before the
        // second turns out to be damaged.
        fs::remove_file(settings.state_dir.join("accounts/damaged.json")).unwrap();
        hit(&settings, "damaged", Scope::Account, 2_000);
        damage(&settings, "other");
        meanwhile(&settings, &clock, &id, |record, worker| {
            worker.take_slot(&record).unwrap()
        });
        assert_eq!(standing(&settings, &run).unwrap().state, State::Running);
        assert_eq!(list_in(&settings, None).unwrap()[0].state, State::Running);
    }

    #[test]
    fn a_run_one_models_limit_ended_says_whether_its_whole_account_is_limited_too() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let (_, run) = waiting_run_on(&settings, vec![one_at_a_time("only")]);
        let on_model = hit(&settings, "only", Scope::Model(neon().model), 9_000);
        run.write_outcome(&Outcome::Limited(on_model)).value.unwrap();
        let account_limited = || standing(&settings, &run).unwrap().account_limited;
        assert!(!account_limited(), "only the model is");

        let on_account = hit(&settings, "only", Scope::Account, 2_000);
        assert!(account_limited());
        clock.set(2_001);
        assert!(!account_limited(), "the account's limit has lifted");
        clock.set(1_000);

        run.write_outcome(&Outcome::Limited(on_account)).value.unwrap();
        assert!(!account_limited(), "the limit it hit says so itself");
    }
}
