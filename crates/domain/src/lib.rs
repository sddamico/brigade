//! brigade's rules and the types they are about. Nothing here reads a file,
//! starts a process, reads the environment or a clock, takes a lock, prints,
//! or knows a stored or printed format: the backend passes values in and gets
//! decisions back.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![deny(unreachable_pub)]

extern crate alloc;

pub mod access;
pub mod capacity;
pub mod class;
pub mod custom;
pub mod effort;
pub mod events;
pub mod harness;
pub mod limits;
pub mod names;
pub mod plan;
mod prelude;
pub mod roster;
pub mod routing;
pub mod run_id;
pub mod run_status;
pub mod vars;
pub mod words;
