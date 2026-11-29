//! Run ids, `<agent name>-<6 hex digits>` as `brigade run --detach` prints them.
//! An id that comes in from outside (the command line, an MCP call, a state
//! file) is parsed into a `RunId`, so it can only ever name a directory inside
//! the runs directory.

use crate::names::is_valid_name;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

const TOKEN_DIGITS: usize = 6;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RunId(String);

#[derive(Debug, PartialEq)]
pub struct InvalidRunId(String);

impl RunId {
    pub fn parse(text: &str) -> Result<RunId, InvalidRunId> {
        let valid = text.rsplit_once('-').is_some_and(|(agent, token)| {
            is_valid_name(agent)
                && token.len() == TOKEN_DIGITS
                && token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if valid {
            Ok(RunId(text.to_string()))
        } else {
            Err(InvalidRunId(text.to_string()))
        }
    }

    /// The id of a run of `agent`, a name the roster accepted, told apart
    /// from the agent's other runs by `token`'s low 24 bits.
    pub(crate) fn new(agent: &str, token: u32) -> RunId {
        RunId(format!("{agent}-{:06x}", token & 0xff_ffff))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for RunId {
    type Err = InvalidRunId;

    fn from_str(text: &str) -> Result<RunId, InvalidRunId> {
        RunId::parse(text)
    }
}

impl TryFrom<String> for RunId {
    type Error = InvalidRunId;

    fn try_from(text: String) -> Result<RunId, InvalidRunId> {
        RunId::parse(&text)
    }
}

impl From<RunId> for String {
    fn from(id: RunId) -> String {
        id.0
    }
}

impl InvalidRunId {
    /// The refusal as a session in `mcp_host` reads it, pointing at where its
    /// run ids come from, or as the command line says it when there is none.
    pub fn message_for(&self, mcp_host: Option<&str>) -> String {
        let given_by = match mcp_host {
            Some(_) => "as `run` or `runs` gave it",
            None => "as `brigade run --detach` or `brigade runs` prints it",
        };
        format!(
            "`{}` isn't a run id: one is an agent's name, a hyphen and {TOKEN_DIGITS} hex digits, {given_by}",
            self.0
        )
    }
}

impl fmt::Display for InvalidRunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message_for(None))
    }
}

impl std::error::Error for InvalidRunId {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roster::Roster;

    #[test]
    fn a_run_id_is_an_agent_name_and_a_token_and_nothing_else() {
        for id in ["neon-0a1b2c", "lab-claude-ffffff", "a-000000"] {
            assert_eq!(RunId::parse(id).map(|id| id.to_string()), Ok(id.to_string()));
        }
        for id in [
            "../x",
            "../../elsewhere/neon-0a1b2c",
            "/tmp/neon-0a1b2c",
            "neon-zzzzzz",
            "neon-0A1B2C",
            "neon-0a1b2",
            "neon-0a1b2c3",
            "neon",
            "-0a1b2c",
            "Neon-0a1b2c",
            "neon/x-0a1b2c",
            "",
        ] {
            assert_eq!(RunId::parse(id), Err(InvalidRunId(id.to_string())), "{id}");
        }
    }

    #[test]
    fn every_agent_name_makes_a_valid_run_id() {
        let roster = Roster::built_in();
        let names = roster.names().into_iter().chain(["a", "lab-claude", "x9-"]);
        for name in names {
            for token in [0, 0xab_cdef, u32::MAX] {
                let id = RunId::new(name, token);
                assert_eq!(RunId::parse(id.as_str()), Ok(id.clone()), "{id}");
            }
        }
    }
}
