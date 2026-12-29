use super::{Kinded, Reader};
use brigade_backend::usage::ReadError;

impl Kinded for ReadError {
    fn kind(&self) -> &'static str {
        match self {
            ReadError::Unset(unset) => unset.kind(),
            ReadError::NotStarted { .. }
            | ReadError::TimedOut { .. }
            | ReadError::Failed { .. }
            | ReadError::NoWindows
            | ReadError::AgyNotJson
            | ReadError::NoAgyGroups
            | ReadError::UnnamedAgyModels { .. }
            | ReadError::NoCodexReply
            | ReadError::CodexRefused(_)
            | ReadError::NoCodexLimits
            | ReadError::ModelsNotJson { .. }
            | ReadError::NoModels { .. }
            | ReadError::Stopped { .. } => "unread",
        }
    }

    fn message(&self, reader: Reader<'_>) -> String {
        match self {
            ReadError::Unset(unset) => unset.message(reader),
            ReadError::NotStarted { .. }
            | ReadError::TimedOut { .. }
            | ReadError::Failed { .. }
            | ReadError::NoWindows
            | ReadError::AgyNotJson
            | ReadError::NoAgyGroups
            | ReadError::UnnamedAgyModels { .. }
            | ReadError::NoCodexReply
            | ReadError::CodexRefused(_)
            | ReadError::NoCodexLimits
            | ReadError::ModelsNotJson { .. }
            | ReadError::NoModels { .. }
            | ReadError::Stopped { .. } => self.to_string(),
        }
    }
}
