//! What brigade's frontends say about what the rest of brigade returns: the
//! kind a caller can branch on, and a sentence for whoever reads it.

mod accounts;
mod capacity;
mod events;
mod plan;
mod roster;
pub mod run_id;
pub mod runs;
mod standing;
mod usage;
mod vars;
mod worktree;

/// Who reads a message, which decides how it names what they can do next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reader<'a> {
    CommandLine,
    /// A session in `host`, through brigade's MCP server.
    Session {
        host: &'a str,
    },
}

impl<'a> Reader<'a> {
    fn mcp_host(self) -> Option<&'a str> {
        match self {
            Reader::CommandLine => None,
            Reader::Session { host } => Some(host),
        }
    }
}

/// An error a caller can tell apart without reading its wording, which is how
/// an MCP client learns what went wrong with a tool call.
pub trait Kinded {
    /// A name for the kind of error that stays the same when its wording
    /// changes.
    fn kind(&self) -> &'static str;

    fn message(&self, reader: Reader<'_>) -> String;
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

    fn flag(self) -> String {
        format!("--{}", self.name().replace('_', "-"))
    }

    /// The option as `reader` passes it.
    pub fn named_for(self, reader: Reader<'_>) -> String {
        match reader {
            Reader::Session { .. } => format!("`{}`", self.name()),
            Reader::CommandLine => self.flag(),
        }
    }

    /// The option given `value`, likewise.
    pub fn given_for(self, value: &str, reader: Reader<'_>) -> String {
        match reader {
            Reader::Session { .. } => format!("`\"{}\": \"{value}\"`", self.name()),
            Reader::CommandLine => format!("{} {value}", self.flag()),
        }
    }
}
