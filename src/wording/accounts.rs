use super::{Kinded, Reader};
use brigade_backend::accounts::{ChangeError, Unreadable};

impl Kinded for Unreadable {
    fn kind(&self) -> &'static str {
        "state"
    }

    fn message(&self, reader: Reader<'_>) -> String {
        let account = &self.account;
        let clear = match reader {
            Reader::Session { .. } => format!("The `clear_limits` tool with `\"account\": \"{account}\"`"),
            Reader::CommandLine => format!("`brigade capacity --clear {account}`"),
        };
        format!("{self}. {clear} replaces it, forgetting the account's limits")
    }
}

impl Kinded for ChangeError {
    fn kind(&self) -> &'static str {
        match self {
            ChangeError::Unreadable(unreadable) => unreadable.kind(),
            ChangeError::File(_) => "state",
        }
    }

    fn message(&self, reader: Reader<'_>) -> String {
        match self {
            ChangeError::Unreadable(unreadable) => unreadable.message(reader),
            ChangeError::File(error) => error.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::named;

    #[test]
    fn an_unreadable_state_names_the_clear_its_reader_can_make() {
        let unreadable = Unreadable {
            account: named("agy"),
            file: "/state/agy.json".into(),
            error: "expected value".into(),
        };
        assert_eq!(
            unreadable.to_string(),
            "can't read the agy account's state in /state/agy.json: expected value"
        );
        assert_eq!(
            unreadable.message(Reader::CommandLine),
            "can't read the agy account's state in /state/agy.json: expected value. `brigade capacity --clear \
             agy` replaces it, forgetting the account's limits"
        );
        assert_eq!(
            unreadable.message(Reader::Session { host: "Codex" }),
            "can't read the agy account's state in /state/agy.json: expected value. The `clear_limits` tool \
             with `\"account\": \"agy\"` replaces it, forgetting the account's limits"
        );
    }
}
