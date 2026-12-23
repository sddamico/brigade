//! Lines in worker.log, which is the worker's stderr.

use crate::output::say;
use crate::time::{Clock, SystemClock, local_timestamp};

/// One line, after the local time it was written.
pub fn note(line: &str) {
    say(format_args!("{} {line}\n", local_timestamp(SystemClock.now())));
}
