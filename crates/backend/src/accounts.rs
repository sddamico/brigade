//! Each account's state file, which one process at a time changes. The rules
//! for what is in it are the domain's `limits`.

use crate::lock::{FileLock, try_lock, write_atomic};
use crate::settings::Settings;
pub use crate::stored::account::{read, written};
use brigade_domain::limits::{AccountState, At, Forgot};
use brigade_domain::names::AccountName;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

/// What `clear` did to an account's stored state.
#[derive(Debug, PartialEq)]
pub enum Cleared {
    Forgot(Forgot),
    /// The state couldn't be read, so a fresh one took its place.
    Replaced(Unreadable),
}

/// An account's state file that can't be used as it is.
#[derive(Clone, Debug, PartialEq)]
pub struct Unreadable {
    pub account: AccountName,
    pub file: PathBuf,
    pub error: String,
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "can't read the {} account's state in {}: {}",
            self.account,
            self.file.display(),
            self.error
        )
    }
}

/// Only one brigade process at a time reads and changes an account's state
/// or claims one of its slots.
fn lock(settings: &Settings, account: &AccountName) -> Result<FileLock, String> {
    crate::lock::lock(&accounts_dir(settings).join(format!("{account}.lock")))
}

/// The turn to read the account's quotas, held while it's read, so runs
/// waiting on one limit don't all read them at once. None while another
/// process has it.
pub(crate) fn turn_to_read_quotas(settings: &Settings, account: &AccountName) -> Result<Option<FileLock>, String> {
    try_lock(&accounts_dir(settings).join(format!("{account}.quotas.lock")))
}

/// The account's state as stored. An account with no file has the default
/// state, and so does one whose file another brigade version wrote.
pub(crate) fn load(settings: &Settings, account: &AccountName) -> Result<AccountState, Unreadable> {
    let file = state_file(settings, account);
    let unreadable = |error: &dyn fmt::Display| Unreadable {
        account: account.clone(),
        file: file.clone(),
        error: error.to_string(),
    };
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(AccountState::default()),
        Err(e) => return Err(unreadable(&e)),
    };
    read(&text).map_err(|e| unreadable(&e))
}

fn save(settings: &Settings, account: &AccountName, state: &AccountState) -> Result<(), String> {
    write_atomic(&state_file(settings, account), written(state).as_bytes())
}

/// Why an account's state couldn't be changed.
#[derive(Clone, Debug, PartialEq)]
pub enum ChangeError {
    Unreadable(Unreadable),
    /// Its file couldn't be locked or written.
    File(String),
}

impl fmt::Display for ChangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChangeError::Unreadable(unreadable) => unreadable.fmt(f),
            ChangeError::File(error) => f.write_str(error),
        }
    }
}

/// What an `update` came to.
#[derive(Debug, PartialEq)]
pub enum Update<T> {
    /// The state couldn't be locked or read, so the change never ran.
    NotRun(ChangeError),
    /// The change ran and what it changed, if anything, is in the file. With
    /// what the change returned.
    Saved(T),
    /// The change ran and returned `value`, but the file doesn't have it.
    Unsaved { value: T, error: String },
}

impl<T> Update<T> {
    /// What the change returned, for a caller that can only go on once the
    /// file has it.
    pub fn saved(self) -> Result<T, ChangeError> {
        match self {
            Update::Saved(value) => Ok(value),
            Update::NotRun(error) => Err(error),
            Update::Unsaved { error, .. } => Err(ChangeError::File(error)),
        }
    }
}

/// Changes an account's stored state in one step, under the account's lock:
/// loads it, runs `f` on it, and saves it if `f` changed it. Whatever must
/// not interleave with another process's change to the account, such as
/// taking one of its slots, goes in `f`.
pub fn update<T>(settings: &Settings, account: &AccountName, f: impl FnOnce(&mut AccountState) -> T) -> Update<T> {
    let locked = lock(settings, account)
        .map_err(ChangeError::File)
        .and_then(|lock| Ok((lock, load(settings, account).map_err(ChangeError::Unreadable)?)));
    match locked {
        Ok((_lock, state)) => change(settings, account, state, f),
        Err(error) => Update::NotRun(error),
    }
}

/// Runs `f` on the account's state, loaded under its lock, and saves the
/// state if `f` changed it.
fn change<T>(
    settings: &Settings,
    account: &AccountName,
    mut state: AccountState,
    f: impl FnOnce(&mut AccountState) -> T,
) -> Update<T> {
    let before = state.clone();
    let value = f(&mut state);
    if state == before {
        return Update::Saved(value);
    }
    match save(settings, account, &state) {
        Ok(()) => Update::Saved(value),
        Err(error) => Update::Unsaved { value, error },
    }
}

/// `AccountState::clear` on the account's stored state. It's also the way
/// out for a user whose state file can't be read, so that file is replaced
/// with a fresh state rather than reported as an error.
pub(crate) fn clear(settings: &Settings, account: &AccountName, at: At<'_>) -> Result<Cleared, String> {
    let _lock = lock(settings, account)?;
    match load(settings, account) {
        Ok(state) => change(settings, account, state, |state| state.clear(at))
            .saved()
            .map(Cleared::Forgot)
            .map_err(|error| error.to_string()),
        Err(unreadable) => save(settings, account, &AccountState::default()).map(|()| Cleared::Replaced(unreadable)),
    }
}

