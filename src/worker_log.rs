//! Lines in worker.log, which is the worker's stderr.

use crate::time::{Clock, SystemClock, local_timestamp};

/// One line, after the local time it was written.
pub fn note(line: &str) {
    eprintln!("{} {line}", local_timestamp(SystemClock.now()));
}
