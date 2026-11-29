//! What brigade remembers about each account between runs: whether it's
//! limited and until when, and how close the harness last said it was to a
//! limit. Runs on a limited account end or wait without spending a call.

use crate::lock::{FileLock, write_atomic};
use crate::run_id::RunId;
use crate::settings::Settings;
use crate::time::{local_date, local_epoch, next_local};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

/// How long an account whose harness gave no reset time counts as limited
/// before brigade lets one run try it again. Each try that's limited too
/// doubles it, up to the cap.
const FIRST_BACKOFF_SECS: u64 = 30 * 60;
const MAX_BACKOFF_SECS: u64 = 8 * 60 * 60;

/// The format of an account's state file. State another version wrote is
/// dropped, not read, so a change to these types needs a new number and no
/// migration.
pub const STATE_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountState {
    pub version: u32,
    /// A limit on the whole account, which only a harness that says so sets:
    /// Claude Code's five-hour and seven-day windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<Limit>,
    /// Limits on one model, by model id. Usage can run out for one model and
    /// not another, as when agy credits still cover a cheaper model.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, Limit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// The quotas the harness last reported; None until brigade is asked to
    /// read them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quotas: Option<QuotaReading>,
    /// The models the account's server said it had loaded, when last asked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub serving: Vec<String>,
}

impl Default for AccountState {
    fn default() -> AccountState {
        AccountState {
            version: STATE_VERSION,
            limit: None,
            models: BTreeMap::new(),
            usage: None,
            quotas: None,
            serving: Vec::new(),
        }
    }
}

/// An account's quotas as its harness reported them at `read_at`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuotaReading {
    pub read_at: u64,
    pub quotas: Vec<Quota>,
}

/// What a limit is on: the whole account, or one model on it. Written as
/// the model, and left out for the whole account.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(from = "Option<String>", into = "Option<String>")]
pub enum Scope {
    #[default]
    Account,
    Model(String),
}

impl Scope {
    pub fn is_account(&self) -> bool {
        *self == Scope::Account
    }
}

impl From<Option<String>> for Scope {
    fn from(model: Option<String>) -> Scope {
        model.map_or(Scope::Account, Scope::Model)
    }
}

impl From<Scope> for Option<String> {
    fn from(scope: Scope) -> Option<String> {
        match scope {
            Scope::Account => None,
            Scope::Model(model) => Some(model),
        }
    }
}

/// The models a quota covers. Written as the list of them, and left out
/// when it covers every model on the account.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "Option<Vec<String>>", into = "Option<Vec<String>>")]
pub enum Covers {
    #[default]
    All,
    /// By the harness's names for them.
    Models(Vec<String>),
}

impl Covers {
    pub fn is_all(&self) -> bool {
        *self == Covers::All
    }

    pub fn includes(&self, model: &str) -> bool {
        let model = comparable(model);
        match self {
            Covers::All => true,
            Covers::Models(models) => models.iter().any(|m| {
                let m = comparable(m);
                model == m || model.contains(&m)
            }),
        }
    }

    /// What a quota covering these models limits, for a run on `model`.
    fn scope(&self, model: &str) -> Scope {
        match self {
            Covers::All => Scope::Account,
            Covers::Models(_) => Scope::Model(model.to_string()),
        }
    }
}

impl From<Option<Vec<String>>> for Covers {
    fn from(models: Option<Vec<String>>) -> Covers {
        models.map_or(Covers::All, Covers::Models)
    }
}

impl From<Covers> for Option<Vec<String>> {
    fn from(covers: Covers) -> Option<Vec<String>> {
        match covers {
            Covers::All => None,
            Covers::Models(models) => Some(models),
        }
    }
}

/// The length of a quota's window, as the harness gave it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Window {
    Minutes(u64),
    /// The harness's own word for it, such as agy's "weekly".
    Named(String),
    /// The harness gave none apart from the quota's name.
    #[default]
    Unnamed,
}

impl Window {
    pub fn is_unnamed(&self) -> bool {
        *self == Window::Unnamed
    }
}

/// A usage window a set of models on an account share, as the harness reports
/// it: Claude Code's weekly windows, agy's model groups, Codex's five-hour and
/// weekly limits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Quota {
    /// The harness's name for the window, model group or limit.
    pub name: String,
    #[serde(default, skip_serializing_if = "Window::is_unnamed")]
    pub window: Window,
    /// The share of the window used, from 0 to 1.
    pub used: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    #[serde(rename = "models", default, skip_serializing_if = "Covers::is_all")]
    pub covers: Covers,
}

impl Quota {
    /// When a used-up quota stops holding runs back: when it resets, or when
    /// the harness gave no reset time, a backoff after brigade read it. None
    /// for one that has room or holds nothing any more.
    fn lifts(&self, read_at: u64, now: u64) -> Option<Lifts> {
        let (lifts, at) = match self.resets_at {
            Some(at) => (Lifts::Until(at), at),
            None => {
                let at = read_at + FIRST_BACKOFF_SECS;
                (Lifts::RetryAt(at), at)
            }
        };
        (self.used >= 1.0 && at > now).then_some(lifts)
    }

    /// The limit a used-up quota puts on `scope`, while it holds runs back.
    fn hold(&self, scope: Scope, read_at: u64, now: u64) -> Option<LimitInEffect> {
        Some(LimitInEffect {
            scope,
            since: read_at,
            cause: Cause::Quota(UsedUp {
                name: self.name.clone(),
                window: self.window.clone(),
            }),
            lifts: self.lifts(read_at, now)?,
        })
    }
}

/// Harnesses spell one model differently in different places: agy's "Claude
/// Opus 5.5" is its `claude-opus-5-5`, and its "Gemini 3.8 Flash" is
/// `gemini-3.8-flash`.
fn comparable(name: &str) -> String {
    name.to_lowercase().replace(['.', ' ', '_'], "-")
}

