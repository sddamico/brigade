use super::{Kinded, Reader};
use brigade_backend::capacity::{ClearError, RefreshError, RefreshFailure, Refreshed};

impl Kinded for RefreshFailure {
    fn kind(&self) -> &'static str {
        match &self.error {
            RefreshError::Unread(error) => error.kind(),
            RefreshError::Unrecorded(_) => "unrecorded",
        }
    }

    fn message(&self, reader: Reader<'_>) -> String {
        let account = &self.account;
        let what = match self.what {
            Refreshed::Usage => format!("the {account} account's usage"),
            Refreshed::ServedModels => format!("which models the {account} account serves"),
        };
        match &self.error {
            RefreshError::Unread(error) => format!("couldn't read {what}: {}", error.message(reader)),
            RefreshError::Unrecorded(error) => {
                format!("read {what} but couldn't record it: {}", error.message(reader))
            }
        }
    }
}

impl Kinded for ClearError {
    fn kind(&self) -> &'static str {
        match self {
            ClearError::NoAccount(no_account) => no_account.kind(),
            ClearError::State(_) => "state",
        }
    }

    fn message(&self, reader: Reader<'_>) -> String {
        match self {
            ClearError::NoAccount(no_account) => no_account.message(reader),
            ClearError::State(error) => error.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::named;
    use brigade_backend::accounts::{ChangeError, Unreadable};
    use brigade_backend::usage::ReadError;
    use brigade_domain::vars::{NeededBy, UnsetVar, VarGap};

    #[test]
    fn a_refresh_that_read_but_couldnt_record_says_so() {
        let failure = |what, error| {
            RefreshFailure {
                account: named("agy"),
                what,
                error,
            }
            .message(Reader::CommandLine)
        };
        assert_eq!(
            failure(
                Refreshed::Usage,
                RefreshError::Unrecorded(ChangeError::File("can't write the file".into()))
            ),
            "read the agy account's usage but couldn't record it: can't write the file"
        );
        assert_eq!(
            failure(
                Refreshed::ServedModels,
                RefreshError::Unread(ReadError::NoModels {
                    url: "http://models.invalid".into()
                })
            ),
            "couldn't read which models the agy account serves: http://models.invalid listed no models"
        );
    }

    #[test]
    fn a_refresh_an_unset_variable_stops_says_what_it_didnt_read() {
        let failure = RefreshFailure {
            account: named("agy"),
            what: Refreshed::Usage,
            error: RefreshError::Unread(ReadError::Unset(UnsetVar {
                name: "AGY_HOME".into(),
                needed_by: NeededBy::Account(named("agy")),
                gap: VarGap::Unset,
            })),
        };
        assert_eq!(
            failure.message(Reader::CommandLine),
            "couldn't read the agy account's usage: the agy account needs $AGY_HOME, which isn't set"
        );
        assert_eq!(
            failure.message(Reader::Session { host: "Codex" }),
            "couldn't read the agy account's usage: the agy account needs $AGY_HOME, which isn't set in the \
             environment Codex gave brigade's MCP server, so write the value into the roster"
        );
    }

    #[test]
    fn an_unrecorded_refresh_over_an_unreadable_state_names_the_readers_clear() {
        let failure = RefreshFailure {
            account: named("agy"),
            what: Refreshed::Usage,
            error: RefreshError::Unrecorded(ChangeError::Unreadable(Unreadable {
                account: named("agy"),
                file: "/state/agy.json".into(),
                error: "expected value".into(),
            })),
        };
        assert_eq!(
            failure.message(Reader::CommandLine),
            "read the agy account's usage but couldn't record it: can't read the agy account's state in \
             /state/agy.json: expected value. `brigade capacity --clear agy` replaces it, forgetting the \
             account's limits"
        );
        assert_eq!(
            failure.message(Reader::Session { host: "Codex" }),
            "read the agy account's usage but couldn't record it: can't read the agy account's state in \
             /state/agy.json: expected value. The `clear_limits` tool with `\"account\": \"agy\"` replaces it, \
             forgetting the account's limits"
        );
    }
}
