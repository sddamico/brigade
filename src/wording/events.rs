use super::{Kinded, Reader};
use crate::events::LogError;

impl Kinded for LogError {
    fn kind(&self) -> &'static str {
        "state"
    }

    fn message(&self, _: Reader<'_>) -> String {
        self.to_string()
    }
}