/// Whether a run on a route would start now, and if not, what holds it back.
#[derive(Clone, Debug, PartialEq)]
pub enum Availability {
    Free,
    /// Its account is running as many runs as it takes.
    Full,
    Limited(LimitInEffect),
}

/// A limit or used-up quota holding runs back now.
#[derive(Clone, Debug, PartialEq)]
pub struct LimitInEffect {
    pub scope: Scope,
    pub since: u64,
    pub cause: Cause,
    pub lifts: Lifts,
}

/// What a limit in effect comes from. Written as `message` or `quota`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// A limit a run hit, in the harness's own words.
    Message(String),
    /// A quota the harness reported as used up when brigade read it.
    Quota(UsedUp),
}

/// The quota a limit in effect comes from, by the harness's name for it and
/// its window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsedUp {
    pub name: String,
    #[serde(default, skip_serializing_if = "Window::is_unnamed")]
    pub window: Window,
}

/// When a limit in effect lets runs through again, as far as brigade knows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifts {
    /// When the harness said it resets.
    Until(u64),
    /// With no reset time, when brigade lets one run try it again.
    RetryAt(u64),
    /// The run trying it now that its backoff ran out. Brigade holds the rest
    /// until that run ends.
    Probe(RunId),
}

impl Lifts {
    /// The harness's reset time, if it gave one.
    pub fn until(&self) -> Option<u64> {
        match self {
            Lifts::Until(at) => Some(*at),
            Lifts::RetryAt(_) | Lifts::Probe(_) => None,
        }
    }
}

/// How many limits and used-up quotas a clear forgot.
#[derive(Debug, PartialEq)]
pub struct Forgot {
    pub limits: usize,
    pub quotas: usize,
}

/// What `clear` did to an account's stored state.
#[derive(Debug, PartialEq)]
pub enum Cleared {
    Forgot(Forgot),
    /// The state couldn't be read, so a fresh one took its place.
    Replaced(Unreadable),
}

/// An account's state file that can't be used as it is.
#[derive(Debug, PartialEq)]
pub struct Unreadable {
    pub account: String,
    pub file: PathBuf,
    pub error: String,
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Unreadable { account, file, error } = self;
        write!(
            f,
            "can't read the {account} account's state in {}: {error}. `brigade capacity --clear {account}` \
             replaces it, forgetting the account's limits",
            file.display()
        )
    }
}

impl From<Unreadable> for String {
    fn from(unreadable: Unreadable) -> String {
        unreadable.to_string()
    }
}

impl AccountState {
    /// The quotas as last read, less any that have reset since: their use then
    /// says nothing about now.
    pub fn current_quotas(&self, now: u64) -> Vec<Quota> {
        self.quotas
            .iter()
            .flat_map(|reading| &reading.quotas)
            .filter(|q| q.resets_at.is_none_or(|resets| resets > now))
            .cloned()
            .collect()
    }

    /// Whether a run on `model` would start now: held by a limit on the
    /// account, then one on the model, then a used-up quota covering it, and
    /// otherwise full once the account has `max_runs` running. `asking` is the
    /// run that asks, which a probe it is itself doesn't hold back; readers
    /// that aren't a run pass None. `running` counts the account's running
    /// runs, which reads every run, so it's only called for an account with
    /// `max_runs`.
    pub fn availability(
        &self,
        model: &str,
        asking: Option<&RunId>,
        running: &dyn Fn() -> usize,
        max_runs: Option<u32>,
        now: u64,
        alive: &dyn Fn(&RunId) -> bool,
    ) -> Availability {
        let on_account = self.limit.as_ref().map(|limit| (limit, Scope::Account));
        let on_model = self
            .models
            .get(model)
            .map(|limit| (limit, Scope::Model(model.to_string())));
        on_account
            .into_iter()
            .chain(on_model)
            .find_map(|(limit, scope)| limit.hold(scope, asking, now, alive))
            .or_else(|| {
                self.used_up(now, |quota| {
                    quota.covers.includes(model).then(|| quota.covers.scope(model))
                })
                .next()
            })
            .map_or_else(
                || match max_runs {
                    Some(max) if running() >= max as usize => Availability::Full,
                    _ => Availability::Free,
                },
                Availability::Limited,
            )
    }

    /// The limit holding the whole account back now, if one does: its own, or
    /// a used-up quota on every model.
    pub fn account_limit(&self, now: u64, alive: &dyn Fn(&RunId) -> bool) -> Option<LimitInEffect> {
        self.limit
            .as_ref()
            .and_then(|limit| limit.hold(Scope::Account, None, now, alive))
            .or_else(|| {
                self.used_up(now, |quota| quota.covers.is_all().then_some(Scope::Account))
                    .next()
            })
    }

