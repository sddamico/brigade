//! Where a run stands, as `brigade runs`, the `--json` views and the event log
//! name it.

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Waiting,
    Running,
    Done,
    Failed,
    Limited,
    Cancelled,
    Lost,
}

impl RunStatus {
    /// Every status: the two a run goes through, then the ways it ends.
    pub const ALL: [RunStatus; 7] = [
        RunStatus::Waiting,
        RunStatus::Running,
        RunStatus::Done,
        RunStatus::Failed,
        RunStatus::Limited,
        RunStatus::Cancelled,
        RunStatus::Lost,
    ];

    /// The statuses a run's recorded outcome gives it.
    pub const FINISHED: [RunStatus; 4] = [
        RunStatus::Done,
        RunStatus::Failed,
        RunStatus::Limited,
        RunStatus::Cancelled,
    ];

    pub fn parse(name: &str) -> Option<RunStatus> {
        RunStatus::ALL.into_iter().find(|status| status.as_str() == name)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Waiting => "waiting",
            RunStatus::Running => "running",
            RunStatus::Done => "done",
            RunStatus::Failed => "failed",
            RunStatus::Limited => "limited",
            RunStatus::Cancelled => "cancelled",
            RunStatus::Lost => "lost",
        }
    }

    /// What it means, as a phrase with no full stop.
    pub fn described(self) -> &'static str {
        match self {
            RunStatus::Waiting => "Accepted, but held until one of its routes has capacity",
            RunStatus::Running => "Its harness is working on the task",
            RunStatus::Done => "Finished, with the agent's reply",
            RunStatus::Failed => "Ended in an error",
            RunStatus::Limited => "Ended on a usage limit",
            RunStatus::Cancelled => "Stopped by a cancel, an interrupt or its lease lapsing",
            RunStatus::Lost => {
                "Its worker died without recording an outcome, or whoever started it stopped before it got a worker"
            }
        }
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_has_one_name_everywhere() {
        for status in RunStatus::ALL {
            assert_eq!(serde_json::to_value(status).unwrap(), status.as_str());
            assert_eq!(RunStatus::parse(status.as_str()), Some(status));
        }
        let names = RunStatus::ALL.map(|status| format!("`{status}`")).join(", ");
        let refused = serde_json::from_str::<RunStatus>("\"\"").unwrap_err().to_string();
        assert!(
            refused.contains(&format!("expected one of {names} at ")),
            "serde lists every variant: {refused}"
        );
    }
}
