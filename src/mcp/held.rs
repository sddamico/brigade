//! The runs this server started, which live as long as it does: it renews
//! their leases and reaps the ones whose worker died.

use super::lock;
use crate::output::{heed, say, warn};
use brigade_backend::runs::{KeepError, RunDir, State, Warned, Warning};
use brigade_backend::settings::Settings;
use brigade_domain::run_id::RunId;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How often the server renews its runs' leases, at most: a third of the lease.
const LEASE_RENEWAL: Duration = Duration::from_secs(10);

pub(super) struct Held {
    settings: Arc<Settings>,
    runs: Mutex<BTreeSet<RunId>>,
}

impl Held {
    pub(super) fn new(settings: Arc<Settings>) -> Held {
        Held {
            settings,
            runs: Mutex::default(),
        }
    }

    pub(super) fn add(&self, run: RunId) {
        lock(&self.runs).insert(run);
    }

    pub(super) fn let_go(&self, run: &RunId) {
        lock(&self.runs).remove(run);
    }

    /// Keeps the runs alive until the session is `over`.
    pub(super) fn keep_until(&self, over: impl Fn() -> bool) {
        while !over() {
            let held: Vec<RunId> = lock(&self.runs).iter().cloned().collect();
            for run in held {
                if !hold(&self.settings, &run) {
                    lock(&self.runs).remove(&run);
                }
            }
            std::thread::sleep(
                self.settings
                    .lease
                    .checked_div(3)
                    .map_or(LEASE_RENEWAL, |third| LEASE_RENEWAL.min(third)),
            );
        }
    }
}

/// Keeps a run alive though nobody waits on it, and says whether to go on
/// holding it. One whose worker died gets a thread of its own to be reaped
/// in: that can take longer than the other runs' leases last.
fn hold(settings: &Settings, run: &RunId) -> bool {
    let Ok((_, dir)) = RunDir::open(settings, run) else {
        return false;
    };
    let state = dir.state();
    let going = matches!(state, State::Running | State::Waiting);
    let lost = state == State::Lost;
    let run = run.clone();
    let keep = move || say_unkept(&run, dir.keep_alive(state));
    if lost {
        std::thread::spawn(keep);
    } else {
        keep();
    }
    going
}

fn say_unkept(run: &RunId, kept: Warned<(State, Option<KeepError>)>) {
    let (_, error) = heed(kept);
    match error {
        None => {}
        Some(KeepError::Lease(error)) => say(format_args!("brigade: couldn't renew run {run}'s lease: {error}\n")),
        Some(KeepError::Reap(error)) => say(format_args!(
            "brigade: couldn't reap run {run}, whose worker died: {error}\n"
        )),
        Some(KeepError::Log(error)) => warn(&Warning::OutcomeUnlogged(error)),
    }
}
