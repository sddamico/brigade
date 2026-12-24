//! Reading a call's options into what the backend takes, for the command line
//! and the MCP tools alike.

use crate::wording::{self, Kinded, Reader, RunOption};
use brigade_domain::effort::Effort;
use brigade_domain::plan::FallbackChoice;
use brigade_domain::run_id::RunId;
use brigade_domain::run_status::RunStatus;

/// A call names an agent to fall back to, and says not to fall back.
#[derive(Debug, PartialEq)]
pub struct FallbackAndNoFallback;

impl Kinded for FallbackAndNoFallback {
    fn kind(&self) -> &'static str {
        "fallback_and_no_fallback"
    }

    fn message(&self, reader: Reader<'_>) -> String {
        format!(
            "{} and {} can't go together",
            RunOption::Fallback.named_for(reader),
            RunOption::NoFallback.named_for(reader)
        )
    }
}

/// The choice a call makes with its two options: an agent to fall back to, and
/// not falling back at all.
pub fn fallback_choice(fallback: Option<String>, no_fallback: bool) -> Result<FallbackChoice, FallbackAndNoFallback> {
    match (fallback, no_fallback) {
        (Some(_), true) => Err(FallbackAndNoFallback),
        (Some(agent), false) => Ok(FallbackChoice::Agent(agent)),
        (None, true) => Ok(FallbackChoice::None),
        (None, false) => Ok(FallbackChoice::Roster),
    }
}

/// The run a call names by its id, or why that isn't one.
pub fn run_id(text: &str, reader: Reader<'_>) -> Result<RunId, String> {
    RunId::parse(text).map_err(|invalid| wording::run_id::invalid(&invalid, reader))
}

pub fn effort(name: &str) -> Result<Effort, String> {
    Effort::parse(name).ok_or_else(|| not_one_of(name, &Effort::ALL.map(Effort::as_str)))
}

pub fn run_status(name: &str) -> Result<RunStatus, String> {
    RunStatus::parse(name).ok_or_else(|| not_one_of(name, &RunStatus::ALL.map(RunStatus::as_str)))
}

/// Why `name` isn't one of `names`, in the words serde has for an unknown
/// name.
fn not_one_of(name: &str, names: &[&str]) -> String {
    let names: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    format!("unknown variant `{name}`, expected one of {}", names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_id_its_reader_got_wrong_is_answered_with_where_theirs_come_from() {
        let refused = |reader| run_id("../builder", reader).unwrap_err();
        assert_eq!(
            refused(Reader::CommandLine),
            "`../builder` isn't a run id: one is an agent's name, a hyphen and 6 hex digits, as `brigade run --detach` \
             or `brigade runs` prints it"
        );
        assert_eq!(
            refused(Reader::Session { host: "Codex" }),
            "`../builder` isn't a run id: one is an agent's name, a hyphen and 6 hex digits, as `run` or `runs` gave it"
        );
    }

    #[test]
    fn a_call_cant_both_name_a_fallback_and_refuse_one() {
        let both = fallback_choice(Some("writer".into()), true).unwrap_err();
        assert_eq!(
            both.message(Reader::CommandLine),
            "--fallback and --no-fallback can't go together"
        );
        assert_eq!(
            both.message(Reader::Session { host: "Codex" }),
            "`fallback` and `no_fallback` can't go together"
        );
        assert_eq!(
            fallback_choice(None, false),
            Ok(FallbackChoice::Roster),
            "a call that says nothing gets the roster's fallback"
        );
    }
}
