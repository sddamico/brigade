//! What the unit tests share: settings on a clock a test sets.

use crate::settings::{Probes, Settings};
use crate::time::Clock;
use brigade_domain::vars::Env;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug)]
pub(crate) struct FixedClock(AtomicU64);

impl FixedClock {
    pub(crate) fn set(&self, now: u64) {
        self.0.store(now, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Settings under `dir`, on a clock at 1,000 that the test can set.
pub(crate) fn settings(dir: &Path) -> (Settings, Arc<FixedClock>) {
    let clock = Arc::new(FixedClock(AtomicU64::new(1_000)));
    let env = Env::from_pairs([("HOME", dir.to_str().unwrap())]);
    let settings = Settings::new(env, Probes::default(), clock.clone()).unwrap();
    (settings, clock)
}
