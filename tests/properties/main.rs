//! Rules that hold whatever happens, checked against generated input: every
//! sequence of runs and limits an account can go through, and whatever a
//! harness prints. A failure is cut down to the smallest input that shows it
//! and saved in `tests/proptest-regressions/`, to be replayed first from then on.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the times and counts a test generates are small, and the files it writes are its own"
)]

mod accounts;
mod harness_output;
mod run_ids;
mod templates;
mod worktrees;
