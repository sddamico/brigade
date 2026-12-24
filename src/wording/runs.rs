use super::{Kinded, Reader};
use crate::runs::{CancelError, KEEP_RUNS, OpenError, RunError, StartError};
use crate::time::DAY_SECS;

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

/// Why a run failed.
pub fn failure(error: &RunError, reader: Reader<'_>) -> String {
    error.message_for(reader.mcp_host())
}