    /// Each used-up quota still holding runs back, as the limit it puts on
    /// the scope `on` gives it; a quota `on` gives none is left out.
    fn used_up<'a>(
        &'a self,
        now: u64,
        on: impl Fn(&Quota) -> Option<Scope> + 'a,
    ) -> impl Iterator<Item = LimitInEffect> + 'a {
        self.quotas
            .iter()
            .flat_map(|reading| reading.quotas.iter().map(|quota| (quota, reading.read_at)))
            .filter_map(move |(quota, read_at)| quota.hold(on(quota)?, read_at, now))
    }

    /// Marks `run` as the probe of each backoff limit on `model` or the
    /// account that has run out, so other runs wait for how it goes. For a
    /// caller that got `Free` and starts.
    pub fn claim_probe(&mut self, model: &str, run: &RunId, now: u64) {
        for limit in self.limit.iter_mut().chain(self.models.get_mut(model)) {
            if let Reset::Backoff { retry_at, probe, .. } = &mut limit.reset
                && now >= *retry_at
            {
                *probe = Some(run.clone());
            }
        }
    }

    /// Lets go of every limit `run` was probing, once its attempt has ended,
    /// so the next run may try them.
    pub fn release_probe(&mut self, run: &RunId) {
        for limit in self.limit.iter_mut().chain(self.models.values_mut()) {
            if let Reset::Backoff { probe, .. } = &mut limit.reset
                && probe.as_ref() == Some(run)
            {
                *probe = None;
            }
        }
    }

    /// Every limit and used-up quota holding runs back now, each judged on its
    /// own scope, so one on the account doesn't hide one on a model: the
    /// account's limit, each model's limit, and each used-up quota, on the
    /// whole account or on each of `models` it covers.
    pub fn in_effect<'a>(
        &self,
        models: impl IntoIterator<Item = &'a str>,
        now: u64,
        alive: &dyn Fn(&RunId) -> bool,
    ) -> Vec<LimitInEffect> {
        let on_account = self.limit.as_ref().map(|limit| (limit, Scope::Account));
        let on_models = self
            .models
            .iter()
            .map(|(model, limit)| (limit, Scope::Model(model.clone())));
        let mut held: Vec<LimitInEffect> = on_account
            .into_iter()
            .chain(on_models)
            .filter_map(|(limit, scope)| limit.hold(scope, None, now, alive))
            .collect();
        held.extend(self.used_up(now, |quota| quota.covers.is_all().then_some(Scope::Account)));
        for model in models {
            held.extend(self.used_up(now, |quota| match &quota.covers {
                Covers::All => None,
                covers => covers.includes(model).then(|| covers.scope(model)),
            }));
        }
        held
    }

    /// Records that a run hit a usage limit on `scope`, and returns it as it
    /// now holds runs back. `until` is the harness's reset time, later than
    /// `now`, if it gave one.
    pub fn record_limit(&mut self, scope: &Scope, message: &str, until: Option<u64>, now: u64) -> LimitInEffect {
        let previous = match scope {
            Scope::Account => self.limit.as_ref(),
            Scope::Model(model) => self.models.get(model),
        };
        let first = Reset::Backoff {
            retry_at: now + FIRST_BACKOFF_SECS,
            secs: FIRST_BACKOFF_SECS,
            probe: None,
        };
        let reset = match (until, previous.map(|limit| &limit.reset)) {
            (Some(until), _) => Reset::At(until),
            // The one run let through after the backoff was limited too.
            (None, Some(Reset::Backoff { retry_at, secs, .. })) if now >= *retry_at => {
                let secs = (secs * 2).min(MAX_BACKOFF_SECS);
                Reset::Backoff {
                    retry_at: now + secs,
                    secs,
                    probe: None,
                }
            }
            // Runs already going when the limit hit find it too; they don't
            // move the retry.
            (None, Some(Reset::Backoff { retry_at, secs, .. })) => Reset::Backoff {
                retry_at: *retry_at,
                secs: *secs,
                probe: None,
            },
            // A hit with no reset time may be another limit on the same
            // scope, as Claude Code's seven-day window is while its
            // five-hour one waits to reset. So the earlier reset time stays,
            // but as the end of a backoff: one run tries before the rest go.
            (None, Some(Reset::At(at))) if now < *at => Reset::Backoff {
                retry_at: *at,
                secs: FIRST_BACKOFF_SECS,
                probe: None,
            },
            (None, _) => first,
        };
        let limit = Limit {
            since: previous.map_or(now, |limit| limit.since),
            message: message.to_string(),
            reset,
        };
        let in_effect = LimitInEffect {
            scope: scope.clone(),
            since: limit.since,
            cause: Cause::Message(limit.message.clone()),
            lifts: limit.reset.lifts(),
        };
        match scope {
            Scope::Account => self.limit = Some(limit),
            Scope::Model(model) => {
                self.models.insert(model.clone(), limit);
            }
        }
        in_effect
    }

    /// Records that a run on `model` got through, so neither it nor the
    /// account is limited.
    pub fn record_success(&mut self, model: &str) {
        self.limit = None;
        self.models.remove(model);
    }

    pub fn record_quotas(&mut self, quotas: Vec<Quota>, now: u64) {
        self.quotas = Some(QuotaReading { read_at: now, quotas });
    }

    /// Forgets every limit and every used-up quota still holding runs back,
    /// for a user who knows they're over, such as agy credits topped up.
    pub fn clear(&mut self, now: u64) -> Forgot {
        let limits = usize::from(self.limit.take().is_some()) + self.models.len();
        self.models.clear();
        let quotas = self.quotas.as_mut().map_or(0, |reading| {
            let read = reading.quotas.len();
            let read_at = reading.read_at;
            reading.quotas.retain(|q| q.lifts(read_at, now).is_none());
            read - reading.quotas.len()
        });
        Forgot { limits, quotas }
    }
}

/// A usage limit a run hit, as brigade remembers it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limit {
    pub since: u64,
    /// The harness's own message about the limit.
    pub message: String,
    pub reset: Reset,
}

/// When a limit stops holding runs back.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reset {
    /// When the harness said the limit resets.
    At(u64),
    /// The harness gave no reset time, so brigade backs off for `secs` and
    /// then lets one run, the probe, try the limit.
    Backoff {
        retry_at: u64,
        secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        probe: Option<RunId>,
    },
}

impl Reset {
    /// When the limit lets go, with no run trying it.
    fn at(&self) -> u64 {
        match self {
            Reset::At(at) | Reset::Backoff { retry_at: at, .. } => *at,
        }
    }

    fn lifts(&self) -> Lifts {
        match self {
            Reset::At(at) => Lifts::Until(*at),
            Reset::Backoff { retry_at, .. } => Lifts::RetryAt(*retry_at),
        }
    }
}

impl Limit {
    /// The limit as it holds a run on `scope` back, if it does: until it
    /// frees up, and after a backoff runs out, while another run that's
    /// still going tries it.
    fn hold(
        &self,
        scope: Scope,
        asking: Option<&RunId>,
        now: u64,
        alive: &dyn Fn(&RunId) -> bool,
    ) -> Option<LimitInEffect> {
        let lifts = match &self.reset {
            reset if now < reset.at() => reset.lifts(),
            Reset::Backoff { probe: Some(probe), .. } if Some(probe) != asking && alive(probe) => {
                Lifts::Probe(probe.clone())
            }
            _ => return None,
        };
        Some(LimitInEffect {
            scope,
            since: self.since,
            cause: Cause::Message(self.message.clone()),
            lifts,
        })
    }
}

