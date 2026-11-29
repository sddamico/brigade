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

/// An option of `brigade run` that is also an argument of the MCP `run` tool,
/// named in a message the way its reader gives it: `--no-fallback` on the
/// command line, `no_fallback` in a tool call.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RunOption {
    Account,
    Fallback,
    Model,
    NoFallback,
    Resume,
    Worktree,
    Write,
}

impl RunOption {
    /// The `run` tool's name for it. The command line's is the same in kebab
    /// case, as clap derives both from one field name.
    fn name(self) -> &'static str {
        match self {
            RunOption::Account => "account",
            RunOption::Fallback => "fallback",
            RunOption::Model => "model",
            RunOption::NoFallback => "no_fallback",
            RunOption::Resume => "resume",
            RunOption::Worktree => "worktree",
            RunOption::Write => "write",
        }
    }

    /// The option as a session in `mcp_host` passes it, or as the command
    /// line does when there is none.
    pub fn named_for(self, mcp_host: Option<&str>) -> String {
        match mcp_host {
            Some(_) => format!("`{}`", self.name()),
            None => format!("--{}", self.name().replace('_', "-")),
        }
    }

    /// The option given `value`, likewise.
    pub fn given_for(self, value: &str, mcp_host: Option<&str>) -> String {
        match mcp_host {
            Some(_) => format!("`\"{}\": \"{value}\"`", self.name()),
            None => format!("{} {value}", self.named_for(None)),
        }
    }
}