fn accounts_dir(settings: &Settings) -> PathBuf {
    settings.state_dir.join("accounts")
}

fn state_file(settings: &Settings, account: &AccountName) -> PathBuf {
    accounts_dir(settings).join(format!("{account}.json"))
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "a test writes its fixtures straight to its own directory"
)]
mod tests {
    use super::*;
    use crate::fixtures::named;
    use crate::settings::Probes;
    use crate::stored::account::STATE_VERSION;
    use crate::time::SystemClock;
    use brigade_domain::limits::{QuotaReading, Scope};
    use brigade_domain::run_id::RunId;
    use brigade_domain::vars::Env;
    use std::path::Path;
    use std::sync::Arc;

    fn going(_: &RunId) -> bool {
        true
    }

    fn at_going(now: u64) -> At<'static> {
        At::new(now, &going)
    }

    /// Settings under `dir`.
    fn settings(dir: &Path) -> Settings {
        let env = Env::from_pairs([("HOME", dir.to_str().unwrap())]);
        Settings::new(env, Probes::default(), Arc::new(SystemClock)).unwrap()
    }

    /// Stores a limit on the agy account, then breaks the file: a limit
    /// without the reset this version's limits have. Returns the file and
    /// what it now holds.
    fn unparseable_state(settings: &Settings) -> (PathBuf, String) {
        update(settings, &named("agy"), |state| {
            state.record_limit(&Scope::Account, "try again later", Some(9_000), 1_000);
        })
        .saved()
        .unwrap();
        let file = state_file(settings, &named("agy"));
        let broken = fs::read_to_string(&file).unwrap().replace("\"reset\"", "\"resets\"");
        fs::write(&file, &broken).unwrap();
        (file, broken)
    }

    #[test]
    fn a_state_file_that_doesnt_parse_is_an_error_not_an_account_with_no_limits() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let (file, broken) = unparseable_state(&settings);

        let unreadable = load(&settings, &named("agy")).unwrap_err();
        assert_eq!((unreadable.account.as_str(), &unreadable.file), ("agy", &file));
        assert!(
            unreadable
                .to_string()
                .starts_with(&format!("can't read the agy account's state in {}: ", file.display())),
            "{unreadable}"
        );
        assert!(
            matches!(
                update(&settings, &named("agy"), |state| state
                    .record_success("any-model", 2_000)),
                Update::NotRun(_)
            ),
            "a change would overwrite what the file holds"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), broken);
    }

    #[test]
    fn clearing_an_account_whose_state_cant_be_read_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let (file, _) = unparseable_state(&settings);

        let Ok(Cleared::Replaced(unreadable)) = clear(&settings, &named("agy"), at_going(2_000)) else {
            panic!("clear is the way out of a state file brigade can't read")
        };
        assert_eq!(unreadable.file, file);
        assert_eq!(load(&settings, &named("agy")), Ok(AccountState::default()));
        assert_eq!(
            clear(&settings, &named("agy"), at_going(2_000)),
            Ok(Cleared::Forgot(Forgot::default()))
        );
    }

    #[test]
    fn a_state_file_from_another_version_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let file = state_file(&settings, &named("agy"));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        // 0.12's state had no version, and limits of another shape.
        let old =
            r#"{"limit": {"since": 1000, "until": 9000, "retry_at": 9000, "backoff_secs": 1800, "message": "x"}}"#;
        fs::write(&file, old).unwrap();
        assert_eq!(load(&settings, &named("agy")), Ok(AccountState::default()));

        let newer = format!(r#"{{"version": {}, "limit": "something else"}}"#, STATE_VERSION + 1);
        fs::write(&file, newer).unwrap();
        assert_eq!(load(&settings, &named("agy")), Ok(AccountState::default()));
    }

    #[test]
    fn an_update_that_changes_nothing_writes_no_state() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        assert_eq!(
            update(&settings, &named("agy"), |state| state.clear(at_going(1_000))),
            Update::Saved(Forgot::default())
        );
        assert!(
            !state_file(&settings, &named("agy")).exists(),
            "an account nothing was recorded for gets no state file"
        );

        update(&settings, &named("agy"), |state| state.record_quotas(Vec::new(), 1_000))
            .saved()
            .unwrap();
        assert_eq!(
            load(&settings, &named("agy")).unwrap().quotas,
            Some(QuotaReading {
                read_at: 1_000,
                quotas: Vec::new()
            })
        );
    }

    #[test]
    fn a_state_file_that_cant_be_read_is_unreadable_not_empty() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        fs::create_dir_all(state_file(&settings, &named("agy"))).unwrap();
        assert!(load(&settings, &named("agy")).is_err(), "a limit in it would be missed");
    }

    #[test]
    fn stored_account_states_are_kept_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        fs::create_dir_all(accounts_dir(&settings)).unwrap();
        crate::stored_fixtures::assert_kept("account", |kept| {
            fs::write(state_file(&settings, &named("read")), kept).unwrap();
            save(&settings, &named("written"), &load(&settings, &named("read")).unwrap()).unwrap();
            fs::read(state_file(&settings, &named("written"))).unwrap()
        });
    }
}
