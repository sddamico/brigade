//! Where a run stands, as `brigade runs`, the `--json` views and the event log
//! name it. Every status, in order, is `RunStatus::value_variants()`.

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    /// Accepted, but held until its account has capacity.
    Waiting,
    Running,
    Done,
    Failed,
    Limited,
    Cancelled,
    /// The worker process is gone and never wrote an outcome, or the run never
    /// got one.
    Lost,
}

impl RunStatus {
    /// The statuses a run's recorded outcome gives it.
    pub const FINISHED: [RunStatus; 4] = [
        RunStatus::Done,
        RunStatus::Failed,
        RunStatus::Limited,
        RunStatus::Cancelled,
    ];
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = self.to_possible_value().expect("no status is skipped");
        f.write_str(value.get_name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_has_one_name_in_json_on_the_command_line_and_in_text() {
        for status in RunStatus::value_variants() {
            assert_eq!(serde_json::to_value(status).unwrap(), status.to_string());
        }
    }
}
