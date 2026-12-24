use super::{Kinded, Reader};
use brigade_backend::runs::{CancelError, KEEP_RUNS, OpenError, RunError, StartError};
use brigade_backend::time::DAY_SECS;

impl Kinded for OpenError {
    fn kind(&self) -> &'static str {
        match self {
            OpenError::NoSuchRun { .. } => "no_such_run",
            OpenError::OtherVersion { .. } => "run_from_another_version",
            OpenError::Unreadable { .. } => "run_unreadable",
        }
    }

    fn message(&self, reader: Reader<'_>) -> String {
        match self {
            // An id that names no run is usually one that finished and was pruned.
            OpenError::NoSuchRun { run } => {
                let lister = match reader {
                    Reader::Session { .. } => "the `runs` tool",
                    Reader::CommandLine => "`brigade runs`",
                };
                format!(
                    "there's no run `{run}`; {lister} lists them, and finished runs are deleted after {} days",
                    KEEP_RUNS.as_secs() / DAY_SECS
                )
            }
            OpenError::OtherVersion { run } => format!("run {run} was written by another brigade version"),
            OpenError::Unreadable { run, error } => format!("can't read run {run}: {error}"),
        }
    }
}

impl Kinded for StartError {
    fn kind(&self) -> &'static str {
        match self {
            StartError::RunDir(_) => "run_dir",
            StartError::CantBranch(cant) => cant.kind(),
            StartError::Worktree(_) => "worktree",
            StartError::Worker(_) => "worker",
        }
    }

    fn message(&self, reader: Reader<'_>) -> String {
        match self {
            StartError::CantBranch(cant) => cant.message(reader),
            StartError::RunDir(error) | StartError::Worktree(error) | StartError::Worker(error) => error.clone(),
        }
    }
}

impl Kinded for CancelError {
    fn kind(&self) -> &'static str {
        match self {
            CancelError::Request(_) | CancelError::Reap(_) => "state",
        }
    }

    fn message(&self, _: Reader<'_>) -> String {
        match self {
            CancelError::Request(error) | CancelError::Reap(error) => error.clone(),
        }
    }
}

/// Why a run failed, and what `reader` can do about it. The sentence an
/// `AdvisedState` was stored with is in the command line's words, so its cause
/// is worded afresh.
pub fn failure(error: &RunError, reader: Reader<'_>) -> String {
    match error {
        RunError::State(unreadable) | RunError::AdvisedState { unreadable, .. } => unreadable.message(reader),
        RunError::UnsetVar(unset) => unset.message(reader),
        RunError::TaskTooLong { .. } => format!("{error}; put the long part in a file and point the task at it"),
        RunError::Said(_)
        | RunError::File { .. }
        | RunError::UnreadableFile(_)
        | RunError::UnreadableTask { .. }
        | RunError::Logs { .. }
        | RunError::CwdGone { .. }
        | RunError::NotOnPath { .. }
        | RunError::CantStart { .. }
        | RunError::LostTrack { .. }
        | RunError::OtherSession { .. }
        | RunError::NoResult { .. }
        | RunError::WorkerDied { .. }
        | RunError::NeverStarted => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::named;
    use brigade_backend::accounts::Unreadable;
    use brigade_backend::runs::{HarnessEnd, LeftRunning};
    use brigade_domain::vars::{NeededBy, UnsetVar, VarGap};

    const HOST: Reader<'_> = Reader::Session { host: "Codex" };

    #[test]
    fn a_failure_with_a_way_out_gives_its_reader_theirs() {
        let unreadable = || Unreadable {
            account: named("codex"),
            file: "/state/codex.json".into(),
            error: "EOF".into(),
        };
        let by_command = "can't read the codex account's state in /state/codex.json: EOF. `brigade capacity --clear \
                          codex` replaces it, forgetting the account's limits";
        let state = RunError::State(unreadable());
        let advised = RunError::AdvisedState {
            said: by_command.into(),
            unreadable: unreadable(),
        };
        for error in [state, advised] {
            assert_eq!(failure(&error, Reader::CommandLine), by_command);
            assert_eq!(
                failure(&error, HOST),
                "can't read the codex account's state in /state/codex.json: EOF. The `clear_limits` tool with \
                 `\"account\": \"codex\"` replaces it, forgetting the account's limits"
            );
        }

        let unset = RunError::UnsetVar(UnsetVar {
            name: "LAB_TOKEN".into(),
            needed_by: NeededBy::route(&named("lab"), &named("lab")),
            gap: VarGap::Unset,
        });
        assert_eq!(
            failure(&unset, Reader::CommandLine),
            "`lab` on the lab account needs $LAB_TOKEN, which isn't set"
        );
        assert_eq!(
            failure(&unset, HOST),
            "`lab` on the lab account needs $LAB_TOKEN, which isn't set in the environment Codex gave brigade's MCP \
             server, so write the value into the roster"
        );
    }

    #[test]
    fn a_task_too_long_is_stored_without_the_advice_its_readers_get() {
        let too_long = RunError::TaskTooLong {
            program: "agy".into(),
            bytes: 131_175,
            max: 131_072,
        };
        let fact = "`agy` takes the task as a command-line argument, and this one is 131175 bytes, where the system \
                    takes fewer than 131072";
        assert_eq!(too_long.to_string(), fact);
        for reader in [Reader::CommandLine, HOST] {
            assert_eq!(
                failure(&too_long, reader),
                format!("{fact}; put the long part in a file and point the task at it")
            );
        }
    }

    #[test]
    fn how_the_harness_ended_and_its_stderr_are_said_only_when_it_failed() {
        let no_result = |ended: HarnessEnd, stderr: &str| {
            let error = RunError::NoResult {
                program: "codex".into(),
                problem: "Codex stopped".into(),
                ended,
                stderr: stderr.into(),
            };
            failure(&error, Reader::CommandLine)
        };
        assert_eq!(no_result(HarnessEnd::Code(0), "a warning"), "Codex stopped");
        assert_eq!(
            no_result(HarnessEnd::Code(2), ""),
            "`codex` exited with code 2: Codex stopped"
        );
        assert_eq!(
            no_result(HarnessEnd::Signal(libc::SIGKILL), "dying words"),
            "`codex` was killed by SIGKILL: Codex stopped\ndying words"
        );
    }

    #[test]
    fn a_dead_workers_run_says_what_became_of_what_it_left_running() {
        let died = |left_running: LeftRunning| failure(&RunError::WorkerDied { left_running }, HOST);
        let said = [
            (0, "nothing it had started was still running"),
            (1, "brigade stopped the 1 process the harness had left running"),
            (3, "brigade stopped the 3 processes the harness had left running"),
        ];
        for (stopped, left) in said {
            assert_eq!(
                died(LeftRunning::Stopped(stopped)),
                format!("brigade's worker process died before the run finished; {left}")
            );
        }
        assert_eq!(
            died(LeftRunning::CantStop {
                error: "can't list processes".into()
            }),
            "brigade's worker process died before the run finished, and brigade couldn't stop what the harness left \
             running: can't list processes"
        );
    }
}
