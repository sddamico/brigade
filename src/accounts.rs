//! What brigade remembers about each account between runs: whether it's
//! limited and until when, and how close the harness last said it was to a
//! limit. Runs on a limited account end or wait without spending a call.

use crate::json;
use crate::kinded::Kinded;
use crate::lock::{FileLock, write_atomic};
use crate::run_id::RunId;
use crate::settings::Settings;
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
pub const STATE_VERSION: u32 = 2;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountState {
    pub version: u32,
    /// A limit on the whole account, which only a harness that says so sets:
    /// Claude Code's five-hour and seven-day windows, and a ChatGPT plan's limit.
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

impl QuotaReading {
    /// Whether the quota with the least room, of those `on` picks out, reset
    /// after `since` and by `now`. That quota is the likeliest one behind a
    /// limit hit at `since`. Of several with as little room, all of them.
    fn fullest_has_reset(&self, on: &dyn Fn(&Covers) -> bool, since: u64, now: u64) -> bool {
        let covering = || self.quotas.iter().filter(|quota| on(&quota.covers));
        let Some(fullest) = covering().map(|quota| quota.used).reduce(f64::max) else {
            return false;
        };
        covering()
            .filter(|quota| quota.used >= fullest)
            .all(|quota| quota.resets_at.is_some_and(|at| since < at && at <= now))
    }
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
    /// By the model ids runs name them by, where the roster has one, and
    /// otherwise by the harness's names for them.
    Models(Vec<String>),
}

impl Covers {
    pub fn is_all(&self) -> bool {
        *self == Covers::All
    }

    pub fn includes(&self, model: &str) -> bool {
        match self {
            Covers::All => true,
            Covers::Models(models) => models.iter().any(|named| names(named, model)),
        }
    }

    /// The scopes a quota covering these models limits: the whole account, or
    /// each of `routed` it covers and each model it names that none of
    /// `routed` is.
    fn scopes(&self, routed: &[&str]) -> Vec<Scope> {
        let Covers::Models(models) = self else {
            return vec![Scope::Account];
        };
        let on_routes = routed.iter().copied().filter(|model| self.includes(model));
        let off_routes = models
            .iter()
            .map(String::as_str)
            .filter(|named| !routed.iter().any(|model| names(named, model)));
        on_routes
            .chain(off_routes)
            .map(|model| Scope::Model(model.into()))
            .collect()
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

pub const FIVE_HOURS_MINS: u64 = 5 * 60;
pub const WEEK_MINS: u64 = 7 * 24 * 60;

/// The length of a quota's or usage report's window, as the harness gave it.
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
    /// The quota with each model it covers named by the one of `ids` that is
    /// the same model spelled another way, so what it holds back is named as
    /// runs name it.
    pub fn naming_models_by(mut self, ids: &[impl AsRef<str>]) -> Quota {
        if let Covers::Models(models) = &mut self.covers {
            for named in models {
                if let Some(id) = ids.iter().find(|id| is_same_model(named, id.as_ref())) {
                    *named = id.as_ref().to_string();
                }
            }
        }
        self
    }

    /// When a used-up quota stops holding runs back: when it resets, or when
    /// the harness gave no reset time, a backoff after brigade read it. None
    /// for one that has room or holds nothing any more.
    fn lifts(&self, read_at: u64, now: u64) -> Option<Lifts> {
        let (lifts, at) = match self.resets_at {
            Some(at) => (Lifts::Until(at), at),
            None => {
                let at = read_at.saturating_add(FIRST_BACKOFF_SECS);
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

/// Whether a quota's name for a model covers the model id a route or run
/// uses: its words appear in the id in order.
fn names(named: &str, model: &str) -> bool {
    words_left_over(named, model).is_some()
}

/// Whether a quota's name for a model is the model id, spelled another way.
/// agy's "Claude Opus 5.5" is its `claude-opus-5-5`, and since agy 1.6.1 its
/// "Gemini Neon" is `gemini-4-neon`, so an id may also carry the generation
/// the name leaves out.
fn is_same_model(named: &str, id: &str) -> bool {
    words_left_over(named, id).is_some_and(|left| left.iter().all(|word| word.chars().all(|c| c.is_ascii_digit())))
}

/// The words of `id` that `named` leaves out, when all of named's words are
/// in id in order.
fn words_left_over(named: &str, id: &str) -> Option<Vec<String>> {
    let mut id = words(id);
    let mut left = Vec::new();
    for word in words(named) {
        loop {
            let id_word = id.next()?;
            if id_word == word {
                break;
            }
            left.push(id_word);
        }
    }
    left.extend(id);
    Some(left)
}

fn words(name: &str) -> impl Iterator<Item = String> + '_ {
    name.split([' ', '-', '.', '_'])
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
}

/// Whether a run on a route would start now, and if not, what holds it back.
#[derive(Clone, Debug, PartialEq)]
pub enum Availability {
    Free,
    /// Its account is running as many runs as it takes.
    Full {
        max_runs: u32,
    },
    Limited(LimitInEffect),
}

/// When an account's limits are checked: the time, and whether a run probing
/// a backoff is still going.
#[derive(Clone, Copy)]
pub struct At<'a> {
    pub now: u64,
    alive: &'a dyn Fn(&RunId) -> bool,
}

impl<'a> At<'a> {
    pub fn new(now: u64, alive: &'a dyn Fn(&RunId) -> bool) -> At<'a> {
        At { now, alive }
    }

    fn is_alive(self, run: &RunId) -> bool {
        (self.alive)(run)
    }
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
    /// The time set for it to let runs through; None while a probe tries it.
    fn at(&self) -> Option<u64> {
        match self {
            Lifts::Until(at) | Lifts::RetryAt(at) => Some(*at),
            Lifts::Probe(_) => None,
        }
    }
}

/// Of the limits holding one run back, the one that lifts last, which is how
/// long the run is held: the latest time, and the first of those with the
/// same one. A probe is a run going now, so a limit with a time still ahead
/// outlasts it.
fn lifting_last(held: impl Iterator<Item = LimitInEffect>) -> Option<LimitInEffect> {
    held.reduce(|last, next| if next.lifts.at() > last.lifts.at() { next } else { last })
}

/// Of the limits in `held`, the one on each scope that lifts last, in the
/// order the scopes first come in.
fn lifting_last_on_each_scope(held: Vec<LimitInEffect>) -> Vec<LimitInEffect> {
    let mut scopes: Vec<&Scope> = Vec::new();
    for limit in &held {
        if !scopes.contains(&&limit.scope) {
            scopes.push(&limit.scope);
        }
    }
    scopes
        .into_iter()
        .filter_map(|scope| lifting_last(held.iter().filter(|limit| limit.scope == *scope).cloned()))
        .collect()
}

/// What a clear forgot that was holding runs back or reading as used up.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Forgot {
    pub limits: usize,
    pub quotas: usize,
    /// The harness's usage report said its window was used up.
    pub used_up_window: bool,
}

/// What `clear` did to an account's stored state.
#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Cleared {
    Forgot(Forgot),
    /// The state couldn't be read, so a fresh one took its place.
    Replaced(Unreadable),
}

/// An account's state file that can't be used as it is.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Unreadable {
    /// A clear's report names the account whatever the outcome.
    #[serde(skip)]
    pub account: String,
    pub file: PathBuf,
    pub error: String,
}

impl Kinded for Unreadable {
    fn kind(&self) -> &'static str {
        "state"
    }

    /// Names the way out its reader can take: the command line's flag, or
    /// the MCP tool's argument.
    fn message_for(&self, mcp_host: Option<&str>) -> String {
        let Unreadable { account, file, error } = self;
        let clear = match mcp_host {
            Some(_) => format!("The `clear_limits` tool with `\"account\": \"{account}\"`"),
            None => format!("`brigade capacity --clear {account}`"),
        };
        format!(
            "can't read the {account} account's state in {}: {error}. {clear} replaces it, forgetting the \
             account's limits",
            file.display()
        )
    }
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message_for(None))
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

    /// The harness's latest usage report, unless its window has reset since:
    /// what it said of that window says nothing about the one after.
    pub fn current_usage(&self, now: u64) -> Option<Usage> {
        self.usage
            .clone()
            .filter(|usage| usage.resets_at.is_none_or(|resets| resets > now))
    }

    /// Whether a run on `model` would start now: held by what `holding`
    /// gives, and otherwise full once the account has `max_runs` running.
    /// `running` counts the account's running runs, which reads every run, so
    /// it's only called for an account with `max_runs`.
    pub fn availability(
        &self,
        model: &str,
        asking: Option<&RunId>,
        running: &dyn Fn() -> usize,
        max_runs: Option<u32>,
        at: At<'_>,
    ) -> Availability {
        self.holding(model, asking, at).map_or_else(
            || match max_runs {
                Some(max_runs) if usize::try_from(max_runs).is_ok_and(|max| running() >= max) => {
                    Availability::Full { max_runs }
                }
                _ => Availability::Free,
            },
            Availability::Limited,
        )
    }

    /// What holds a run on `model` back now: a limit on the account or on the
    /// model, or a used-up quota covering it. Of several at once, the one that
    /// lifts last. `asking` is the run that asks, which a probe it is itself
    /// doesn't hold back; readers that aren't a run pass None.
    pub fn holding(&self, model: &str, asking: Option<&RunId>, at: At<'_>) -> Option<LimitInEffect> {
        let on_account = self.limit.as_ref().map(|limit| (limit, Scope::Account));
        let on_model = self
            .models
            .get(model)
            .map(|limit| (limit, Scope::Model(model.to_string())));
        let limits = on_account
            .into_iter()
            .chain(on_model)
            .filter_map(|(limit, scope)| limit.hold(scope, asking, at));
        let quotas = self.used_up(at.now, |quota| {
            quota.covers.includes(model).then(|| quota.covers.scope(model))
        });
        lifting_last(limits.chain(quotas))
    }

    /// The limit holding the whole account back now, if one does: its own, or
    /// a used-up quota on every model, whichever lifts last.
    pub fn account_limit(&self, at: At<'_>) -> Option<LimitInEffect> {
        let limit = self
            .limit
            .as_ref()
            .and_then(|limit| limit.hold(Scope::Account, None, at));
        let quotas = self.used_up(at.now, |quota| quota.covers.is_all().then_some(Scope::Account));
        lifting_last(limit.into_iter().chain(quotas))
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

    /// What holds runs back now on each scope, judged apart from the others,
    /// so a limit on the account doesn't hide one on a model: the account's
    /// limit, each model's limit, and each used-up quota. `routed` is the
    /// models the account's routes use. A quota's hold on one of them goes by
    /// that model id, and on any other model, which a run reaches by choosing
    /// it, by the quota's name for it. Of several on one scope, the one that
    /// lifts last.
    pub fn in_effect(&self, routed: &[&str], at: At<'_>) -> Vec<LimitInEffect> {
        let on_account = self.limit.as_ref().map(|limit| (limit, Scope::Account));
        let on_models = self
            .models
            .iter()
            .map(|(model, limit)| (limit, Scope::Model(model.clone())));
        let limits = on_account
            .into_iter()
            .chain(on_models)
            .filter_map(|(limit, scope)| limit.hold(scope, None, at));
        let quotas = self
            .quotas
            .iter()
            .flat_map(|reading| reading.quotas.iter().map(|quota| (quota, reading.read_at)))
            .flat_map(|(quota, read_at)| {
                let scopes = quota.covers.scopes(routed);
                scopes
                    .into_iter()
                    .filter_map(move |scope| quota.hold(scope, read_at, at.now))
            });
        lifting_last_on_each_scope(limits.chain(quotas).collect())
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
            retry_at: now.saturating_add(FIRST_BACKOFF_SECS),
            secs: FIRST_BACKOFF_SECS,
            probe: None,
        };
        let reset = match (until, previous.map(|limit| &limit.reset)) {
            (Some(until), _) => Reset::At(until),
            // The limit outlasted its backoff, whether the probe found out or a
            // run that was already going.
            (None, Some(Reset::Backoff { retry_at, secs, .. })) if now >= *retry_at => {
                let secs = secs.saturating_mul(2).min(MAX_BACKOFF_SECS);
                Reset::Backoff {
                    retry_at: now.saturating_add(secs),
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
        // A hit after the earlier limit's reset time is a new limit: the
        // one that reset is over.
        let continued = previous.filter(|limit| !matches!(limit.reset, Reset::At(at) if now >= at));
        let limit = Limit {
            since: continued.map_or(now, |limit| limit.since),
            last_hit: now,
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

    /// Records that a run on `model` got through an attempt that began at
    /// `started`, so neither the model nor the account is under a limit no
    /// run has hit since then. A limit a run hit since stays, even one that
    /// began earlier, as when a run going since before a backoff finds the
    /// limit while a probe tries it: the attempt was let through before that
    /// hit, and says nothing about it.
    pub fn record_success(&mut self, model: &str, started: u64) {
        let before = |limit: &Limit| limit.last_hit < started;
        if self.limit.as_ref().is_some_and(before) {
            self.limit = None;
        }
        if self.models.get(model).is_some_and(before) {
            self.models.remove(model);
        }
    }

    /// Keeps the usage an attempt on `model` that began at `started` reported
    /// when it ended without a limit. Not once a run hit a limit on the model
    /// or the account since: what the harness said of the account then is the
    /// newer word.
    pub fn record_usage(&mut self, usage: Usage, model: &str, started: u64) {
        let limited_since = self
            .limit
            .iter()
            .chain(self.models.get(model))
            .any(|limit| limit.last_hit >= started);
        if !limited_since {
            self.usage = Some(usage);
        }
    }

    /// Keeps the quotas read at `now`, and ends each limit with no reset time
    /// they show to be over: the quota behind it, by the reading before, has
    /// reset since a run last hit the limit.
    pub fn record_quotas(&mut self, quotas: Vec<Quota>, now: u64) {
        let before = self.quotas.replace(QuotaReading {
            read_at: now,
            quotas: quotas.clone(),
        });
        let Some(before) = before else { return };
        let is_over = |limit: &Limit, on: &dyn Fn(&Covers) -> bool| {
            matches!(limit.reset, Reset::Backoff { .. })
                && quotas.iter().any(|quota| on(&quota.covers))
                && before.fullest_has_reset(on, limit.last_hit, now)
        };
        self.limit = self.limit.take().filter(|limit| !is_over(limit, &Covers::is_all));
        self.models
            .retain(|model, limit| !is_over(limit, &|covers| covers.includes(model)));
    }

    /// Forgets every limit and every used-up quota still holding runs back,
    /// for a user who knows they're over, such as agy credits topped up. A
    /// limit that had lapsed goes too, but only what held runs back is
    /// counted: the rest was over already.
    pub fn clear(&mut self, at: At<'_>) -> Forgot {
        let limits = self
            .limit
            .iter()
            .chain(self.models.values())
            .filter(|limit| limit.lifts(None, at).is_some())
            .count();
        self.limit = None;
        self.models.clear();
        // A report that the window is used up is the limit the user says is over.
        let used_up = |usage: &Usage| usage.status == UsageStatus::Rejected;
        let used_up_window = self.current_usage(at.now).as_ref().is_some_and(used_up);
        if self.usage.as_ref().is_some_and(used_up) {
            self.usage = None;
        }
        let quotas = self.quotas.as_mut().map_or(0, |reading| {
            let read = reading.quotas.len();
            let read_at = reading.read_at;
            reading.quotas.retain(|q| q.lifts(read_at, at.now).is_none());
            read.saturating_sub(reading.quotas.len())
        });
        Forgot {
            limits,
            quotas,
            used_up_window,
        }
    }
}

/// A usage limit a run hit, as brigade remembers it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limit {
    /// When a run first hit it.
    pub since: u64,
    /// When a run last hit it: later than `since` once runs that were going
    /// when it began, or a probe, found it again.
    pub last_hit: u64,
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
    /// When the limit stops holding the run `asking` back, if it holds it:
    /// until it frees up, and after a backoff runs out, while another run
    /// that's still going tries it.
    fn lifts(&self, asking: Option<&RunId>, at: At<'_>) -> Option<Lifts> {
        match &self.reset {
            reset if at.now < reset.at() => Some(reset.lifts()),
            Reset::Backoff { probe: Some(probe), .. } if Some(probe) != asking && at.is_alive(probe) => {
                Some(Lifts::Probe(probe.clone()))
            }
            Reset::At(_) | Reset::Backoff { .. } => None,
        }
    }

    /// The limit as it holds a run on `scope` back, if it does.
    fn hold(&self, scope: Scope, asking: Option<&RunId>, at: At<'_>) -> Option<LimitInEffect> {
        Some(LimitInEffect {
            scope,
            since: self.since,
            cause: Cause::Message(self.message.clone()),
            lifts: self.lifts(asking, at)?,
        })
    }
}

/// The harness's latest word on how much of a usage window the account has
/// used, which only Claude Code reports with every run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub at: u64,
    pub status: UsageStatus,
    #[serde(default, skip_serializing_if = "Window::is_unnamed")]
    pub window: Window,
    /// How much of the window is used, from 0 to 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

/// Where the account stands in the usage window, by the harness's word.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageStatus {
    Allowed,
    /// Close to the window's limit.
    AllowedWarning,
    /// At the window's limit.
    Rejected,
    /// A status brigade doesn't know, by the harness's name for it.
    Other(String),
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

fn save(settings: &Settings, account: &str, state: &AccountState) -> Result<(), String> {
    write_atomic(&state_file(settings, account), json::pretty(state).as_bytes())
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
pub fn update<T>(settings: &Settings, account: &str, f: impl FnOnce(&mut AccountState) -> T) -> Update<T> {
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
pub fn clear(settings: &Settings, account: &str, at: At<'_>) -> Result<Cleared, String> {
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

fn state_file(settings: &Settings, account: &str) -> PathBuf {
    accounts_dir(settings).join(format!("{account}.json"))
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "a test writes its fixtures straight to its own directory"
)]
mod tests {
    use super::*;
    use crate::fixtures::settings;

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
            last_hit: 0,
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
            last_hit: 0,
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

    fn at_going(now: u64) -> At<'static> {
        At::new(now, &going)
    }

    fn at_ended(now: u64) -> At<'static> {
        At::new(now, &ended)
    }

    /// A run on `model` with no `max_runs` to count against, as a reader
    /// that isn't a run sees it.
    fn available(state: &AccountState, model: &str, now: u64) -> Availability {
        state.availability(model, None, &|| 0, None, at_going(now))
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
    fn a_models_limit_hit_again_holds_that_model_alone_until_a_run_on_it_succeeds() {
        let mut state = AccountState::default();
        let helium = model("helium");
        state.record_limit(&helium, "credits too low", None, 1_000);
        let again = state.record_limit(&helium, "credits too low", None, 9_000);
        assert_eq!(again.since, 1_000, "it's still the limit first hit then");

        assert_eq!(
            available(&state, "helium", 9_000),
            Availability::Limited(again),
            "the limit holds the model as it was recorded"
        );
        assert_eq!(
            available(&state, "neon", 9_000),
            Availability::Free,
            "other models aren't limited"
        );
        state.record_success("helium", 9_001);
        assert_eq!(available(&state, "helium", 9_001), Availability::Free);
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
        let helium = model("helium");
        let first = state.record_limit(&helium, "credits too low", None, 1_000);
        let second = state.record_limit(&helium, "credits still too low", None, 1_500);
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
                state.availability("any-model", Some(&run("opus-2")), &|| 0, None, at_going(9_000)),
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
            state.account_limit(at_going(8_999)).map(Availability::Limited),
            Some(limited)
        );
        assert_eq!(available(&state, "any-model", 9_000), Availability::Free);
        assert_eq!(state.account_limit(at_going(9_000)), None);
    }

    #[test]
    fn a_model_under_its_own_limit_and_the_accounts_is_held_by_the_one_that_lifts_last() {
        let on = |account: Limit, neon: Limit| AccountState {
            limit: Some(account),
            models: BTreeMap::from([("neon".to_string(), neon)]),
            ..AccountState::default()
        };
        let state = on(reset_at(3_000), reset_at(9_000));
        let on_account = held(Scope::Account, &reset_at(3_000), Lifts::Until(3_000));
        let on_neon = held(model("neon"), &reset_at(9_000), Lifts::Until(9_000));
        assert_eq!(
            available(&state, "neon", 2_000),
            on_neon,
            "the account's limit lifts first, and neon's still holds it"
        );
        assert_eq!(available(&state, "helium", 2_000), on_account);
        assert_eq!(available(&state, "neon", 3_000), on_neon);
        assert_eq!(
            available(&on(reset_at(9_000), reset_at(3_000)), "neon", 2_000),
            held(Scope::Account, &reset_at(9_000), Lifts::Until(9_000))
        );
        assert_eq!(
            available(&on(reset_at(3_000), backoff(9_000, None)), "neon", 2_000),
            held(model("neon"), &backoff(9_000, None), Lifts::RetryAt(9_000)),
            "a backoff is a time like a reset"
        );
        assert_eq!(
            available(&on(backoff(1_000, Some("neon-1")), reset_at(3_000)), "neon", 2_000),
            held(model("neon"), &reset_at(3_000), Lifts::Until(3_000)),
            "a probe is a run going now, and the reset is still ahead"
        );

        let weekly = AccountState {
            quotas: read_at_1000(vec![quota("weekly", 1.0, Some(9_000), Covers::All)]),
            ..on(reset_at(3_000), reset_at(4_000))
        };
        let used_up = LimitInEffect {
            scope: Scope::Account,
            since: 1_000,
            cause: used_up("weekly"),
            lifts: Lifts::Until(9_000),
        };
        assert_eq!(
            available(&weekly, "neon", 2_000),
            Availability::Limited(used_up.clone()),
            "a used-up quota that resets after both limits holds it longest"
        );
        assert_eq!(
            weekly.account_limit(at_going(2_000)),
            Some(used_up),
            "and the account as a whole"
        );
    }

    #[test]
    fn a_run_that_gets_through_clears_only_limits_recorded_before_it_started() {
        let limited_at = |account: u64, neon: u64| {
            let mut state = AccountState::default();
            state.record_limit(&Scope::Account, "try again later", Some(9_000), account);
            state.record_limit(&model("neon"), "credits too low", None, neon);
            state.record_limit(&model("helium"), "credits too low", None, 1_000);
            state
        };
        let limits = |state: &AccountState| (state.limit.is_some(), state.models.contains_key("neon"));

        let mut state = limited_at(1_000, 1_000);
        state.record_success("neon", 1_001);
        assert_eq!(limits(&state), (false, false));
        assert!(
            state.models.contains_key("helium"),
            "a run on neon says nothing about helium"
        );

        let mut state = limited_at(1_000, 2_000);
        state.record_success("neon", 1_500);
        assert_eq!(
            limits(&state),
            (false, true),
            "the run was let through before neon's limit hit"
        );

        let mut state = limited_at(2_000, 1_000);
        state.record_success("neon", 2_000);
        assert_eq!(
            limits(&state),
            (true, false),
            "a limit recorded the second the run started came after the run was let through"
        );
    }

    #[test]
    fn a_probe_that_gets_through_leaves_a_limit_a_run_hit_after_the_probe_started() {
        let reading = |at: u64, status: UsageStatus| Usage {
            at,
            status,
            window: Window::Minutes(FIVE_HOURS_MINS),
            utilization: None,
            resets_at: None,
        };
        let backed_off = || {
            let mut state = AccountState::default();
            state.record_limit(&model("neon"), "credits too low", None, 1_000);
            state
        };
        let ran_out = 1_000 + FIRST_BACKOFF_SECS;

        // A run going since before the limit began finds it while the probe
        // is trying it.
        let mut state = backed_off();
        state.claim_probe("neon", &run("neon-1"), ran_out);
        let found = state.record_limit(&model("neon"), "credits too low", None, ran_out + 60);
        assert_eq!(found.since, 1_000, "the limit began when a run first hit it");
        state.usage = Some(reading(ran_out + 60, UsageStatus::Rejected));
        state.record_usage(reading(ran_out + 90, UsageStatus::Allowed), "neon", ran_out);
        state.record_success("neon", ran_out);
        assert!(state.models.contains_key("neon"), "the probe started before that hit");
        assert_eq!(state.usage, Some(reading(ran_out + 60, UsageStatus::Rejected)));

        let mut state = backed_off();
        state.claim_probe("neon", &run("neon-1"), ran_out);
        state.record_success("neon", ran_out);
        assert!(
            state.models.is_empty(),
            "no run hit the limit once the probe had started"
        );
    }

    #[test]
    fn a_scope_under_two_used_up_quotas_is_held_by_the_one_that_lifts_last() {
        let state = AccountState {
            quotas: read_at_1000(vec![
                quota("five-hour", 1.0, Some(5_000), Covers::All),
                quota("weekly", 1.0, Some(9_000), Covers::All),
                quota("Gemini five-hour", 1.0, Some(4_000), covering(&["neon"])),
                quota("Gemini weekly", 1.0, Some(8_000), covering(&["neon"])),
            ]),
            ..AccountState::default()
        };
        let held: Vec<(Scope, Cause, Lifts)> = state
            .in_effect(&["neon"], at_going(2_000))
            .into_iter()
            .map(|limit| (limit.scope, limit.cause, limit.lifts))
            .collect();
        assert_eq!(
            held,
            [
                (Scope::Account, used_up("weekly"), Lifts::Until(9_000)),
                (model("neon"), used_up("Gemini weekly"), Lifts::Until(8_000)),
            ]
        );
        assert_eq!(
            state.account_limit(at_going(2_000)).map(|limit| limit.lifts),
            Some(Lifts::Until(9_000)),
            "the same one the account shows"
        );
    }

    #[test]
    fn a_quota_with_a_sliver_left_holds_nothing() {
        let state = AccountState {
            quotas: read_at_1000(vec![quota("weekly", 1.0 - 0.00004, Some(9_000), Covers::All)]),
            ..AccountState::default()
        };
        assert_eq!(available(&state, "neon", 2_000), Availability::Free);
    }

    #[test]
    fn a_limit_hit_after_the_last_ones_reset_time_is_a_new_limit() {
        let mut state = AccountState::default();
        state.record_limit(&Scope::Account, "try again later", Some(5_000), 1_000);
        assert_eq!(
            state
                .record_limit(&Scope::Account, "try again later", Some(5_000), 2_000)
                .since,
            1_000,
            "a run already going found the same limit"
        );
        let again = state.record_limit(&Scope::Account, "try again later", Some(9_000), 6_000);
        assert_eq!(again.since, 6_000);
        state.record_success("any-model", 5_500);
        assert!(
            state.limit.is_some(),
            "a run that started before the new limit hit doesn't clear it"
        );
    }

    #[test]
    fn a_usage_reading_from_before_a_limit_doesnt_replace_the_one_that_came_with_it() {
        let reading = |at: u64, status: UsageStatus| Usage {
            at,
            status,
            window: Window::Minutes(FIVE_HOURS_MINS),
            utilization: None,
            resets_at: None,
        };
        let mut state = AccountState::default();
        state.record_usage(reading(1_000, UsageStatus::Allowed), "opus", 900);
        assert_eq!(state.usage, Some(reading(1_000, UsageStatus::Allowed)));

        state.usage = Some(reading(2_000, UsageStatus::Rejected));
        state.record_limit(&Scope::Account, "try again later", Some(9_000), 2_000);
        state.record_usage(reading(2_500, UsageStatus::AllowedWarning), "opus", 1_500);
        assert_eq!(
            state.usage,
            Some(reading(2_000, UsageStatus::Rejected)),
            "the attempt began before the limit hit"
        );

        // The limit's reset passed and a run started after it.
        state.record_usage(reading(9_500, UsageStatus::Allowed), "opus", 9_100);
        assert_eq!(state.usage, Some(reading(9_500, UsageStatus::Allowed)));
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
            state.availability("neon", asking.map(run).as_ref(), &|| 0, None, At::new(2_000, alive))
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
        assert_eq!(state.account_limit(at_going(2_000)), None);
    }

    #[test]
    fn a_limited_account_is_limited_before_it_is_full() {
        let state = AccountState {
            limit: Some(reset_at(5_000)),
            ..AccountState::default()
        };
        assert!(matches!(
            state.availability("any-model", None, &|| 2, Some(2), at_going(1_000)),
            Availability::Limited(_)
        ));
        assert_eq!(
            state.availability("any-model", None, &|| 2, Some(2), at_going(5_000)),
            Availability::Full { max_runs: 2 }
        );
        assert_eq!(
            state.availability("any-model", None, &|| 1, Some(2), at_going(5_000)),
            Availability::Free
        );
    }

    #[test]
    fn only_backoffs_that_ran_out_get_a_probe() {
        let mut state = AccountState {
            models: BTreeMap::from([
                ("neon".to_string(), backoff(1_000, None)),
                ("helium".to_string(), backoff(5_000, None)),
            ]),
            ..AccountState::default()
        };
        state.claim_probe("neon", &run("neon-1"), 2_000);
        assert_eq!(state.models["neon"], backoff(1_000, Some("neon-1")));
        state.claim_probe("helium", &run("helium-1"), 2_000);
        assert_eq!(
            state.models["helium"],
            backoff(5_000, None),
            "its backoff hasn't run out"
        );
    }

    #[test]
    fn an_account_without_max_runs_doesnt_count_its_runs() {
        let uncounted = || -> usize { panic!("counted the runs of an account with no max_runs") };
        assert_eq!(
            AccountState::default().availability("any-model", None, &uncounted, None, at_going(1_000)),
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
            state.availability("gpt-6.2-sol", Some(&run("astra-2")), &|| 0, None, at_going(2_000)),
            Availability::Free,
            "the next run may try the limits"
        );
    }

    #[test]
    fn a_limit_on_the_account_doesnt_hide_one_on_a_model() {
        let state = AccountState {
            limit: Some(reset_at(9_000)),
            models: BTreeMap::from([("neon".to_string(), backoff(1_000, Some("neon-1")))]),
            quotas: read_at_1000(vec![quota("Gemini Models", 1.0, Some(9_000), covering(&["helium"]))]),
            ..AccountState::default()
        };
        let in_effect = state.in_effect(&["neon", "helium"], at_going(2_000));
        let held: Vec<(&Scope, &Cause)> = in_effect.iter().map(|limit| (&limit.scope, &limit.cause)).collect();
        assert_eq!(
            held,
            [
                (&Scope::Account, &Cause::Message("try again later".into())),
                (&model("neon"), &Cause::Message("credits too low".into())),
                (&model("helium"), &used_up("Gemini Models")),
            ]
        );
        let ended_scopes: Vec<Scope> = state
            .in_effect(&["neon"], at_ended(2_000))
            .into_iter()
            .map(|limit| limit.scope)
            .collect();
        assert_eq!(
            ended_scopes,
            [Scope::Account, model("helium")],
            "neon's probe ended, while the account limit and helium's used-up quota still hold"
        );
    }

    #[test]
    fn every_model_a_limit_or_a_used_up_quota_holds_is_listed_once_whether_or_not_a_route_uses_it() {
        let state = AccountState {
            models: BTreeMap::from([
                ("gemini-4-neon".to_string(), backoff(5_000, None)),
                ("example-model".to_string(), backoff(5_000, None)),
            ]),
            quotas: read_at_1000(vec![
                quota(
                    "Gemini Models",
                    1.0,
                    Some(5_000),
                    covering(&["gemini-4-neon", "gemini-4-carbon", "example-model"]),
                ),
                quota("Gemini weekly", 1.0, Some(8_000), covering(&["gemini-4-carbon"])),
                quota("Claude models", 1.0, Some(5_000), covering(&["Claude Opus 5.5"])),
                quota("Everything", 1.0, Some(5_000), Covers::All),
                quota("Spare", 0.4, Some(5_000), covering(&["gemini-helium"])),
            ]),
            ..AccountState::default()
        };
        let routed = ["gemini-4-neon", "claude-opus-5-5"];
        let held: Vec<(Scope, Cause)> = state
            .in_effect(&routed, at_going(2_000))
            .into_iter()
            .map(|limit| (limit.scope, limit.cause))
            .collect();
        assert_eq!(
            held,
            [
                (model("example-model"), Cause::Message("credits too low".into())),
                (model("gemini-4-neon"), Cause::Message("credits too low".into())),
                (model("gemini-4-carbon"), used_up("Gemini weekly")),
                (model("claude-opus-5-5"), used_up("Claude models")),
                (Scope::Account, used_up("Everything")),
            ],
            "one hold a scope, the one that lifts last, and a route's model by its id however the quota spells it"
        );
        assert!(state.in_effect(&routed, at_going(8_000)).is_empty());
    }

    /// Neon on a limit it hit at 2,000 with no reset time, with `before` the
    /// quotas read just after.
    fn backing_off(before: Vec<Quota>) -> AccountState {
        let mut state = AccountState::default();
        state.record_limit(&model("neon"), "credits too low", None, 2_000);
        state.record_quotas(before, 2_000);
        state
    }

    fn weekly(used: f64, resets_at: u64) -> Quota {
        quota("Weekly", used, Some(resets_at), covering(&["neon", "helium"]))
    }

    #[test]
    fn a_backoff_ends_once_the_quota_behind_it_is_read_after_its_reset() {
        let mut state = backing_off(vec![weekly(0.99, 3_000)]);
        state.record_quotas(vec![weekly(0.99, 3_000)], 2_999);
        assert!(state.models.contains_key("neon"), "the week it was hit in goes on");
        state.record_quotas(vec![weekly(0.01, 9_000)], 3_000);
        assert_eq!(available(&state, "neon", 3_000), Availability::Free);
    }

    #[test]
    fn a_run_trying_a_limit_holds_nothing_back_once_its_quota_has_reset() {
        let mut state = backing_off(vec![weekly(0.99, 90_000)]);
        state.claim_probe("neon", &run("neon-1"), 80_000);
        assert!(matches!(
            available(&state, "neon", 90_000),
            Availability::Limited(LimitInEffect {
                lifts: Lifts::Probe(_),
                ..
            })
        ));
        state.record_quotas(vec![weekly(0.01, 99_000)], 90_000);
        assert_eq!(available(&state, "neon", 90_000), Availability::Free);
    }

    #[test]
    fn a_backoff_outlasts_the_reset_of_a_quota_that_had_more_room_than_another() {
        let five_hour = |used, resets_at| quota("Five-hour", used, Some(resets_at), covering(&["neon"]));
        let mut state = backing_off(vec![weekly(0.99, 9_000), five_hour(0.2, 3_000)]);
        state.record_quotas(vec![weekly(0.99, 9_000), five_hour(0.0, 6_000)], 3_000);
        assert!(state.models.contains_key("neon"));
    }

    #[test]
    fn quotas_read_after_a_reset_end_only_the_limits_they_cover() {
        let mut state = backing_off(vec![weekly(0.99, 3_000)]);
        for scope in [model("opus"), Scope::Account] {
            state.record_limit(&scope, "credits too low", None, 2_000);
        }
        state.record_limit(&model("helium"), "back at 5,000", Some(5_000), 2_000);
        state.record_quotas(vec![weekly(0.01, 9_000)], 3_000);
        assert_eq!(state.models.keys().collect::<Vec<_>>(), ["helium", "opus"]);
        assert!(state.limit.is_some());
    }

    #[test]
    fn a_limit_hit_since_a_quota_reset_backs_off() {
        let mut state = backing_off(vec![weekly(0.99, 3_000)]);
        state.record_limit(&model("neon"), "credits too low", None, 3_500);
        state.record_quotas(vec![weekly(0.01, 9_000)], 3_500);
        assert!(state.models.contains_key("neon"));
    }

    #[test]
    fn clearing_an_account_forgets_its_used_up_quotas() {
        let on_neon =
            |name: &str, used: f64, resets_at: u64| quota(name, used, Some(resets_at), covering(&["gemini-4-neon"]));
        let mut state = AccountState {
            models: BTreeMap::from([("gemini-helium".to_string(), backoff(5_000, None))]),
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
        let forgot = |limits, quotas| Forgot {
            limits,
            quotas,
            used_up_window: false,
        };
        assert_eq!(state.clear(at_going(2_000)), forgot(1, 1));
        assert_eq!(available(&state, "gemini-4-neon", 2_000), Availability::Free);
        assert_eq!(available(&state, "gemini-helium", 2_000), Availability::Free);
        let kept: Vec<&str> = quotas(&state).iter().map(|q| q.name.as_str()).collect();
        assert_eq!(
            kept,
            ["Gemini five-hour", "Gemini daily"],
            "quotas with room, or that reset already, hold nothing"
        );
        assert_eq!(state.clear(at_going(2_000)), forgot(0, 0));
    }

    fn usage(status: UsageStatus, resets_at: Option<u64>) -> Option<Usage> {
        Some(Usage {
            at: 1_000,
            status,
            window: Window::Minutes(FIVE_HOURS_MINS),
            utilization: None,
            resets_at,
        })
    }

    #[test]
    fn a_usage_reading_is_dropped_once_its_window_resets() {
        let state = AccountState {
            usage: usage(UsageStatus::Rejected, Some(5_000)),
            ..AccountState::default()
        };
        assert_eq!(state.current_usage(4_999), state.usage);
        assert_eq!(state.current_usage(5_000), None, "the window it describes is over");

        let undated = AccountState {
            usage: usage(UsageStatus::AllowedWarning, None),
            ..AccountState::default()
        };
        assert_eq!(
            undated.current_usage(u64::MAX),
            undated.usage,
            "a reading with no reset time stands until the next one"
        );
    }

    #[test]
    fn clear_forgets_a_used_up_usage_reading() {
        let mut state = AccountState {
            usage: usage(UsageStatus::Rejected, Some(5_000)),
            ..AccountState::default()
        };
        assert!(state.clear(at_going(2_000)).used_up_window);
        assert_eq!(state.usage, None);

        let close = usage(UsageStatus::AllowedWarning, Some(5_000));
        let mut state = AccountState {
            usage: close.clone(),
            ..AccountState::default()
        };
        assert_eq!(state.clear(at_going(2_000)), Forgot::default());
        assert_eq!(state.usage, close, "a reading with room left holds nothing to forget");
    }

    #[test]
    fn clear_counts_only_what_was_holding_runs_back() {
        let lapsed = || AccountState {
            limit: Some(Limit {
                since: 0,
                last_hit: 0,
                message: "out of usage".into(),
                reset: Reset::At(5_000),
            }),
            models: BTreeMap::from([("gemini-4-neon".to_string(), backoff(5_000, Some("neon-000001")))]),
            usage: usage(UsageStatus::Rejected, Some(5_000)),
            ..AccountState::default()
        };

        let mut state = lapsed();
        assert_eq!(
            state.clear(at_ended(4_999)),
            Forgot {
                limits: 2,
                quotas: 0,
                used_up_window: true
            }
        );

        let mut state = lapsed();
        assert_eq!(
            state.clear(at_ended(5_000)),
            Forgot::default(),
            "each reset has passed, so the account was free already"
        );
        assert_eq!(state, AccountState::default(), "what had lapsed is gone all the same");

        let mut state = lapsed();
        assert_eq!(
            state.clear(at_going(5_000)).limits,
            1,
            "a run still probing neon's limit holds the others back"
        );
    }

    #[test]
    fn a_used_up_quota_limits_the_models_it_covers_until_it_resets() {
        let state = AccountState {
            quotas: read_at_1000(vec![
                quota(
                    "Gemini Models",
                    1.0,
                    Some(5_000),
                    covering(&["gemini-neon", "gemini-carbon"]),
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
            available(&state, "gemini-4-carbon", 2_000),
            Availability::Limited(LimitInEffect {
                scope: model("gemini-4-carbon"),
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
    fn a_quota_names_each_model_by_the_id_that_is_the_same_model() {
        let read = quota(
            "Claude and GPT models",
            1.0,
            None,
            covering(&["claude-opus-5.5", "gemini-carbon", "gemini-4", "gpt-oss-120b"]),
        );
        assert_eq!(
            read.naming_models_by(&["gemini-4-neon", "gemini-4-carbon", "claude-opus-5-5"])
                .covers,
            covering(&["claude-opus-5-5", "gemini-4-carbon", "gemini-4", "gpt-oss-120b"]),
            "a name that only covers an id, or that no id is, stays the harness's"
        );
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
        assert_eq!(on_models.account_limit(at_going(2_000)), None);
        assert_eq!(available(&on_models, "gpt-6.2-sol", 2_000), Availability::Free);
        let scopes = |state: &AccountState| -> Vec<Scope> {
            state
                .in_effect(&["gemini-4-neon", "gpt-6.2-sol"], at_going(2_000))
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
            .account_limit(at_going(2_000))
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
                update(&settings, "agy", |state| state.record_success("any-model", 2_000)),
                Update::NotRun(_)
            ),
            "a change would overwrite what the file holds"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), broken);
    }

    #[test]
    fn an_unreadable_state_names_the_clear_its_reader_can_make() {
        let unreadable = Unreadable {
            account: "agy".into(),
            file: "/state/agy.json".into(),
            error: "expected value".into(),
        };
        let cli = "can't read the agy account's state in /state/agy.json: expected value. \
                   `brigade capacity --clear agy` replaces it, forgetting the account's limits";
        assert_eq!(unreadable.message_for(None), cli);
        assert_eq!(unreadable.to_string(), cli);
        assert_eq!(
            unreadable.message_for(Some("Codex")),
            "can't read the agy account's state in /state/agy.json: expected value. The `clear_limits` tool \
             with `\"account\": \"agy\"` replaces it, forgetting the account's limits"
        );
    }

    #[test]
    fn clearing_an_account_whose_state_cant_be_read_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let (file, _) = unparseable_state(&settings);

        let Ok(Cleared::Replaced(unreadable)) = clear(&settings, "agy", at_going(2_000)) else {
            panic!("clear is the way out of a state file brigade can't read")
        };
        assert_eq!(unreadable.file, file);
        assert_eq!(load(&settings, "agy"), Ok(AccountState::default()));
        assert_eq!(
            clear(&settings, "agy", at_going(2_000)),
            Ok(Cleared::Forgot(Forgot::default()))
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
            update(&settings, "agy", |state| state.clear(at_going(1_000))),
            Update::Saved(Forgot::default())
        );
        assert!(
            !state_file(&settings, "agy").exists(),
            "an account nothing was recorded for gets no state file"
        );

        update(&settings, "agy", |state| state.record_quotas(Vec::new(), 1_000))
            .saved()
            .unwrap();
        assert_eq!(
            load(&settings, "agy").unwrap().quotas,
            Some(QuotaReading {
                read_at: 1_000,
                quotas: Vec::new()
            })
        );
    }

    #[test]
    fn a_state_file_that_cant_be_read_is_unreadable_not_empty() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        fs::create_dir_all(state_file(&settings, "agy")).unwrap();
        assert!(load(&settings, "agy").is_err(), "a limit in it would be missed");
    }

    #[test]
    fn the_backoff_doubles_and_never_passes_eight_hours() {
        let mut state = AccountState::default();
        let mut at = 1_000;
        let mut waits = Vec::new();
        for _ in 0..6 {
            let Lifts::RetryAt(retry_at) = state.record_limit(&model("helium"), "no", None, at).lifts else {
                panic!("a limit with no reset time is tried again after a backoff")
            };
            waits.push((retry_at - at) / 60);
            at = retry_at;
        }
        assert_eq!(waits, [30, 60, 120, 240, 480, 480]);
    }

    #[test]
    fn stored_account_states_are_kept_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        fs::create_dir_all(accounts_dir(&settings)).unwrap();
        crate::stored_fixtures::assert_kept("account", |kept| {
            fs::write(state_file(&settings, "read"), kept).unwrap();
            save(&settings, "written", &load(&settings, "read").unwrap()).unwrap();
            fs::read(state_file(&settings, "written")).unwrap()
        });
    }
}
