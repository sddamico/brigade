//! What `--json` output and the MCP tools say. These are the contract with
//! orchestrators, apart from what brigade decides and what it stores: a view
//! holds text, numbers and other views, and is mapped from the types of the
//! rest of brigade by naming each field and variant, so a change to one of
//! those changes no output by itself.

pub mod capacity;
pub mod event;
pub mod run;

use crate::roster::Origin;
use std::path::Path;

/// The roster file something is from; None, printed as null, for the built-in
/// roster.
fn roster_file(origin: &Origin) -> Option<&Path> {
    match origin {
        Origin::BuiltIn => None,
        Origin::User(file) => Some(file),
    }
}