/// The harness's latest word on how much of a limit window the account has
/// used, which only Claude Code reports with every run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub at: u64,
    /// The harness's status: allowed, allowed_warning or rejected.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

/// Only one brigade process at a time reads and changes an account's state
/// or claims one of its slots.
fn lock(settings: &Settings, account: &str) -> Result<FileLock, String> {
    crate::lock::lock(&accounts_dir(settings).join(format!("{account}.lock")))
}

/// The account's state as stored. An account with no file has the default
/// state, and so does one whose file another brigade version wrote.
pub fn load(settings: &Settings, account: &str) -> Result<AccountState, Unreadable> {
    let file = state_file(settings, account);
    let unreadable = |error: &dyn fmt::Display| Unreadable {
        account: account.to_string(),
        file: file.clone(),
        error: error.to_string(),
    };
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(AccountState::default()),
        Err(e) => return Err(unreadable(&e)),
    };
    #[derive(Deserialize)]
    struct Versioned {
        version: Option<u32>,
    }
    match serde_json::from_str::<Versioned>(&text)
        .map_err(|e| unreadable(&e))?
        .version
    {
        Some(STATE_VERSION) => serde_json::from_str(&text).map_err(|e| unreadable(&e)),
        _ => Ok(AccountState::default()),
    }
}

/// The accounts brigade has state for.
pub fn known(settings: &Settings) -> Vec<String> {
    let Ok(entries) = fs::read_dir(accounts_dir(settings)) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(String::from))
        .collect();
    names.sort();
    names
}

fn save(settings: &Settings, account: &str, state: &AccountState) -> Result<(), String> {
    write_atomic(
        &state_file(settings, account),
        &serde_json::to_vec_pretty(state).expect("states serialize"),
    )
}

/// What an `update` came to.
#[derive(Debug, PartialEq)]
pub enum Update<T> {
    /// The state couldn't be locked or read, so the change never ran.
    NotRun(String),
    /// The change ran and what it changed, if anything, is in the file. With
    /// what the change returned.
    Saved(T),
    /// The change ran and returned `value`, but the file doesn't have it.
    Unsaved { value: T, error: String },
}

impl<T> Update<T> {
    /// What the change returned, for a caller that can only go on once the
    /// file has it.
    pub fn saved(self) -> Result<T, String> {
        match self {
            Update::Saved(value) => Ok(value),
            Update::NotRun(error) | Update::Unsaved { error, .. } => Err(error),
        }
    }
}

/// Changes an account's stored state in one step, under the account's lock:
/// loads it, runs `f` on it, and saves it if `f` changed it. Whatever must
/// not interleave with another process's change to the account, such as
/// taking one of its slots, goes in `f`.
pub fn update<T>(settings: &Settings, account: &str, f: impl FnOnce(&mut AccountState) -> T) -> Update<T> {
    let locked = lock(settings, account).and_then(|lock| Ok((lock, load(settings, account)?)));
    match locked {
        Ok((_lock, state)) => change(settings, account, state, f),
        Err(error) => Update::NotRun(error),
    }
}

