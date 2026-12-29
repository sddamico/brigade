use super::{Kinded, Reader};
use brigade_backend::interactive::CantOpen;

impl Kinded for CantOpen {
    fn kind(&self) -> &'static str {
        match self {
            CantOpen::Refused(refusal) => refusal.kind(),
            CantOpen::Unreadable(unreadable) => unreadable.kind(),
            CantOpen::NotOnPath { .. } => "not_on_path",
            CantOpen::Start { .. } => "cant_start",
        }
    }

    fn message(&self, reader: Reader<'_>) -> String {
        match self {
            CantOpen::Refused(refusal) => refusal.message(reader),
            CantOpen::Unreadable(unreadable) => unreadable.message(reader),
            CantOpen::NotOnPath { program } => format!("`{program}` isn't on PATH"),
            CantOpen::Start { program, error } => format!("can't start `{program}`: {error}"),
        }
    }
}
