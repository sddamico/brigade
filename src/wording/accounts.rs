use super::{Kinded, Reader};
use crate::accounts::Unreadable;

impl Kinded for Unreadable {
    fn kind(&self) -> &'static str {
        "state"
    }

    fn message(&self, reader: Reader<'_>) -> String {
        self.message_for(reader.mcp_host())
    }
}
