//! brigade's use cases and everything that touches the machine: state files,
//! locks, processes, git and the harness CLIs. It prints nothing and knows no
//! frontend.

#![forbid(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]
#![deny(unreachable_pub)]

pub mod accounts;
pub mod capacity;
pub mod events;
#[cfg(test)]
mod fixtures;
pub mod install;
pub mod interactive;
pub mod invocation;
pub mod json;
pub mod lock;
pub mod plan;
pub mod process;
pub mod roster_file;
pub mod runs;
pub mod settings;
pub mod slots;
pub mod standing;
mod stored;
#[cfg(test)]
mod stored_fixtures;
pub mod time;
pub mod usage;
pub mod worker;
mod worker_log;
pub mod worktree;
