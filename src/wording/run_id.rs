use super::Reader;
use brigade_domain::run_id::InvalidRunId;

/// The refusal of an id its reader gave, pointing at where theirs come from.
pub fn invalid(invalid: &InvalidRunId, reader: Reader<'_>) -> String {
    let given_by = match reader {
        Reader::Session { .. } => "as `run` or `runs` gave it",
        Reader::CommandLine => "as `brigade run --detach` or `brigade runs` prints it",
    };
    format!("{invalid}, {given_by}")
}
