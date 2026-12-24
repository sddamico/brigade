use super::Reader;
use crate::runs::RunError;

/// Why a run failed.
pub fn failure(error: &RunError, reader: Reader<'_>) -> String {
    error.message_for(reader.mcp_host())
}
