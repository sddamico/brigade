use super::{Kinded, Reader};
use brigade_backend::roster_file::LoadError;
use brigade_domain::roster::{NoAccount, RosterWarning};

impl Kinded for LoadError {
    fn kind(&self) -> &'static str {
        match self {
            LoadError::Read { .. } => "roster_unreadable",
            LoadError::Parse { .. } => "roster_not_toml",
            LoadError::Invalid(_) => "roster_invalid",
        }
    }

    fn message(&self, _: Reader<'_>) -> String {
        self.to_string()
    }
}

impl Kinded for RosterWarning {
    fn kind(&self) -> &'static str {
        match self {
            RosterWarning::TurnsOffWhatItDoesntOffer { .. } => "turns_off_what_it_doesnt_offer",
            RosterWarning::ChangesNothing { .. } => "changes_nothing",
        }
    }

    fn message(&self, _: Reader<'_>) -> String {
        self.to_string()
    }
}

impl Kinded for NoAccount {
    fn kind(&self) -> &'static str {
        match self {
            NoAccount::Unknown { .. } => "no_such_account",
            NoAccount::TurnedOff { .. } => "account_turned_off",
        }
    }

    fn message(&self, _: Reader<'_>) -> String {
        self.to_string()
    }
}
