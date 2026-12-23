//! Where a run stands, as `brigade runs`, the `--json` views and the event log
//! name it. Every status, in order, is `RunStatus::value_variants()`.

use clap::ValueEnum;
use clap::builder::PossibleValue;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    /// Accepted, but held until one of its routes has capacity.
    Waiting,
    /// Its harness is working on the task.
    Running,
    /// Finished, with the agent's reply.
    Done,
    /// Ended in an error.
    Failed,
    /// Ended on a usage limit.
    Limited,
    /// Stopped by a cancel, an interrupt or its lease lapsing.
    Cancelled,
    /// Its worker died without recording an outcome, or whoever started it
    /// stopped before it got a worker.
    Lost,
}

impl RunStatus {
    /// Every status and what it means, as `brigade runs --help` lists them.
    pub fn described() -> String {
        let described: Vec<String> = RunStatus::value_variants()
            .iter()
            .map(|status| {
                let value = status.value();
                #[expect(clippy::expect_used, reason = "a test lists every status with its help")]
                let help = value.get_help().expect("every status has a doc comment");
                format!("`{}`: {help}.", value.get_name())
            })
            .collect();
        described.join(" ")
    }

    /// The status as clap names it.
    #[expect(
        clippy::expect_used,
        reason = "clap gives every variant a value unless it's marked skipped"
    )]
    fn value(&self) -> PossibleValue {
        self.to_possible_value().expect("no status is skipped")
    }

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
        f.write_str(self.value().get_name())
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
