use super::{Kinded, Reader};
use brigade_backend::standing::StandingError;

impl Kinded for StandingError {
    fn kind(&self) -> &'static str {
        match self {
            StandingError::Record(error) => error.kind(),
            StandingError::Account(error) => error.kind(),
        }
    }

    fn message(&self, reader: Reader<'_>) -> String {
        match self {
            StandingError::Record(error) => error.message(reader),
            StandingError::Account(error) => error.message(reader),
        }
    }
}
