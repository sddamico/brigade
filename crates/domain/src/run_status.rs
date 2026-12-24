//! Where a run stands, as `brigade runs`, the `--json` views and the event log
//! name it.

use core::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    fn every_status_is_known_by_its_name() {
        let after = |status: &RunStatus| match status {
            RunStatus::Waiting => Some(RunStatus::Running),
            RunStatus::Running => Some(RunStatus::Done),
            RunStatus::Done => Some(RunStatus::Failed),
            RunStatus::Failed => Some(RunStatus::Limited),
            RunStatus::Limited => Some(RunStatus::Cancelled),
            RunStatus::Cancelled => Some(RunStatus::Lost),
            RunStatus::Lost => None,
        };
        let every: Vec<RunStatus> = std::iter::successors(Some(RunStatus::Waiting), after).collect();
        assert_eq!(RunStatus::ALL.to_vec(), every);
        for status in RunStatus::ALL {
            assert_eq!(RunStatus::parse(status.as_str()), Some(status));
        }
    }
}
