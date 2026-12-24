//! worker.log, which is the worker's stderr.

use crate::accounts::ChangeError;
use crate::settings::Settings;
use crate::time::{Clock, local_timestamp};
use std::io::{self, Write};
use std::sync::Arc;

/// Writes the worker's log, on the settings' clock.
pub(crate) struct WorkerLog {
    clock: Arc<dyn Clock>,
    word_change: fn(&ChangeError) -> String,
}

impl WorkerLog {
    pub(crate) fn new(settings: &Settings, word_change: fn(&ChangeError) -> String) -> WorkerLog {
        WorkerLog {
            clock: Arc::clone(&settings.clock),
            word_change,
        }
    }

    /// Why an account's state couldn't be changed, as the log's reader is
    /// told it.
    pub(crate) fn change(&self, error: &ChangeError) -> String {
        (self.word_change)(error)
    }

    /// One line, after the local time it was written.
    pub(crate) fn note(&self, line: &str) {
        #[expect(clippy::disallowed_methods, reason = "a worker's stderr is worker.log")]
        #[expect(
            clippy::let_underscore_must_use,
            reason = "there's nowhere left to say that the log can't be written, and a run mustn't end over it"
        )]
        let _ = io::stderr().lock().write_all(self.stamped(line).as_bytes());
    }

    fn stamped(&self, line: &str) -> String {
        format!("{} {line}\n", local_timestamp(self.clock.now()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::settings;

    #[test]
    fn a_line_has_the_time_on_the_settings_clock() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let log = WorkerLog::new(&settings, ChangeError::to_string);
        clock.set(90_000);
        assert_eq!(log.stamped("waiting"), format!("{} waiting\n", local_timestamp(90_000)));
    }
}