/// Runs `f` on the account's state, loaded under its lock, and saves the
/// state if `f` changed it.
fn change<T>(
    settings: &Settings,
    account: &str,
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
pub fn clear(settings: &Settings, account: &str, now: u64) -> Result<Cleared, String> {
    let _lock = lock(settings, account)?;
    match load(settings, account) {
        Ok(state) => change(settings, account, state, |state| state.clear(now))
            .saved()
            .map(Cleared::Forgot),
        Err(unreadable) => save(settings, account, &AccountState::default()).map(|()| Cleared::Replaced(unreadable)),
    }
}

fn accounts_dir(settings: &Settings) -> PathBuf {
    settings.state_dir.join("accounts")
}

fn state_file(settings: &Settings, account: &str) -> PathBuf {
    accounts_dir(settings).join(format!("{account}.json"))
}

/// Codex's "try again at Nov 28th, 2026 1:26 AM.", in local time. A reset
/// later the same day comes without the date ("try again at 1:26 AM."), which
/// is the next time that clock time comes round, at `now` or after.
pub fn reset_in_message(message: &str, now: u64) -> Option<u64> {
    let at = message.split("try again at ").nth(1)?;
    let words: Vec<&str> = at.split_whitespace().take(5).collect();
    if let [clock, meridiem, ..] = words.as_slice()
        && let Some((hour, minute)) = clock_time(clock, meridiem)
    {
        return next_local(hour, minute, now);
    }
    let [month, day, year, clock, meridiem] = words.as_slice() else {
        return None;
    };
    let month = month_index(month)?;
    let day: i32 = day
        .trim_end_matches(',')
        .trim_end_matches(|c: char| c.is_alphabetic())
        .parse()
        .ok()?;
    let year: i32 = year.parse().ok()?;
    let (hour, minute) = clock_time(clock, meridiem)?;
    local_epoch(year, month, day, hour, minute)
}

/// "1:26" and "AM." as a 24-hour (hour, minute).
fn clock_time(clock: &str, meridiem: &str) -> Option<(i32, i32)> {
    let (hour, minute) = clock.split_once(':')?;
    let (hour, minute): (i32, i32) = (hour.parse().ok()?, minute.parse().ok()?);
    match meridiem.trim_end_matches('.') {
        "AM" => Some((hour % 12, minute)),
        "PM" => Some((hour % 12 + 12, minute)),
        _ => None,
    }
}

/// When a Claude Code `/usage` window resets: "Dec 2, 2am (America/New_York)",
/// or just "3:30pm (...)" for later today. The zone is the machine's own, which
/// is the one Claude Code reports in; `local_zone` names it when known.
pub fn claude_reset(when: &str, now: u64, local_zone: Option<&str>) -> Option<u64> {
    let (when, zone) = match when.split_once(" (") {
        Some((when, zone)) => (when.trim(), zone.split(')').next()),
        None => (when.trim(), None),
    };
    // brigade reads times in this machine's zone; one given in another zone
    // would be off by the difference, so it isn't used.
    if let (Some(zone), Some(local)) = (zone, local_zone)
        && zone != local
    {
        return None;
    }
    let (date, clock) = match when.rsplit_once(", ") {
        Some((date, clock)) => (Some(date), clock),
        None => (None, when),
    };
    let clock = clock.to_lowercase();
    let (time, meridiem) = clock.split_at(clock.len().checked_sub(2)?);
    let (hour, minute) = match time.split_once(':') {
        Some((h, m)) => (h.parse::<i32>().ok()?, m.parse::<i32>().ok()?),
        None => (time.parse::<i32>().ok()?, 0),
    };
    let hour = match meridiem {
        "am" => hour % 12,
        "pm" => hour % 12 + 12,
        _ => return None,
    };
    let Some(date) = date else {
        return next_local(hour, minute, now);
    };
    let (month, day) = date.split_once(' ')?;
    let (month, day) = (month_index(month)?, day.parse().ok()?);
    let (year, ..) = local_date(now);
    let at = local_epoch(year, month, day, hour, minute)?;
    if at < now {
        // A date that's already past is next year's.
        local_epoch(year + 1, month, day, hour, minute)
    } else {
        Some(at)
    }
}

fn month_index(name: &str) -> Option<i32> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    MONTHS.iter().position(|m| name.starts_with(m)).map(|i| i as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{local_epoch_for_tests, local_time, utc_epoch};

    use crate::settings::test_settings as settings;

    #[test]
    fn reads_codexs_reset_time_as_local_time() {
        let message = "You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at Nov 27th, 2026 12:09 AM.";
        let now = local_epoch_for_tests(2026, 10, 26, 23, 0);
        let at = reset_in_message(message, now).unwrap();
        assert_eq!(local_time(at)[..16], *"2026-11-27 00:09");
        let pm = reset_in_message("try again at Mar 3rd, 2027 1:05 PM.", now).unwrap();
        assert_eq!(local_time(pm)[..16], *"2027-03-03 13:05");
        assert_eq!(
            reset_in_message("You've hit your session limit · resets 1am", now),
            None
        );
        // Later the same day, Codex leaves the date out.
        let later = reset_in_message("purchase more credits or try again at 11:40 PM.", now).unwrap();
        assert_eq!(local_time(later)[..16], *"2026-11-26 23:40");
        let tomorrow = reset_in_message("or try again at 1:26 AM.", now).unwrap();
        assert_eq!(local_time(tomorrow)[..16], *"2026-11-27 01:26");
    }

    fn going(_: &RunId) -> bool {
        true
    }

    fn ended(_: &RunId) -> bool {
        false
    }

    /// `neon-1` as the run id `neon-000001`.
    fn run(short: &str) -> RunId {
        let (agent, n) = short.rsplit_once('-').unwrap();
        RunId::parse(&format!("{agent}-{n:0>6}")).unwrap()
    }

    fn model(name: &str) -> Scope {
        Scope::Model(name.into())
    }

    fn backoff(retry_at: u64, probe: Option<&str>) -> Limit {
        Limit {
            since: 0,
            message: "credits too low".into(),
            reset: Reset::Backoff {
                retry_at,
                secs: FIRST_BACKOFF_SECS,
                probe: probe.map(run),
            },
        }
    }

    fn reset_at(until: u64) -> Limit {
        Limit {
            since: 0,
            message: "try again later".into(),
            reset: Reset::At(until),
        }
    }

    fn quota(name: &str, used: f64, resets_at: Option<u64>, covers: Covers) -> Quota {
        Quota {
            name: name.into(),
            window: Window::Named("weekly".into()),
            used,
            resets_at,
            covers,
        }
    }

    /// A quota named `name` with the window `quota` gives it, as a cause.
    fn used_up(name: &str) -> Cause {
        Cause::Quota(UsedUp {
            name: name.into(),
            window: Window::Named("weekly".into()),
        })
    }

    fn read_at_1000(quotas: Vec<Quota>) -> Option<QuotaReading> {
        Some(QuotaReading { read_at: 1_000, quotas })
    }

    fn quotas(state: &AccountState) -> &[Quota] {
        &state.quotas.as_ref().unwrap().quotas
    }

    fn covering(models: &[&str]) -> Covers {
        Covers::Models(models.iter().map(|m| m.to_string()).collect())
    }

    /// A run on `model` with no `max_runs` to count against, as a reader
    /// that isn't a run sees it.
    fn available(state: &AccountState, model: &str, now: u64) -> Availability {
        state.availability(model, None, &|| 0, None, now, &going)
    }

    fn held(scope: Scope, limit: &Limit, lifts: Lifts) -> Availability {
        Availability::Limited(LimitInEffect {
            scope,
            since: limit.since,
            cause: Cause::Message(limit.message.clone()),
            lifts,
        })
    }

    #[test]
    fn a_limit_hit_again_after_its_backoff_doubles_the_backoff_up_to_the_cap() {
        let mut state = AccountState::default();
        let hydrogen = model("hydrogen");
        let first = state.record_limit(&hydrogen, "credits too low", None, 1_000);
        assert_eq!(first.lifts, Lifts::RetryAt(1_000 + FIRST_BACKOFF_SECS));

        let mut hit_at = 1_000;
        let mut secs = FIRST_BACKOFF_SECS;
        while secs < MAX_BACKOFF_SECS {
            // The probe let through once the backoff ran out is limited too.
            hit_at += secs;
            secs = (secs * 2).min(MAX_BACKOFF_SECS);
            let again = state.record_limit(&hydrogen, "credits too low", None, hit_at);
            assert_eq!((again.lifts, again.since), (Lifts::RetryAt(hit_at + secs), 1_000));
        }
        hit_at += secs;
        let capped = state.record_limit(&hydrogen, "credits too low", None, hit_at);
        assert_eq!(capped.lifts, Lifts::RetryAt(hit_at + MAX_BACKOFF_SECS));

        assert_eq!(
            available(&state, "hydrogen", hit_at),
            Availability::Limited(capped),
            "the limit holds the model as it was recorded"
        );
        assert_eq!(
            available(&state, "neon", hit_at),
            Availability::Free,
            "other models aren't limited"
        );
        state.record_success("hydrogen");
        assert_eq!(available(&state, "hydrogen", hit_at), Availability::Free);
    }

    #[test]
    fn a_limit_with_a_reset_time_has_no_backoff() {
        let mut state = AccountState::default();
        let recorded = state.record_limit(&Scope::Account, "try again later", Some(9_000), 1_000);
        assert_eq!(recorded.lifts, Lifts::Until(9_000));
        assert_eq!(state.limit.as_ref().unwrap().reset, Reset::At(9_000));

        state.claim_probe("any-model", &run("neon-1"), 9_500);
        assert_eq!(
            state.limit.as_ref().unwrap().reset,
            Reset::At(9_000),
            "with a reset time, no run has to try it first"
        );
        assert_eq!(available(&state, "any-model", 8_999), Availability::Limited(recorded));
        assert_eq!(available(&state, "any-model", 9_000), Availability::Free);
    }

    #[test]
    fn a_run_already_going_when_the_limit_hit_doesnt_move_the_retry() {
        let mut state = AccountState::default();
        let hydrogen = model("hydrogen");
        let first = state.record_limit(&hydrogen, "credits too low", None, 1_000);
        let second = state.record_limit(&hydrogen, "credits still too low", None, 1_500);
        assert_eq!(second.lifts, first.lifts);
        assert_eq!(second.cause, Cause::Message("credits still too low".into()));
    }

    #[test]
    fn a_hit_with_no_reset_time_keeps_an_earlier_reset_time_but_lets_one_run_try_first() {
        let mut state = AccountState::default();
        state.record_limit(&Scope::Account, "session limit, resets 1am", Some(9_000), 1_000);
        // It may be the same limit, or another on the same scope that the
        // earlier reset won't lift.
        let later = state.record_limit(&Scope::Account, "weekly limit", None, 1_500);
        assert_eq!(later.lifts, Lifts::RetryAt(9_000));

        state.claim_probe("any-model", &run("opus-1"), 9_000);
        assert!(
            matches!(
                state.availability("any-model", Some(&run("opus-2")), &|| 0, None, 9_000, &going),
                Availability::Limited(LimitInEffect {
                    lifts: Lifts::Probe(_),
                    ..
                })
            ),
            "the rest wait for the run trying it"
        );
        // That run is limited too.
        let again = state.record_limit(&Scope::Account, "weekly limit", None, 9_100);
        assert_eq!(again.lifts, Lifts::RetryAt(9_100 + FIRST_BACKOFF_SECS * 2));
    }

    #[test]
    fn a_limit_with_a_reset_time_frees_up_when_it_passes() {
        let state = AccountState {
            limit: Some(reset_at(9_000)),
            ..AccountState::default()
        };
        let limited = held(Scope::Account, &reset_at(9_000), Lifts::Until(9_000));
        assert_eq!(available(&state, "any-model", 8_999), limited);
        assert_eq!(
            state.account_limit(8_999, &going).map(Availability::Limited),
            Some(limited)
        );
        assert_eq!(available(&state, "any-model", 9_000), Availability::Free);
        assert_eq!(state.account_limit(9_000, &going), None);
    }

    #[test]
    fn a_run_is_held_while_another_run_probes_a_backoff_that_ran_out() {
        let limit = backoff(1_000, Some("neon-1"));
        let state = AccountState {
            models: BTreeMap::from([("neon".to_string(), limit.clone())]),
            ..AccountState::default()
        };
        let probing = held(model("neon"), &limit, Lifts::Probe(run("neon-1")));
        let asked_by = |asking: Option<&str>, alive: &dyn Fn(&RunId) -> bool| {
            state.availability("neon", asking.map(run).as_ref(), &|| 0, None, 2_000, alive)
        };
        assert_eq!(asked_by(Some("neon-2"), &going), probing);
        assert_eq!(
            asked_by(None, &going),
            probing,
            "a reader that isn't a run sees the probe too"
        );
        assert_eq!(
            asked_by(Some("neon-1"), &going),
            Availability::Free,
            "the probe itself goes ahead"
        );
        assert_eq!(
            asked_by(Some("neon-2"), &ended),
            Availability::Free,
            "a probe that ended without saying how it went holds nothing"
        );
        assert_eq!(state.account_limit(2_000, &going), None);
    }

    #[test]
    fn a_limited_account_is_limited_before_it_is_full() {
        let state = AccountState {
            limit: Some(reset_at(5_000)),
            ..AccountState::default()
        };
        assert!(matches!(
            state.availability("any-model", None, &|| 2, Some(2), 1_000, &going),
            Availability::Limited(_)
        ));
        assert_eq!(
            state.availability("any-model", None, &|| 2, Some(2), 5_000, &going),
            Availability::Full
        );
        assert_eq!(
            state.availability("any-model", None, &|| 1, Some(2), 5_000, &going),
            Availability::Free
        );
    }

    #[test]
    fn only_backoffs_that_ran_out_get_a_probe() {
        let mut state = AccountState {
            models: BTreeMap::from([
                ("neon".to_string(), backoff(1_000, None)),
                ("hydrogen".to_string(), backoff(5_000, None)),
            ]),
            ..AccountState::default()
        };
        state.claim_probe("neon", &run("neon-1"), 2_000);
        assert_eq!(state.models["neon"], backoff(1_000, Some("neon-1")));
        state.claim_probe("hydrogen", &run("hydrogen-1"), 2_000);
        assert_eq!(
            state.models["hydrogen"],
            backoff(5_000, None),
            "its backoff hasn't run out"
        );
    }

    #[test]
    fn an_account_without_max_runs_doesnt_count_its_runs() {
        let uncounted = || -> usize { panic!("counted the runs of an account with no max_runs") };
        assert_eq!(
            AccountState::default().availability("any-model", None, &uncounted, None, 1_000, &going),
            Availability::Free
        );
    }

    #[test]
    fn a_run_lets_go_of_the_limits_it_probed() {
        let mut state = AccountState {
            limit: Some(backoff(1_000, Some("sol-1"))),
            models: BTreeMap::from([
                ("gpt-6.2-sol".to_string(), backoff(1_000, Some("sol-1"))),
                ("gpt-6.1-astra".to_string(), backoff(1_000, Some("astra-1"))),
            ]),
            ..AccountState::default()
        };
        state.release_probe(&run("sol-1"));
        assert_eq!(state.limit, Some(backoff(1_000, None)));
        assert_eq!(state.models["gpt-6.2-sol"], backoff(1_000, None));
        assert_eq!(
            state.models["gpt-6.1-astra"],
            backoff(1_000, Some("astra-1")),
            "another run's probe stays"
        );
        assert_eq!(
            state.availability("gpt-6.2-sol", Some(&run("astra-2")), &|| 0, None, 2_000, &going),
            Availability::Free,
            "the next run may try the limits"
        );
    }

    #[test]
    fn a_limit_on_the_account_doesnt_hide_one_on_a_model() {
        let state = AccountState {
            limit: Some(reset_at(9_000)),
            models: BTreeMap::from([("neon".to_string(), backoff(1_000, Some("neon-1")))]),
            quotas: read_at_1000(vec![quota("Gemini Models", 1.0, Some(9_000), covering(&["hydrogen"]))]),
            ..AccountState::default()
        };
        let in_effect = state.in_effect(["neon", "hydrogen"], 2_000, &going);
        let held: Vec<(&Scope, &Cause)> = in_effect.iter().map(|limit| (&limit.scope, &limit.cause)).collect();
        assert_eq!(
            held,
            [
                (&Scope::Account, &Cause::Message("try again later".into())),
                (&model("neon"), &Cause::Message("credits too low".into())),
                (&model("hydrogen"), &used_up("Gemini Models")),
            ]
        );
        assert_eq!(
            state.in_effect(["neon"], 2_000, &ended).len(),
            1,
            "only the account's limit holds once neon's probe has ended"
        );
    }

    #[test]
    fn clearing_an_account_forgets_its_used_up_quotas() {
        let on_neon =
            |name: &str, used: f64, resets_at: u64| quota(name, used, Some(resets_at), covering(&["gemini-4-neon"]));
        let mut state = AccountState {
            models: BTreeMap::from([("gemini-4-hydrogen".to_string(), backoff(5_000, None))]),
            quotas: read_at_1000(vec![
                on_neon("Gemini weekly", 1.0, 5_000),
                on_neon("Gemini five-hour", 0.4, 5_000),
                on_neon("Gemini daily", 1.0, 1_500),
            ]),
            ..AccountState::default()
        };
        assert!(matches!(
            available(&state, "gemini-4-neon", 2_000),
            Availability::Limited(_)
        ));
        assert_eq!(state.clear(2_000), Forgot { limits: 1, quotas: 1 });
        assert_eq!(available(&state, "gemini-4-neon", 2_000), Availability::Free);
        assert_eq!(available(&state, "gemini-4-hydrogen", 2_000), Availability::Free);
        let kept: Vec<&str> = quotas(&state).iter().map(|q| q.name.as_str()).collect();
        assert_eq!(
            kept,
            ["Gemini five-hour", "Gemini daily"],
            "quotas with room, or that reset already, hold nothing"
        );
        assert_eq!(state.clear(2_000), Forgot { limits: 0, quotas: 0 });
    }

    #[test]
    fn a_used_up_quota_limits_the_models_it_covers_until_it_resets() {
        let state = AccountState {
            quotas: read_at_1000(vec![
                quota(
                    "Gemini Models",
                    1.0,
                    Some(5_000),
                    covering(&["gemini-4-neon", "gemini-3.8-flash"]),
                ),
                quota(
                    "Claude and GPT models",
                    0.07,
                    Some(4_000),
                    covering(&["claude-opus-5.5"]),
                ),
            ]),
            ..AccountState::default()
        };
        assert_eq!(
            available(&state, "gemini-3.8-flash", 2_000),
            Availability::Limited(LimitInEffect {
                scope: model("gemini-3.8-flash"),
                since: 1_000,
                cause: used_up("Gemini Models"),
                lifts: Lifts::Until(5_000),
            })
        );
        assert_eq!(
            available(&state, "claude-opus-5-5", 2_000),
            Availability::Free,
            "its group has room"
        );
        assert_eq!(
            available(&state, "gemini-4-neon", 5_000),
            Availability::Free,
            "free once it resets"
        );

        let mut spent = state.clone();
        fn claude_and_gpt(state: &mut AccountState) -> &mut Quota {
            &mut state.quotas.as_mut().unwrap().quotas[1]
        }
        claude_and_gpt(&mut spent).used = 1.0;
        assert!(
            matches!(available(&spent, "claude-opus-5-5", 2_000), Availability::Limited(_)),
            "agy's \"Claude Opus 5.5\" is claude-opus-5-5"
        );
        // With no reset time, a backoff from when brigade read it.
        claude_and_gpt(&mut spent).resets_at = None;
        let Availability::Limited(limit) = available(&spent, "claude-opus-5-5", 2_000) else {
            panic!("a used-up quota with no reset time holds its models")
        };
        assert_eq!(limit.lifts, Lifts::RetryAt(1_000 + FIRST_BACKOFF_SECS));
    }

    #[test]
    fn a_quota_on_every_model_holds_the_account_and_a_model_quota_only_its_models() {
        let on_models = AccountState {
            quotas: read_at_1000(vec![quota(
                "Gemini Models",
                1.0,
                Some(5_000),
                covering(&["gemini-4-neon"]),
            )]),
            ..AccountState::default()
        };
        assert_eq!(on_models.account_limit(2_000, &going), None);
        assert_eq!(available(&on_models, "gpt-6.2-sol", 2_000), Availability::Free);
        let scopes = |state: &AccountState| -> Vec<Scope> {
            state
                .in_effect(["gemini-4-neon", "gpt-6.2-sol"], 2_000, &going)
                .into_iter()
                .map(|limit| limit.scope)
                .collect()
        };
        assert_eq!(scopes(&on_models), [model("gemini-4-neon")]);

        let on_account = AccountState {
            quotas: read_at_1000(vec![quota("codex", 1.0, Some(5_000), Covers::All)]),
            ..on_models
        };
        let limit = on_account
            .account_limit(2_000, &going)
            .expect("a quota on every model holds the account");
        assert_eq!(limit.scope, Scope::Account);
        assert_eq!(
            available(&on_account, "gpt-6.2-sol", 2_000),
            Availability::Limited(limit),
            "and so every model on it, as a limit on the account"
        );
        assert_eq!(scopes(&on_account), [Scope::Account]);
    }

    /// Stores a limit on the agy account, then breaks the file: a limit
    /// without the reset this version's limits have. Returns the file and
    /// what it now holds.
    fn unparseable_state(settings: &Settings) -> (PathBuf, String) {
        update(settings, "agy", |state| {
            state.record_limit(&Scope::Account, "try again later", Some(9_000), 1_000);
        })
        .saved()
        .unwrap();
        let file = state_file(settings, "agy");
        let broken = fs::read_to_string(&file).unwrap().replace("\"reset\"", "\"resets\"");
        fs::write(&file, &broken).unwrap();
        (file, broken)
    }

    #[test]
    fn a_state_file_that_doesnt_parse_is_an_error_not_an_account_with_no_limits() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (file, broken) = unparseable_state(&settings);

        let unreadable = load(&settings, "agy").unwrap_err();
        assert_eq!((unreadable.account.as_str(), &unreadable.file), ("agy", &file));
        assert!(
            unreadable.to_string().contains("`brigade capacity --clear agy`"),
            "the error names the way out: {unreadable}"
        );
        assert!(
            matches!(
                update(&settings, "agy", |state| state.record_success("any-model")),
                Update::NotRun(_)
            ),
            "a change would overwrite what the file holds"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), broken);
    }

    #[test]
    fn clearing_an_account_whose_state_cant_be_read_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (file, _) = unparseable_state(&settings);

        let Ok(Cleared::Replaced(unreadable)) = clear(&settings, "agy", 2_000) else {
            panic!("clear is the way out of a state file brigade can't read")
        };
        assert_eq!(unreadable.file, file);
        assert_eq!(load(&settings, "agy"), Ok(AccountState::default()));
        assert_eq!(
            clear(&settings, "agy", 2_000),
            Ok(Cleared::Forgot(Forgot { limits: 0, quotas: 0 }))
        );
    }

    #[test]
    fn a_state_file_from_another_version_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let file = state_file(&settings, "agy");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        // 0.12's state had no version, and limits of another shape.
        let old =
            r#"{"limit": {"since": 1000, "until": 9000, "retry_at": 9000, "backoff_secs": 1800, "message": "x"}}"#;
        fs::write(&file, old).unwrap();
        assert_eq!(load(&settings, "agy"), Ok(AccountState::default()));

        let newer = format!(r#"{{"version": {}, "limit": "something else"}}"#, STATE_VERSION + 1);
        fs::write(&file, newer).unwrap();
        assert_eq!(load(&settings, "agy"), Ok(AccountState::default()));
    }

    #[test]
    fn an_update_that_changes_nothing_writes_no_state() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        assert_eq!(
            update(&settings, "agy", |state| state.clear(1_000)),
            Update::Saved(Forgot { limits: 0, quotas: 0 })
        );
        assert_eq!(
            known(&settings),
            [""; 0],
            "an account nothing was recorded for isn't one brigade has state for"
        );

        update(&settings, "agy", |state| state.record_quotas(Vec::new(), 1_000))
            .saved()
            .unwrap();
        assert_eq!(known(&settings), ["agy"]);
        assert_eq!(
            load(&settings, "agy").unwrap().quotas,
            Some(QuotaReading {
                read_at: 1_000,
                quotas: Vec::new()
            })
        );
    }

    #[test]
    fn reads_claudes_reset_times() {
        let now = local_epoch(2026, 10, 27, 22, 0).unwrap();
        assert_eq!(
            local_time(claude_reset("Dec 2, 2am", now, None).unwrap())[..16],
            *"2026-12-02 02:00"
        );
        assert_eq!(
            local_time(claude_reset("3:30pm", now, None).unwrap())[..16],
            *"2026-11-28 15:30"
        );
        assert_eq!(
            local_time(claude_reset("Jan 4, 9am", now, None).unwrap())[..16],
            *"2027-01-04 09:00"
        );
        assert_eq!(utc_epoch("2026-12-03T12:42:51Z"), Some(1_796_301_771));
    }

    #[test]
    fn a_claude_reset_in_another_zone_isnt_read_as_this_ones() {
        let now = local_epoch_for_tests(2026, 10, 27, 22, 0);
        let zone = Some("America/New_York");
        assert!(claude_reset("1am (America/New_York)", now, zone).is_some());
        assert_eq!(claude_reset("1am (Mars/Olympus_Mons)", now, zone), None);
    }
}
