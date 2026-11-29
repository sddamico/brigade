//! Errors a caller can tell apart without reading their wording, which is how
//! an MCP client learns what went wrong with a tool call.

use std::fmt;

pub trait Kinded: fmt::Display {
    /// A name for the kind of error that stays the same when its wording
    /// changes.
    fn kind(&self) -> &'static str;

    /// The error as a session in `mcp_host` reads it, or as the command line
    /// says it when there is none. A host may start brigade's MCP server with
    /// fewer variables than the user's shell has, so an error about an unset
    /// variable says whose environment lacked it.
    fn message_for(&self, mcp_host: Option<&str>) -> String {
        let _ = mcp_host;
        self.to_string()
    }
}
