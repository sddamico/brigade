//! The roster: a catalog of the agents brigade knows, and the accounts that
//! offer them. An account opts into catalog agents by name, or defines agents
//! of its own. An agent several accounts offer has a route through each, and a
//! run takes the first route with capacity, in account order.

use crate::custom::CustomHarness;
use crate::effort::{self, Effort};
use crate::harness::{self, BuiltIn, Harness, Host};
use crate::names::{NAME_RULE, is_valid_name};
use crate::stored::harness::customs;
use crate::stored::text;
use crate::vars::{Env, NeededBy, Resolved, UnsetVar, is_blank};
use crate::words::listing;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

const BUILT_IN: &str = include_str!("../roster.toml");

/// The name of the generic forwarder every harness gets, so no roster agent may
/// take it.
pub const FORWARD: &str = "forward";

/// A named intelligence a task can go to, and where it runs: an agent is in
/// the roster because an account offers it.
#[derive(Clone, Debug, PartialEq)]
pub struct Agent {
    pub name: String,
    /// As the roster writes it.
    pub description: String,
    /// What the agent is best at, for whoever picks agents for tasks.
    pub best_for: Option<String>,
    pub benchmark: Option<Benchmark>,
    /// The agent a run switches to when every route of this one is limited.
    pub fallback: Option<String>,
    pub defined_by: DefinedBy,
    pub routes: Routes,
}

impl Agent {
    /// Whether `host` gets a brigade forwarder for the agent. One from the
    /// host's own family, which its first route's harness says, runs on the
    /// host's ordinary subagents instead, so brigade never stands in for them.
    /// A catalog agent is the host's own model whatever login offers it, but an
    /// agent an account defines with env or args of its own is something else:
    /// an ordinary subagent runs with the session's login and model server.
    pub fn forwarded_in(&self, host: &Host) -> bool {
        let route = &self.routes.first;
        route.harness.name() != host.name()
            || (self.defined_by == DefinedBy::Account && (!route.env.is_empty() || !route.args.is_empty()))
    }
}

/// An agent's routes, or what is said of each, in account order: at least one.
#[derive(Clone, Debug, PartialEq)]
pub struct Routes<T = Route> {
    /// The one a run tries first.
    pub first: T,
    pub rest: Vec<T>,
}

impl<T> Routes<T> {
    pub fn only(first: T) -> Routes<T> {
        Routes {
            first,
            rest: Vec::new(),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        std::iter::once(&self.first).chain(&self.rest)
    }

    pub fn as_ref(&self) -> Routes<&T> {
        Routes {
            first: &self.first,
            rest: self.rest.iter().collect(),
        }
    }

    /// The ones `keep` holds for, or None when it holds for none.
    pub fn filter(self, keep: impl Fn(&T) -> bool) -> Option<Routes<T>> {
        let mut kept = self.into_iter().filter(keep);
        Some(Routes {
            first: kept.next()?,
            rest: kept.collect(),
        })
    }
}

impl<T> IntoIterator for Routes<T> {
    type Item = T;
    type IntoIter = std::iter::Chain<std::iter::Once<T>, std::vec::IntoIter<T>>;

    fn into_iter(self) -> Self::IntoIter {
        std::iter::once(self.first).chain(self.rest)
    }
}

/// What in the roster defines an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefinedBy {
    /// A catalog entry, which accounts opt into.
    Catalog,
    /// An account, as an agent of its own.
    Account,
}

/// The credentials a route's runs draw on, and so share usage limits with.
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub name: String,
    /// The harness its catalog agents run in; an account of only its own
    /// agents may have none.
    pub harness: Option<Harness>,
    /// How many runs the account serves at once; no cap when unset.
    pub max_runs: Option<u32>,
    /// An OpenAI-style model list (`/v1/models`) saying which model the
    /// account's server has loaded.
    pub models_url: Option<String>,
    /// For everything brigade starts on the account: its runs, and reading its
    /// usage.
    pub env: BTreeMap<String, String>,
    pub args: Vec<String>,
    pub source: Source,
    /// The agents it offers, in its entry's order.
    agents: Vec<String>,
}

impl Account {
    pub fn resolve(&self, vars: &Env) -> Result<Resolved<()>, UnsetVar> {
        NeededBy::Account(self.name.clone()).resolve((), &self.env, &self.args, vars)
    }
}

/// An agent as one account offers it: what a run on it starts there.
#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub agent: String,
    pub account: String,
    pub harness: Harness,
    pub model: String,
    /// None leaves the effort to the harness's own default.
    pub effort: Option<Effort>,
    /// The efforts it takes: its model's in its harness.
    pub efforts: Vec<Effort>,
    /// The account's, then the agent's own.
    pub env: BTreeMap<String, String>,
    pub args: Vec<String>,
}

impl Route {
    pub fn resolve(&self, vars: &Env) -> Result<Resolved, UnsetVar> {
        let needed = NeededBy::route(&self.agent, &self.account);
        needed.resolve(needed.expand_model(&self.model, vars)?, &self.env, &self.args, vars)
    }

    /// The model as a listing names it: the template when a variable it reads
    /// isn't set or leaves it blank, beside the route's state, which names that
    /// variable.
    pub fn listed_model(&self, vars: &Env) -> String {
        NeededBy::route(&self.agent, &self.account)
            .expand_model(&self.model, vars)
            .unwrap_or_else(|_| self.model.clone())
    }

    /// The model this route's account keeps limits and usage by: its model
    /// with variables expanded, and with any effort suffix stripped.
    pub fn limit_model(&self, vars: &Env) -> Result<String, UnsetVar> {
        let model = NeededBy::route(&self.agent, &self.account).expand_model(&self.model, vars)?;
        Ok(harness::model_id(&self.harness, &model).model.to_string())
    }
}

/// How an agent's model scored on a benchmark, for comparing agents when
/// picking one for a task.
#[derive(Clone, Debug, PartialEq)]
pub struct Benchmark {
    pub source: BenchmarkSource,
    /// Its score on the source's index, out of 100.
    pub intelligence: f64,
    /// What one of the index's tasks cost, in US dollars, through the source's
    /// providers; unset for a model run on the user's own hardware.
    pub cost_per_task: Option<f64>,
    pub minutes_per_task: Option<f64>,
    /// The effort the figures were measured at.
    pub effort: Option<Effort>,
}

/// Where benchmark figures come from, and when they were read.
#[derive(Clone, Debug, PartialEq)]
pub struct BenchmarkSource {
    /// What the roster calls it, e.g. `aa`.
    pub key: String,
    pub name: String,
    pub url: String,
    /// A date, YYYY-MM-DD.
    pub read: String,
}

/// What a local server's model is, for an account that serves whichever model
/// is loaded: matched by the id the server reports.
#[derive(Clone, Debug, PartialEq)]
pub struct ServedModel {
    pub id: String,
    pub description: Option<String>,
    pub best_for: Option<String>,
    pub benchmark: Option<Benchmark>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    BuiltIn,
    User,
}

/// The roster file something was read from, for saying where a problem is.
/// Written as the file's path, and as null for the built-in roster.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Origin {
    BuiltIn,
    User(PathBuf),
}

impl Origin {
    fn source(&self) -> Source {
        match self {
            Origin::BuiltIn => Source::BuiltIn,
            Origin::User(_) => Source::User,
        }
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Origin::BuiltIn => f.write_str("built-in roster"),
            Origin::User(path) => write!(f, "{}", path.display()),
        }
    }
}

#[derive(Debug)]
pub struct Roster {
    /// In the order their first routes come.
    agents: Vec<Agent>,
    accounts: Vec<Account>,
    served_models: Vec<ServedModel>,
    hosts: Vec<Host>,
    /// The catalog's agents no account offers, each with the harnesses the
    /// catalog has a model for it in.
    unoffered: BTreeMap<String, Vec<String>>,
    /// Harness name to the model ids the catalog has in it.
    catalog_models: BTreeMap<String, Vec<String>>,
    /// What the roster files turned off, each with the agents it took off its
    /// account.
    turned_off: Vec<Switched>,
    warnings: Vec<RosterWarning>,
}

/// Something in a roster file that loads but does nothing, for whoever reads
/// the roster to tell its user.
#[derive(Clone, Debug, PartialEq)]
pub enum RosterWarning {
    /// A `disabled_agents` entry naming an agent the account doesn't offer: a
    /// typo, or a catalog agent brigade has since dropped. It's no reason to
    /// stop brigade in every harness, so the roster loads without it.
    TurnsOffWhatItDoesntOffer {
        origin: Origin,
        account: String,
        agent: String,
        /// The agents it does offer.
        offers: Vec<String>,
    },
    /// An entry for an account the roster already has that neither defines
    /// anything nor turns anything off, so that account stays as it was.
    ChangesNothing { origin: Origin, account: String },
}

impl fmt::Display for RosterWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RosterWarning::TurnsOffWhatItDoesntOffer {
                origin,
                account,
                agent,
                offers,
            } => {
                let problem = format!(
                    "account `{account}` has `{agent}` in `disabled_agents`, but doesn't offer it, so that turns \
                     nothing off"
                );
                let hint = match offers.as_slice() {
                    [] => "it offers no agents: an entry that sets anything besides `enabled` and `disabled_agents` \
                           replaces the account of its name"
                        .to_string(),
                    offers => format!("try one of: {}", offers.join(", ")),
                };
                write!(f, "{origin}: {problem}; {hint}")
            }
            RosterWarning::ChangesNothing { origin, account } => write!(
                f,
                "{origin}: account `{account}` neither defines anything nor turns anything off, so the account of \
                 that name stays as it is; `enabled = false` turns it off, and an entry with a `harness` replaces it"
            ),
        }
    }
}

/// An account entry's key that turned something off, and where it is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnOff {
    pub account: String,
    #[serde(rename = "key")]
    pub by: Switch,
    #[serde(rename = "file")]
    pub origin: Origin,
}

/// The key of an account entry that turns something off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Switch {
    /// `enabled = false`: the account, and every agent it offers.
    Enabled,
    /// `disabled_agents`: the agents it names, on that account alone.
    DisabledAgents,
}

/// The key as a roster file has it.
impl fmt::Display for Switch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Switch::Enabled => "`enabled = false`",
            Switch::DisabledAgents => "`disabled_agents`",
        })
    }
}

/// "`disabled_agents` on account `agy`", without the file, which
/// `turned_off_by` names once for every turn-off in it.
impl fmt::Display for TurnOff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} on account `{}`", self.by, self.account)
    }
}

/// The turn-offs as a message says what turned something off: each file
/// once, after its turn-offs, but for `named`, the file the message is
/// already about.
pub fn turned_off_by(by: &[TurnOff], named: Option<&Origin>) -> String {
    let mut files: Vec<(&Origin, Vec<String>)> = Vec::new();
    for turn_off in by {
        match files.iter_mut().find(|(origin, _)| *origin == &turn_off.origin) {
            Some((_, keys)) => keys.push(turn_off.to_string()),
            None => files.push((&turn_off.origin, vec![turn_off.to_string()])),
        }
    }
    let files: Vec<String> = files
        .into_iter()
        .map(|(origin, keys)| {
            let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
            match named {
                Some(named) if named == origin => listing(&keys, "and"),
                _ => format!("{} in {origin}", listing(&keys, "and")),
            }
        })
        .collect();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    listing(&files, "and")
}

/// A turn-off and the agents it took off its account.
#[derive(Debug)]
struct Switched {
    turn_off: TurnOff,
    agents: Vec<String>,
}

#[derive(Debug)]
pub enum RosterError {
    Read {
        path: PathBuf,
        error: std::io::Error,
    },
    /// The file isn't TOML, or not a roster's tables and keys.
    Parse {
        origin: Origin,
        message: String,
    },
    /// The file reads as a roster, and one thing in it can't work.
    Invalid {
        origin: Origin,
        subject: Subject,
        problem: String,
    },
}

/// Why a name isn't one of the roster's agents.
#[derive(Clone, Debug, PartialEq)]
pub enum NoAgent {
    /// Not the catalog's either: `known` are the roster's agents.
    Unknown { name: String, known: Vec<String> },
    /// A catalog agent no account opts into, which an account on one of
    /// `harnesses` could.
    NotOffered { name: String, harnesses: Vec<String> },
    /// Every account that offered it turned it off, as `by` say.
    TurnedOff { name: String, by: Vec<TurnOff> },
}

impl NoAgent {
    pub fn name(&self) -> &str {
        match self {
            NoAgent::Unknown { name, .. } | NoAgent::NotOffered { name, .. } | NoAgent::TurnedOff { name, .. } => name,
        }
    }

    /// Reads on after the name: "neon isn't offered by any account". A
    /// message about the roster file `named` leaves that file's name out.
    fn is_not(&self, named: Option<&Origin>) -> String {
        match self {
            NoAgent::Unknown { .. } => "isn't in the roster".into(),
            NoAgent::NotOffered { .. } => "isn't offered by any account".into(),
            NoAgent::TurnedOff { by, .. } => format!("is turned off by {}", turned_off_by(by, named)),
        }
    }

    /// What to do instead. A user who turned an agent off meant to, so
    /// nothing is offered that would turn it back on.
    fn remedy(&self) -> Option<String> {
        Some(match self {
            NoAgent::TurnedOff { .. } => return None,
            NoAgent::Unknown { known, .. } => format!("try one of: {}", known.join(", ")),
            NoAgent::NotOffered { name, harnesses } => {
                let harnesses: Vec<&str> = harnesses.iter().map(String::as_str).collect();
                let harness = match harnesses.as_slice() {
                    [only] => format!("`harness = \"{only}\"`"),
                    _ => "one of those harnesses".to_string(),
                };
                format!(
                    "the catalog has it for {}, so declare an account in your roster with {harness} and `agents = \
                     [\"{name}\"]`",
                    listing(&harnesses, "or")
                )
            }
        })
    }

    /// `is_not`, then the remedy if there is one.
    fn reason(&self, named: Option<&Origin>) -> String {
        match self.remedy() {
            Some(remedy) => format!("{}; {remedy}", self.is_not(named)),
            None => self.is_not(named),
        }
    }
}

/// As a refused run says it: "no agent `x` in the roster; try one of: …".
impl fmt::Display for NoAgent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lead = match self {
            NoAgent::Unknown { name, .. } => format!("no agent `{name}` in the roster"),
            NoAgent::NotOffered { name, .. } => format!("no account offers `{name}`"),
            NoAgent::TurnedOff { name, .. } => format!("agent `{name}` {}", self.is_not(None)),
        };
        match self.remedy() {
            Some(remedy) => write!(f, "{lead}; {remedy}"),
            None => f.write_str(&lead),
        }
    }
}

/// Why a name isn't one of the roster's accounts.
#[derive(Clone, Debug, PartialEq)]
pub enum NoAccount {
    /// `known` are the roster's accounts.
    Unknown { name: String, known: Vec<String> },
    /// `enabled = false` on it, in `origin`.
    TurnedOff { name: String, origin: Origin },
}

impl fmt::Display for NoAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NoAccount::Unknown { name, known } => {
                let known: Vec<&str> = known.iter().map(String::as_str).collect();
                write!(
                    f,
                    "there's no account `{name}`; the accounts are {}",
                    listing(&known, "and")
                )
            }
            NoAccount::TurnedOff { name, origin } => {
                write!(f, "account `{name}` is turned off by {} in {origin}", Switch::Enabled)
            }
        }
    }
}

/// Why one agent can't be another's fallback.
#[derive(Clone, Debug, PartialEq)]
pub enum FallbackError {
    ItSelf,
    NoAgent(NoAgent),
}

/// Reads on after the agent's name: "sol can't fall back to itself".
impl fmt::Display for FallbackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason(None))
    }
}

impl FallbackError {
    /// As `Display` has it, for a message about the roster file `named`.
    fn reason(&self, named: Option<&Origin>) -> String {
        match self {
            FallbackError::ItSelf => "can't fall back to itself".into(),
            FallbackError::NoAgent(no_agent) => {
                format!(
                    "can't fall back to `{}`, which {}",
                    no_agent.name(),
                    no_agent.reason(named)
                )
            }
        }
    }
}

/// What in a roster a problem is with, by its name there.
#[derive(Clone, Debug, PartialEq)]
pub enum Subject {
    Agent(String),
    Account(String),
    ServedModel(String),
    Harness(String),
    BenchmarkSource(String),
}

impl fmt::Display for Subject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Subject::Agent(name) => write!(f, "agent `{name}`"),
            Subject::Account(name) => write!(f, "account `{name}`"),
            Subject::ServedModel(id) => write!(f, "served model `{id}`"),
            Subject::Harness(name) => write!(f, "harness `{name}`"),
            Subject::BenchmarkSource(key) => write!(f, "benchmark source `{key}`"),
        }
    }
}

impl fmt::Display for RosterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RosterError::Read { path, error } => write!(f, "can't read {}: {error}", path.display()),
            RosterError::Parse { origin, message } => write!(f, "{origin}: {message}"),
            RosterError::Invalid {
                origin,
                subject,
                problem,
            } => write!(f, "{origin}: {subject} {problem}"),
        }
    }
}

/// Builds the error for one subject of one roster file from what's wrong
/// with it.
fn problem_with<'a>(origin: &'a Origin, subject: Subject) -> impl Fn(String) -> RosterError + 'a {
    move |problem| RosterError::Invalid {
        origin: origin.clone(),
        subject: subject.clone(),
        problem,
    }
}

const NO_DESCRIPTION: &str = "needs a description";

fn name_rule() -> String {
    format!("needs a name that {NAME_RULE}")
}

/// `problem` with the names that would work in place of the one it's about.
fn with_choices<'a>(problem: String, known: impl IntoIterator<Item = &'a str>) -> String {
    let known: Vec<&str> = known.into_iter().collect();
    format!("{problem}; try one of: {}", known.join(", "))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RosterFile {
    #[serde(default)]
    benchmark_sources: BTreeMap<String, SourceEntry>,
    #[serde(default)]
    catalog: Vec<CatalogEntry>,
    #[serde(default)]
    served_model: Vec<ServedModelEntry>,
    #[serde(default)]
    account: Vec<AccountEntry>,
    #[serde(default, deserialize_with = "customs")]
    harness: Vec<CustomHarness>,
    /// Agent name to the agent its runs switch to on a usage limit.
    #[serde(default)]
    fallbacks: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceEntry {
    name: String,
    url: String,
    read: String,
}

/// A benchmark as the roster file writes it: its source by key.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BenchmarkEntry {
    source: String,
    intelligence: f64,
    #[serde(default)]
    cost_per_task: Option<f64>,
    #[serde(default)]
    minutes_per_task: Option<f64>,
    #[serde(default, with = "text")]
    effort: Option<Effort>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServedModelEntry {
    id: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    best_for: Option<String>,
    #[serde(default)]
    benchmark: Option<BenchmarkEntry>,
}

/// An agent any account can opt into: its model in each harness that has it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogEntry {
    name: String,
    description: String,
    #[serde(default)]
    best_for: Option<String>,
    #[serde(default)]
    benchmark: Option<BenchmarkEntry>,
    /// Harness name to the model id that harness calls it.
    models: BTreeMap<String, String>,
    /// Harness name to the efforts the model takes there: the harness's own
    /// where unset, and none where empty.
    #[serde(default, with = "text")]
    efforts: BTreeMap<String, Vec<Effort>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountEntry {
    name: String,
    /// False turns the account off, so a user can drop a built-in account they
    /// have no login for or don't want runs to spend.
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    /// Agents the account offers that runs mustn't use, e.g. ones a plan
    /// doesn't include.
    #[serde(default)]
    disabled_agents: Vec<String>,
    /// The harness its catalog agents run in.
    #[serde(default)]
    harness: Option<String>,
    /// Catalog agents the account offers.
    #[serde(default)]
    agents: Vec<String>,
    /// Agents of the account's own.
    #[serde(default)]
    agent: Vec<OwnAgent>,
    #[serde(default)]
    max_runs: Option<u32>,
    /// A model list (`/v1/models`) saying which model the account's server has
    /// loaded, for an account whose server switches models.
    #[serde(default)]
    models_url: Option<String>,
    /// For every run on the account, e.g. CLAUDE_CONFIG_DIR for a second login.
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    args: Vec<String>,
}

fn enabled_by_default() -> bool {
    true
}

impl AccountEntry {
    /// Whether the entry only switches an account or its agents off, which
    /// leaves the definition it's laid over in place, so a user can trim a
    /// built-in account without restating it.
    fn only_switches(&self) -> bool {
        let AccountEntry {
            name: _,
            enabled: _,
            disabled_agents: _,
            harness,
            agents,
            agent,
            max_runs,
            models_url,
            env,
            args,
        } = self;
        harness.is_none()
            && agents.is_empty()
            && agent.is_empty()
            && max_runs.is_none()
            && models_url.is_none()
            && env.is_empty()
            && args.is_empty()
    }

    /// Whether the entry is there to turn something off: it only switches,
    /// and switches something off.
    fn only_turns_off(&self) -> bool {
        self.only_switches() && (!self.enabled || !self.disabled_agents.is_empty())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnAgent {
    name: String,
    /// The account's harness when unset.
    #[serde(default)]
    harness: Option<String>,
    model: String,
    #[serde(default, with = "text")]
    effort: Option<Effort>,
    /// The efforts its model takes: its harness's own when unset, and none when
    /// empty.
    #[serde(default, with = "text")]
    efforts: Option<Vec<Effort>>,
    description: String,
    #[serde(default)]
    best_for: Option<String>,
    #[serde(default)]
    benchmark: Option<BenchmarkEntry>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    args: Vec<String>,
}

/// A roster file as read, and which one it is.
struct Loaded {
    file: RosterFile,
    origin: Origin,
}

/// An entry of a roster file, with the file it's from.
type Sourced<'a, T> = (&'a T, &'a Origin);

/// The built-in roster with the user's laid over it, each entry still as its
/// file wrote it.
#[derive(Default)]
struct Merged<'a> {
    benchmark_sources: BTreeMap<&'a str, Sourced<'a, SourceEntry>>,
    harnesses: Vec<Sourced<'a, CustomHarness>>,
    catalog: Vec<Sourced<'a, CatalogEntry>>,
    served_models: Vec<Sourced<'a, ServedModelEntry>>,
    accounts: Vec<MergedAccount<'a>>,
    fallbacks: BTreeMap<&'a str, Sourced<'a, String>>,
    warnings: Vec<RosterWarning>,
}

/// An account as the roster files lay it out: the entry that defines it, and
/// the one whose `enabled` and `disabled_agents` hold, which is a later entry
/// that only switches things off, or the definition itself.
struct MergedAccount<'a> {
    definition: Sourced<'a, AccountEntry>,
    switches: Sourced<'a, AccountEntry>,
}

/// What accounts draw on, checked and resolved once: the harnesses, the
/// benchmark sources, the catalog's agents and the served models.
struct Catalog<'a> {
    harnesses: Vec<&'a CustomHarness>,
    benchmark_sources: BTreeMap<&'a str, BenchmarkSource>,
    agents: Vec<CatalogAgent<'a>>,
    served_models: Vec<ServedModel>,
}

struct CatalogAgent<'a> {
    entry: &'a CatalogEntry,
    origin: &'a Origin,
    benchmark: Option<Benchmark>,
}

impl Catalog<'_> {
    fn harness(&self, name: &str) -> Option<Harness> {
        BuiltIn::parse(name).map(Harness::BuiltIn).or_else(|| {
            self.harnesses
                .iter()
                .find(|h| h.name == name)
                .map(|h| Harness::Custom(Box::new((*h).clone())))
        })
    }

    /// The harness `name` names, or what's wrong with the name, to follow
    /// "names" or "runs in".
    fn known_harness(&self, name: &str) -> Result<Harness, String> {
        self.harness(name).ok_or_else(|| {
            let custom = self.harnesses.iter().map(|harness| harness.name.as_str());
            let built_in = BuiltIn::ALL.into_iter().map(|harness| -> &str { harness.name() });
            with_choices(
                format!("`{name}`, which isn't a harness brigade knows"),
                built_in.chain(custom),
            )
        })
    }

    fn agent(&self, name: &str) -> Option<&CatalogAgent<'_>> {
        self.agents.iter().find(|agent| agent.entry.name == name)
    }

    /// The benchmark an entry writes, with its source in full, or what's wrong
    /// with it.
    fn benchmark(&self, entry: Option<&BenchmarkEntry>) -> Result<Option<Benchmark>, String> {
        let Some(entry) = entry else { return Ok(None) };
        let source = self.benchmark_sources.get(entry.source.as_str()).ok_or_else(|| {
            with_choices(
                format!(
                    "has a benchmark from `{}`, which isn't a benchmark source",
                    entry.source
                ),
                self.benchmark_sources.keys().copied(),
            )
        })?;
        if !(0.0..=100.0).contains(&entry.intelligence) {
            return Err(format!("scores {}, outside 0 to 100", entry.intelligence));
        }
        if entry.cost_per_task.is_some_and(|c| c < 0.0) || entry.minutes_per_task.is_some_and(|m| m < 0.0) {
            return Err("has a negative cost or time per task".into());
        }
        Ok(Some(Benchmark {
            source: source.clone(),
            intelligence: entry.intelligence,
            cost_per_task: entry.cost_per_task,
            minutes_per_task: entry.minutes_per_task,
            effort: entry.effort,
        }))
    }
}

impl Roster {
    pub fn built_in() -> Roster {
        #[expect(
            clippy::panic,
            reason = "it's embedded in the binary, and every test that loads a roster loads it"
        )]
        let roster =
            Roster::from_toml(BUILT_IN, None).unwrap_or_else(|e| panic!("the built-in roster is invalid: {e}"));
        roster
    }

    /// The built-in roster with the user roster at `user_file` laid over it.
    /// A missing user roster is not an error.
    pub fn load(user_file: &Path) -> Result<Roster, RosterError> {
        let user = match std::fs::read_to_string(user_file) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(RosterError::Read {
                    path: user_file.to_path_buf(),
                    error,
                });
            }
        };
        Roster::from_toml(BUILT_IN, user.as_deref().map(|text| (user_file, text)))
    }

    /// The roster `built_in` writes, with the user's, given as its file and
    /// text, laid over it: the user's catalog entries and accounts replace
    /// the built-in ones of the same name and add the rest.
    pub fn from_toml(built_in: &str, user: Option<(&Path, &str)>) -> Result<Roster, RosterError> {
        let built_in = parse(built_in, Origin::BuiltIn)?;
        let user = user
            .map(|(file, text)| parse(text, Origin::User(file.to_path_buf())))
            .transpose()?;
        Roster::build(&built_in, user.as_ref())
    }

    fn build(built_in: &Loaded, user: Option<&Loaded>) -> Result<Roster, RosterError> {
        let merged = merge(built_in, user)?;
        let catalog = resolve_catalog(&merged)?;
        let mut roster = build_routes(&merged, catalog)?;
        roster.set_fallbacks(&merged.fallbacks)?;
        Ok(roster)
    }

    /// Fallbacks name agents from the whole roster, built-in ones included, so
    /// they're checked once every account is in.
    fn set_fallbacks(&mut self, fallbacks: &BTreeMap<&str, Sourced<'_, String>>) -> Result<(), RosterError> {
        for (&name, &(fallback, origin)) in fallbacks {
            let invalid = problem_with(origin, Subject::Agent(name.to_string()));
            self.check_fallback(name, fallback)
                .map_err(|error| invalid(error.reason(Some(origin))))?;
            if let Err(no_agent) = self.find_agent(name) {
                return Err(invalid(format!(
                    "has a fallback, but {}",
                    no_agent.reason(Some(origin))
                )));
            }
            for agent in self.agents.iter_mut().filter(|agent| agent.name == name) {
                agent.fallback = Some(fallback.clone());
            }
        }
        Ok(())
    }

    /// Whether `fallback` can take over runs of `agent`, as the roster's
    /// `[fallbacks]` or a call may ask: the fallback's agent when it can.
    pub fn check_fallback(&self, agent: &str, fallback: &str) -> Result<&Agent, FallbackError> {
        if agent == fallback {
            return Err(FallbackError::ItSelf);
        }
        self.find_agent(fallback).map_err(FallbackError::NoAgent)
    }

    /// The agent `name`, or why the roster has none by that name.
    pub fn find_agent(&self, name: &str) -> Result<&Agent, NoAgent> {
        if let Some(agent) = self.agent(name) {
            return Ok(agent);
        }
        let by: Vec<TurnOff> = self
            .turned_off
            .iter()
            .filter(|switched| switched.agents.iter().any(|agent| agent == name))
            .map(|switched| switched.turn_off.clone())
            .collect();
        let name = name.to_string();
        Err(match self.unoffered.get(&name) {
            _ if !by.is_empty() => NoAgent::TurnedOff { name, by },
            Some(harnesses) => NoAgent::NotOffered {
                name,
                harnesses: harnesses.clone(),
            },
            None => NoAgent::Unknown {
                name,
                known: self.names().into_iter().map(String::from).collect(),
            },
        })
    }

    /// What in the roster files loaded but does nothing.
    pub fn warnings(&self) -> &[RosterWarning] {
        &self.warnings
    }

    /// What turned `agent` off on `account`, if anything did.
    pub fn turned_off_on(&self, account: &str, agent: &str) -> Option<&TurnOff> {
        self.turned_off
            .iter()
            .find(|switched| switched.turn_off.account == account && switched.agents.iter().any(|a| a == agent))
            .map(|switched| &switched.turn_off)
    }

    /// The account `name`, or why the roster has none by that name.
    pub fn find_account(&self, name: &str) -> Result<&Account, NoAccount> {
        if let Some(account) = self.account(name) {
            return Ok(account);
        }
        Err(
            match self.turned_off_accounts().find(|turn_off| turn_off.account == name) {
                Some(turn_off) => NoAccount::TurnedOff {
                    name: name.to_string(),
                    origin: turn_off.origin.clone(),
                },
                None => NoAccount::Unknown {
                    name: name.to_string(),
                    known: self.accounts.iter().map(|account| account.name.clone()).collect(),
                },
            },
        )
    }

    /// The accounts the roster files turned off with `enabled = false`.
    pub fn turned_off_accounts(&self) -> impl Iterator<Item = &TurnOff> {
        self.turned_off
            .iter()
            .map(|switched| &switched.turn_off)
            .filter(|turn_off| turn_off.by == Switch::Enabled)
    }

    /// The agents the roster files turned off that no account offers.
    pub fn turned_off_agents(&self) -> impl Iterator<Item = &str> {
        self.turned_off
            .iter()
            .flat_map(|switched| &switched.agents)
            .map(String::as_str)
            .filter(|name| self.agent(name).is_none())
    }

    /// Adds an agent as one more account offers it: only its route when an
    /// earlier account already said what the agent is.
    fn add_offer(&mut self, offered: Agent) {
        match self.agents.iter_mut().find(|agent| agent.name == offered.name) {
            Some(agent) => agent.routes.rest.extend(offered.routes),
            None => self.agents.push(offered),
        }
    }

    /// What the roster knows about the model a server reports it's serving.
    pub fn served_model(&self, id: &str) -> Option<&ServedModel> {
        self.served_models.iter().find(|m| m.id == id)
    }

    /// The harnesses brigade agents can be tagged in from: every built-in one,
    /// and each custom one with a `host` section.
    pub fn hosts(&self) -> &[Host] {
        &self.hosts
    }

    /// Every agent an account offers, in the order their first routes come.
    pub fn agents(&self) -> &[Agent] {
        &self.agents
    }

    pub fn agent(&self, name: &str) -> Option<&Agent> {
        self.agents.iter().find(|agent| agent.name == name)
    }

    pub fn names(&self) -> Vec<&str> {
        self.agents.iter().map(|agent| agent.name.as_str()).collect()
    }

    /// Every account, in the order runs try them.
    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    pub fn account(&self, name: &str) -> Option<&Account> {
        self.accounts.iter().find(|account| account.name == name)
    }

    /// The account a route of this roster runs on.
    pub fn account_of(&self, route: &Route) -> &Account {
        #[expect(
            clippy::expect_used,
            reason = "build_routes makes each route from an account it adds"
        )]
        let account = self
            .account(&route.account)
            .expect("a route is built from an account of its roster");
        account
    }

    /// The routes through an account, in the order it offers its agents.
    pub fn routes_on(&self, account: &str) -> Vec<&Route> {
        self.offered_on(account).map(|(_, route)| route).collect()
    }

    /// The agents an account offers, in its order, each with its route there.
    pub fn offered_on(&self, account: &str) -> impl Iterator<Item = (&Agent, &Route)> {
        self.account(account).into_iter().flat_map(|account| {
            account.agents.iter().filter_map(|name| {
                let agent = self.agent(name)?;
                let route = agent.routes.iter().find(|route| route.account == account.name)?;
                Some((agent, route))
            })
        })
    }

    /// The model ids runs on the account can name: its routes' models, with
    /// variables expanded and any effort suffix stripped, then the catalog's
    /// in its harness.
    pub fn model_ids(&self, account: &Account, env: &Env) -> Vec<String> {
        let catalog = account
            .harness
            .as_ref()
            .and_then(|harness| self.catalog_models.get(harness.name()))
            .into_iter()
            .flatten()
            .cloned();
        self.routes_on(&account.name)
            .into_iter()
            .filter_map(|route| route.limit_model(env).ok())
            .chain(catalog)
            .collect()
    }
}

fn parse(text: &str, origin: Origin) -> Result<Loaded, RosterError> {
    match toml::from_str(text) {
        Ok(file) => Ok(Loaded { file, origin }),
        Err(error) => Err(RosterError::Parse {
            origin,
            message: error.to_string(),
        }),
    }
}

/// Lays the user's roster over the built-in one: an entry replaces the one of
/// the same name, in its place, and the rest are added. A file that names one
/// thing twice is invalid.
fn merge<'a>(built_in: &'a Loaded, user: Option<&'a Loaded>) -> Result<Merged<'a>, RosterError> {
    let mut merged = Merged::default();
    for Loaded { file, origin } in std::iter::once(built_in).chain(user) {
        for (key, source) in &file.benchmark_sources {
            merged.benchmark_sources.insert(key.as_str(), (source, origin));
        }
        lay_over(&mut merged.harnesses, &file.harness, origin, Subject::Harness, |h| {
            &h.name
        })?;
        lay_over(&mut merged.catalog, &file.catalog, origin, Subject::Agent, |c| &c.name)?;
        lay_over(
            &mut merged.served_models,
            &file.served_model,
            origin,
            Subject::ServedModel,
            |m| &m.id,
        )?;
        lay_accounts_over(&mut merged.accounts, &file.account, origin, &mut merged.warnings)?;
        for (agent, fallback) in &file.fallbacks {
            merged.fallbacks.insert(agent.as_str(), (fallback, origin));
        }
    }
    Ok(merged)
}

fn lay_over<'a, T>(
    merged: &mut Vec<Sourced<'a, T>>,
    entries: &'a [T],
    origin: &'a Origin,
    subject: fn(String) -> Subject,
    name: fn(&T) -> &String,
) -> Result<(), RosterError> {
    let mut seen = HashSet::new();
    for entry in entries {
        if !seen.insert(name(entry)) {
            return Err(problem_with(origin, subject(name(entry).to_string()))(
                "is defined twice".into(),
            ));
        }
        match merged.iter_mut().find(|(existing, _)| name(existing) == name(entry)) {
            Some(existing) => *existing = (entry, origin),
            None => merged.push((entry, origin)),
        }
    }
    Ok(())
}

fn lay_accounts_over<'a>(
    merged: &mut Vec<MergedAccount<'a>>,
    entries: &'a [AccountEntry],
    origin: &'a Origin,
    warnings: &mut Vec<RosterWarning>,
) -> Result<(), RosterError> {
    let mut seen: HashMap<&str, &AccountEntry> = HashMap::new();
    for entry in entries {
        let invalid = problem_with(origin, Subject::Account(entry.name.clone()));
        if let Some(first) = seen.insert(&entry.name, entry) {
            return Err(invalid(match (first.only_turns_off(), entry.only_turns_off()) {
                (true, false) | (false, true) => {
                    "is defined twice; put `enabled` and `disabled_agents` in its definition".into()
                }
                _ => "is defined twice".into(),
            }));
        }
        let layer = (entry, origin);
        match merged
            .iter_mut()
            .find(|account| account.definition.0.name == entry.name)
        {
            Some(account) if entry.only_switches() => {
                if !entry.only_turns_off() {
                    warnings.push(RosterWarning::ChangesNothing {
                        origin: origin.clone(),
                        account: entry.name.clone(),
                    });
                }
                account.switches = layer;
            }
            Some(account) => {
                *account = MergedAccount {
                    definition: layer,
                    switches: layer,
                }
            }
            None if entry.only_turns_off() => {
                let known: Vec<&str> = merged
                    .iter()
                    .map(|account| account.definition.0.name.as_str())
                    .collect();
                return Err(invalid(format!(
                    "only turns things off, but there's no account of that name; the accounts are {}",
                    listing(&known, "and")
                )));
            }
            None => merged.push(MergedAccount {
                definition: layer,
                switches: layer,
            }),
        }
    }
    Ok(())
}

fn resolve_catalog<'a>(merged: &Merged<'a>) -> Result<Catalog<'a>, RosterError> {
    let mut catalog = Catalog {
        harnesses: Vec::new(),
        benchmark_sources: BTreeMap::new(),
        agents: Vec::new(),
        served_models: Vec::new(),
    };
    for (&key, &(source, origin)) in &merged.benchmark_sources {
        if !is_date(&source.read) {
            return Err(problem_with(origin, Subject::BenchmarkSource(key.to_string()))(
                format!("was read on `{}`, which isn't a YYYY-MM-DD date", source.read),
            ));
        }
        catalog.benchmark_sources.insert(
            key,
            BenchmarkSource {
                key: key.to_string(),
                name: source.name.clone(),
                url: source.url.clone(),
                read: source.read.clone(),
            },
        );
    }
    for &(harness, origin) in &merged.harnesses {
        let invalid = problem_with(origin, Subject::Harness(harness.name.clone()));
        if !is_valid_name(&harness.name) {
            return Err(invalid(name_rule()));
        }
        if BuiltIn::parse(&harness.name).is_some() {
            return Err(invalid("has a built-in harness's name".into()));
        }
        harness.check().map_err(invalid)?;
        catalog.harnesses.push(harness);
    }
    for &(model, origin) in &merged.served_models {
        let invalid = problem_with(origin, Subject::ServedModel(model.id.clone()));
        if model.description.as_deref().is_some_and(is_blank) {
            return Err(invalid(NO_DESCRIPTION.into()));
        }
        let benchmark = catalog.benchmark(model.benchmark.as_ref()).map_err(invalid)?;
        catalog.served_models.push(ServedModel {
            id: model.id.clone(),
            description: model.description.clone(),
            best_for: model.best_for.clone(),
            benchmark,
        });
    }
    for &(entry, origin) in &merged.catalog {
        let invalid = problem_with(origin, Subject::Agent(entry.name.clone()));
        check_agent_name(&entry.name).map_err(&invalid)?;
        if is_blank(&entry.description) {
            return Err(invalid(NO_DESCRIPTION.into()));
        }
        let names_harness = |name: &str| catalog.known_harness(name).map_err(|e| invalid(format!("names {e}")));
        for (name, model) in &entry.models {
            names_harness(name)?;
            if is_blank(model) {
                return Err(invalid(format!("needs a model for {name}")));
            }
        }
        for (name, efforts) in &entry.efforts {
            check_efforts(efforts, &names_harness(name)?).map_err(&invalid)?;
        }
        let benchmark = catalog.benchmark(entry.benchmark.as_ref()).map_err(&invalid)?;
        catalog.agents.push(CatalogAgent {
            entry,
            origin,
            benchmark,
        });
    }
    Ok(catalog)
}

/// The accounts, each one's routes, and the agents those routes are of. An
/// agent more than one account defines keeps what the first says of it.
fn build_routes(merged: &Merged<'_>, catalog: Catalog<'_>) -> Result<Roster, RosterError> {
    let mut roster = Roster {
        agents: Vec::new(),
        accounts: Vec::new(),
        served_models: Vec::new(),
        unoffered: BTreeMap::new(),
        catalog_models: BTreeMap::new(),
        turned_off: Vec::new(),
        warnings: merged.warnings.clone(),
        hosts: BuiltIn::ALL
            .into_iter()
            .map(Host::BuiltIn)
            .chain(catalog.harnesses.iter().filter_map(|harness| Host::custom(harness)))
            .collect(),
    };
    for &MergedAccount {
        definition: (account, origin),
        switches: (switches, switches_origin),
    } in &merged.accounts
    {
        let invalid = problem_with(origin, Subject::Account(account.name.clone()));
        let offers = || account.agents.iter().chain(account.agent.iter().map(|own| &own.name));
        let turn_off = |by| TurnOff {
            account: account.name.clone(),
            by,
            origin: switches_origin.clone(),
        };
        let (disabled, not_offered): (Vec<&String>, Vec<&String>) = switches
            .disabled_agents
            .iter()
            .partition(|name| offers().any(|n| n == *name));
        for name in not_offered {
            roster.warnings.push(RosterWarning::TurnsOffWhatItDoesntOffer {
                origin: switches_origin.clone(),
                account: account.name.clone(),
                agent: name.clone(),
                offers: offers().cloned().collect(),
            });
        }
        if !switches.enabled {
            roster.turned_off.push(Switched {
                turn_off: turn_off(Switch::Enabled),
                agents: offers().cloned().collect(),
            });
            continue;
        }
        if !disabled.is_empty() {
            roster.turned_off.push(Switched {
                turn_off: turn_off(Switch::DisabledAgents),
                agents: disabled.into_iter().cloned().collect(),
            });
        }
        let enabled = |name: &String| !switches.disabled_agents.contains(name);
        if !is_valid_name(&account.name) {
            return Err(invalid(name_rule()));
        }
        if account.max_runs == Some(0) {
            return Err(invalid("has max_runs 0, so it could never run anything".into()));
        }
        let harness = account
            .harness
            .as_deref()
            .map(|name| runs_in(name, &catalog))
            .transpose()
            .map_err(&invalid)?;
        let mut offered: Vec<String> = Vec::new();
        for name in account.agents.iter().filter(|name| enabled(name)) {
            let agent = catalog_offer(name, (account, origin), harness.as_ref(), &catalog, &offered)?;
            roster.add_offer(agent);
            offered.push(name.clone());
        }
        for own in account.agent.iter().filter(|own| enabled(&own.name)) {
            let agent = own_offer(own, (account, origin), &catalog, &offered)?;
            roster.add_offer(agent);
            offered.push(own.name.clone());
        }
        roster.accounts.push(Account {
            name: account.name.clone(),
            harness,
            max_runs: account.max_runs,
            models_url: account.models_url.clone(),
            env: account.env.clone(),
            args: account.args.clone(),
            source: origin.source(),
            agents: offered,
        });
    }
    roster.served_models = catalog.served_models;
    let harness_names: Vec<&str> = BuiltIn::ALL
        .into_iter()
        .map(|harness| -> &str { harness.name() })
        .chain(catalog.harnesses.iter().map(|harness| harness.name.as_str()))
        .collect();
    for CatalogAgent { entry, .. } in &catalog.agents {
        for (harness, model) in &entry.models {
            roster
                .catalog_models
                .entry(harness.clone())
                .or_default()
                .push(model.clone());
        }
        if roster.agent(&entry.name).is_none() {
            let harnesses = harness_names.iter().filter(|name| entry.models.contains_key(**name));
            roster
                .unoffered
                .insert(entry.name.clone(), harnesses.map(|name| name.to_string()).collect());
        }
    }
    Ok(roster)
}

/// The catalog agent `name` as `account` offers it, in the account's
/// `harness`. `offered` are the agents the account already offers.
fn catalog_offer(
    name: &str,
    (account, origin): Sourced<'_, AccountEntry>,
    harness: Option<&Harness>,
    catalog: &Catalog<'_>,
    offered: &[String],
) -> Result<Agent, RosterError> {
    let invalid = problem_with(origin, Subject::Account(account.name.clone()));
    let harness = harness.ok_or_else(|| invalid(format!("offers `{name}` but names no harness to run it in")))?;
    let CatalogAgent {
        entry,
        origin: entry_origin,
        benchmark,
    } = catalog.agent(name).ok_or_else(|| {
        invalid(with_choices(
            format!("offers `{name}`, which isn't in the catalog"),
            catalog.agents.iter().map(|agent| agent.entry.name.as_str()),
        ))
    })?;
    let model = entry
        .models
        .get(harness.name())
        .ok_or_else(|| match (origin, entry_origin) {
            // The user's entry dropped the model a built-in account runs it on.
            (Origin::BuiltIn, Origin::User(_)) => {
                problem_with(entry_origin, Subject::Agent(name.to_string()))(format!(
                    "has no {harness} model, but account `{}` of the built-in roster offers it",
                    account.name
                ))
            }
            _ => invalid(format!("offers `{name}`, which the catalog has no {harness} model for")),
        })?;
    if offered.iter().any(|other| other == name) {
        return Err(invalid(format!("offers `{name}` twice")));
    }
    Ok(Agent {
        name: name.to_string(),
        description: entry.description.clone(),
        best_for: entry.best_for.clone(),
        benchmark: benchmark.clone(),
        fallback: None,
        defined_by: DefinedBy::Catalog,
        routes: Routes::only(Route {
            agent: name.to_string(),
            account: account.name.clone(),
            harness: harness.clone(),
            model: model.clone(),
            effort: None,
            efforts: efforts_in(harness, entry.efforts.get(harness.name()).map(Vec::as_slice)),
            env: account.env.clone(),
            args: account.args.clone(),
        }),
    })
}

/// The agent `own` as `account`, which defines it, offers it. `offered` are
/// the agents the account already offers.
fn own_offer(
    own: &OwnAgent,
    (account, origin): Sourced<'_, AccountEntry>,
    catalog: &Catalog<'_>,
    offered: &[String],
) -> Result<Agent, RosterError> {
    let invalid = problem_with(origin, Subject::Agent(own.name.clone()));
    check_agent_name(&own.name).map_err(&invalid)?;
    if is_blank(&own.model) {
        return Err(invalid("needs a model".into()));
    }
    if is_blank(&own.description) {
        return Err(invalid(NO_DESCRIPTION.into()));
    }
    if catalog.agent(&own.name).is_some() {
        return Err(invalid(format!(
            "has a catalog agent's name; offer that agent with `agents = [\"{}\"]` on account `{}`",
            own.name, account.name
        )));
    }
    let harness = match own.harness.as_deref().or(account.harness.as_deref()) {
        Some(name) => runs_in(name, catalog).map_err(&invalid)?,
        None => return Err(invalid("names no harness, and its account doesn't either".into())),
    };
    if offered.contains(&own.name) {
        return Err(invalid(format!("is offered twice by account `{}`", account.name)));
    }
    let listed = own.efforts.as_deref();
    check_efforts(listed.unwrap_or_default(), &harness).map_err(&invalid)?;
    let efforts = efforts_in(&harness, listed);
    if let Some(effort) = own.effort.filter(|effort| !efforts.contains(effort)) {
        return Err(invalid(format!(
            "has effort `{effort}`, but takes {}",
            effort::phrase(&efforts)
        )));
    }
    let benchmark = catalog.benchmark(own.benchmark.as_ref()).map_err(&invalid)?;
    let mut env = account.env.clone();
    env.extend(own.env.clone());
    Ok(Agent {
        name: own.name.clone(),
        description: own.description.clone(),
        best_for: own.best_for.clone(),
        benchmark,
        fallback: None,
        defined_by: DefinedBy::Account,
        routes: Routes::only(Route {
            agent: own.name.clone(),
            account: account.name.clone(),
            harness,
            model: own.model.clone(),
            effort: own.effort,
            efforts,
            env,
            args: account.args.iter().chain(&own.args).cloned().collect(),
        }),
    })
}

/// The harness an account or its own agent names, or what's wrong with the
/// name.
fn runs_in(name: &str, catalog: &Catalog<'_>) -> Result<Harness, String> {
    catalog.known_harness(name).map_err(|e| format!("runs in {e}"))
}

fn is_date(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    let digits = parts
        .iter()
        .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    let [y, m, d] = parts.as_slice() else { return false };
    if !digits || y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return false;
    }
    let (Ok(year), Ok(month), Ok(day)) = (y.parse::<u32>(), m.parse::<u32>(), d.parse::<u32>()) else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&day)
}

/// What's wrong with an agent's name, if anything.
fn check_agent_name(name: &str) -> Result<(), String> {
    if !is_valid_name(name) {
        return Err(name_rule());
    }
    if name == FORWARD {
        return Err(format!("can't be called `{FORWARD}`, the generic forwarder's name"));
    }
    Ok(())
}

/// The efforts a model takes in `harness`: the ones listed for it, if any, or
/// every one of the harness's when the roster has no list.
fn efforts_in(harness: &Harness, listed: Option<&[Effort]>) -> Vec<Effort> {
    listed.unwrap_or(harness.efforts()).to_vec()
}

/// What's wrong with the efforts a model is listed as taking in `harness`: the
/// first its harness doesn't take.
fn check_efforts(listed: &[Effort], harness: &Harness) -> Result<(), String> {
    let supported = harness.efforts();
    match listed.iter().find(|effort| !supported.contains(effort)) {
        Some(effort) => Err(format!(
            "takes effort `{effort}` in {harness}, which takes {}",
            effort::phrase(supported)
        )),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_id::RunId;
    use std::io::Write;

    #[test]
    fn a_read_date_has_to_be_on_the_calendar() {
        assert!(is_date("2026-11-27"));
        assert!(is_date("2028-02-29"));
        assert!(!is_date("2026-02-29"));
        assert!(!is_date("2026-02-31"));
        assert!(!is_date("2026-04-31"));
        assert!(!is_date("2026-13-01"));
        assert!(!is_date("2026-00-10"));
        assert!(!is_date("yesterday"));
    }

    fn user_roster(text: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file
    }

    fn routes<'a>(roster: &'a Roster, name: &str) -> Vec<&'a Route> {
        roster.agent(name).unwrap().routes.iter().collect()
    }

    fn route_accounts<'a>(roster: &'a Roster, name: &str) -> Vec<&'a str> {
        routes(roster, name).iter().map(|r| r.account.as_str()).collect()
    }

    #[test]
    fn an_agent_two_accounts_offer_is_one_agent_with_a_route_through_each() {
        let file = user_roster(
            r#"
            [[catalog]]
            name = "opus"
            description = "A test agent"
            models = { claude = "example-claude-model", agy = "example-agy-model" }
            efforts = { agy = ["low", "medium", "high"] }
            benchmark = { source = "aa", intelligence = 42 }

            [[account]]
            name = "agy"
            harness = "agy"
            agents = ["neon", "helium", "opus"]
            "#,
        );
        let roster = Roster::load(file.path()).unwrap();
        assert_eq!(roster.names().iter().filter(|n| **n == "opus").count(), 1);
        let opus = roster.agent("opus").unwrap();
        assert_eq!(opus.description, "A test agent", "as the catalog writes it");
        assert_eq!(opus.benchmark.as_ref().map(|b| b.intelligence), Some(42.0));

        assert_eq!(route_accounts(&roster, "opus"), ["claude", "agy"], "in account order");
        let [via_claude, via_agy] = routes(&roster, "opus")[..] else {
            panic!("two routes")
        };
        assert_eq!(via_claude.model, "example-claude-model");
        assert_eq!(via_claude.efforts, BuiltIn::Claude.efforts());
        assert_eq!(via_agy.model, "example-agy-model");
        assert_eq!(via_agy.harness, Harness::BuiltIn(BuiltIn::Agy));
        assert_eq!(via_agy.efforts, [Effort::Low, Effort::Medium, Effort::High]);
    }

    #[test]
    fn an_agent_two_accounts_define_is_what_the_first_says_it_is() {
        let roster = Roster::from_toml(
            r#"
            [[account]]
            name = "first"
            harness = "claude"
            [[account.agent]]
            name = "reader"
            model = "example-model-30b"
            description = "The first account's words"
            best_for = "reading"

            [[account]]
            name = "second"
            harness = "codex"
            [[account.agent]]
            name = "reader"
            model = "example-model-70b"
            description = "The second account's words"
            best_for = "writing"
            "#,
            None,
        )
        .unwrap();
        let [reader] = roster.agents() else { panic!("one agent") };
        assert_eq!(reader.description, "The first account's words");
        assert_eq!(reader.best_for.as_deref(), Some("reading"));
        let models: Vec<&str> = routes(&roster, "reader").iter().map(|r| r.model.as_str()).collect();
        assert_eq!(
            models,
            ["example-model-30b", "example-model-70b"],
            "each route keeps its own model"
        );
    }

    #[test]
    fn accounts_opt_in_and_out_and_define_their_own_agents() {
        let file = user_roster(
            r#"
            [[account]]
            name = "claude"
            harness = "claude"
            agents = ["fable", "opus"]

            [[account]]
            name = "local"

            [[account.agent]]
            name = "lab-claude"
            harness = "claude"
            model = "$LAB_MODEL"
            effort = "medium"
            description = "A lab model"
            env = { ANTHROPIC_BASE_URL = "$LAB_SERVER" }

            [[account.agent]]
            name = "lab-codex"
            harness = "codex"
            model = "$LAB_MODEL"
            description = "A lab model"
            "#,
        );
        let roster = Roster::load(file.path()).unwrap();
        assert!(
            roster.agent("sonnet").is_none(),
            "the user's claude account leaves sonnet out"
        );
        assert_eq!(route_accounts(&roster, "lab-claude"), ["local"]);
        let lab_claude = routes(&roster, "lab-claude")[0];
        assert_eq!(lab_claude.env["ANTHROPIC_BASE_URL"], "$LAB_SERVER");
        assert_eq!(lab_claude.effort, Some(Effort::Medium));
        assert_eq!(route_accounts(&roster, "lab-codex"), ["local"]);
        assert_eq!(roster.account("local").unwrap().source, Source::User);
        assert_eq!(roster.account("codex").unwrap().source, Source::BuiltIn);
        let names: Vec<&str> = roster.accounts().iter().map(|a| a.name.as_str()).collect();
        let built_in = Roster::built_in();
        let mut expected: Vec<&str> = built_in.accounts().iter().map(|a| a.name.as_str()).collect();
        expected.push("local");
        assert_eq!(
            names, expected,
            "an account that replaces a built-in one keeps its place, and the rest follow"
        );
    }

    #[test]
    fn an_accounts_max_runs_is_read_from_the_account() {
        let roster = Roster::from_toml(
            r#"
            [[account]]
            name = "local"
            harness = "claude"
            max_runs = 2
            [[account.agent]]
            name = "reader"
            model = "example-model-30b"
            description = "A test agent"

            [[account]]
            name = "idle"
            max_runs = 3
            "#,
            None,
        )
        .unwrap();
        let reader = routes(&roster, "reader")[0];
        assert_eq!(roster.account_of(reader).max_runs, Some(2));
        assert_eq!(
            roster.account("idle").unwrap().max_runs,
            Some(3),
            "an account has its cap whether or not it offers an agent"
        );
    }

    #[test]
    fn missing_user_roster_leaves_the_built_ins() {
        let roster = Roster::load(Path::new("/nonexistent/brigade/roster.toml")).unwrap();
        assert_eq!(roster.names(), Roster::built_in().names());
    }

    #[test]
    fn rejects_accounts_and_agents_that_cant_work() {
        for (text, problem) in [
            (
                "[[account]]\nname = \"x\"\nharness = \"codex\"\nagents = [\"neon\"]\n",
                "account `x` offers `neon`, which the catalog has no codex model for",
            ),
            (
                "[[account]]\nname = \"x\"\nharness = \"codex\"\nagents = [\"nope\"]\n",
                "account `x` offers `nope`, which isn't in the catalog",
            ),
            (
                "[[account]]\nname = \"x\"\nagents = [\"sol\"]\n",
                "account `x` offers `sol` but names no harness to run it in",
            ),
            (
                "[[account]]\nname = \"x\"\nharness = \"agy\"\n[[account.agent]]\nname = \"n\"\nmodel = \"m\"\neffort = \"ultra\"\ndescription = \"x\"\n",
                "agent `n` has effort `ultra`, but takes effort low, medium, high, xhigh",
            ),
            (
                "[[account]]\nname = \"x\"\nharness = \"codex\"\n[[account.agent]]\nname = \"forward\"\nmodel = \"m\"\ndescription = \"x\"\n",
                "agent `forward` can't be called `forward`",
            ),
            (
                "[[account]]\nname = \"x\"\nmax_runs = 0\n",
                "account `x` has max_runs 0",
            ),
            (
                "[[account]]\nname = \"x\"\nharness = \"claude\"\n[[account.agent]]\nname = \"n\"\nmodel = \"\"\ndescription = \"x\"\n",
                "agent `n` needs a model",
            ),
            (
                "[[account]]\nname = \"x\"\nharness = \"claude\"\n[[account.agent]]\nname = \"n\"\nmodel = \"  \"\ndescription = \"x\"\n",
                "agent `n` needs a model",
            ),
            (
                "[[account]]\nname = \"x\"\nharness = \"claude\"\n[[account.agent]]\nname = \"n\"\nmodel = \"m\"\ndescription = \"\"\n",
                "agent `n` needs a description",
            ),
            (
                "[[catalog]]\nname = \"z\"\ndescription = \" \"\nmodels = { claude = \"m\" }\n",
                "agent `z` needs a description",
            ),
            (
                "[[served_model]]\nid = \"example-model-30b\"\ndescription = \"\"\n",
                "served model `example-model-30b` needs a description",
            ),
            (
                "[[catalog]]\nname = \"z\"\ndescription = \"z\"\nmodels = { claude = \"m\", agy = \"\" }\n",
                "agent `z` needs a model for agy",
            ),
            (
                "[[account]]\nname = \"1lab\"\n",
                "account `1lab` needs a name that starts with a lowercase letter and has only lowercase letters, digits and hyphens",
            ),
        ] {
            let file = user_roster(text);
            let error = Roster::load(file.path()).unwrap_err().to_string();
            assert!(error.contains(problem), "{error}");
        }
    }

    #[test]
    fn a_name_that_isnt_in_the_roster_is_refused_with_the_ones_that_are() {
        let muse = "[[harness]]\nname = \"muse\"\nprogram = \"muse-code\"\nargs = [\"{model}\"]\n[harness.output]\nformat = \"text\"\n";
        let mine =
            "[benchmark_sources.mine]\nname = \"My runs\"\nurl = \"https://example.com\"\nread = \"2026-11-27\"\n";
        let example = "[[catalog]]\nname = \"example\"\ndescription = \"A test agent\"\nmodels = { muse = \"m\" }\n";
        for (text, problem) in [
            (
                format!("{muse}[[account]]\nname = \"x\"\nharness = \"nope\"\n"),
                "runs in `nope`, which isn't a harness brigade knows; try one of: claude, codex, agy, muse",
            ),
            (
                format!("{muse}[[catalog]]\nname = \"z\"\ndescription = \"z\"\nmodels = {{ nope = \"m\" }}\n"),
                "names `nope`, which isn't a harness brigade knows; try one of: claude, codex, agy, muse",
            ),
            (
                format!(
                    "{mine}[[catalog]]\nname = \"z\"\ndescription = \"z\"\nmodels = {{ agy = \"m\" }}\nbenchmark = {{ source = \"nope\", intelligence = 1 }}\n"
                ),
                "has a benchmark from `nope`, which isn't a benchmark source; try one of: aa, mine",
            ),
        ] {
            let (_, found) = invalid(&text);
            assert!(found.ends_with(problem), "{found}");
        }
        let (_, found) = invalid(&format!(
            "{muse}{example}[[account]]\nname = \"x\"\nharness = \"muse\"\nagents = [\"nope\"]\n"
        ));
        assert!(
            found.starts_with("offers `nope`, which isn't in the catalog; try one of: ")
                && found.ends_with(", example"),
            "the built-in catalog, then the user's: {found}"
        );
    }

    #[test]
    fn a_user_catalog_entry_that_drops_a_built_in_accounts_model_is_at_fault_itself() {
        let entry =
            "[[catalog]]\nname = \"opus\"\ndescription = \"My opus\"\nmodels = { agy = \"example-agy-model\" }\n";
        assert_eq!(
            invalid(entry),
            (
                Subject::Agent("opus".into()),
                "has no claude model, but account `claude` of the built-in roster offers it".into()
            )
        );
        assert_eq!(
            invalid(&format!(
                "{entry}[[account]]\nname = \"claude\"\nharness = \"claude\"\nagents = [\"opus\"]\n"
            )),
            (
                Subject::Account("claude".into()),
                "offers `opus`, which the catalog has no claude model for".into()
            ),
            "an account of the user's own is at fault for what it offers"
        );
    }

    #[test]
    fn a_catalog_agents_efforts_must_be_ones_its_harness_takes() {
        let file = user_roster(
            r#"
            [[catalog]]
            name = "example"
            description = "A test agent"
            models = { claude = "example-model-30b" }
            efforts = { claude = ["ultra"] }
            "#,
        );
        let error = Roster::load(file.path()).unwrap_err().to_string();
        assert!(
            error.ends_with(
                "agent `example` takes effort `ultra` in claude, which takes effort low, medium, high, xhigh, max"
            ),
            "{error}"
        );
    }

    #[test]
    fn an_own_agents_efforts_must_be_ones_its_harness_takes() {
        let file = user_roster(
            r#"
            [[account]]
            name = "local"

            [[account.agent]]
            name = "example"
            harness = "claude"
            model = "example-model-30b"
            efforts = ["ultra"]
            description = "A test agent"
            "#,
        );
        let error = Roster::load(file.path()).unwrap_err().to_string();
        assert!(
            error.ends_with(
                "agent `example` takes effort `ultra` in claude, which takes effort low, medium, high, xhigh, max"
            ),
            "{error}"
        );
    }

    #[test]
    fn an_agent_whose_efforts_are_empty_takes_none_and_one_without_them_takes_its_harnesss() {
        let roster = Roster::from_toml(
            r#"
            [[catalog]]
            name = "listed"
            description = "A test agent"
            models = { claude = "example-model-30b", codex = "example-model-30b" }
            efforts = { claude = [] }

            [[account]]
            name = "claude"
            harness = "claude"
            agents = ["listed"]
            [[account.agent]]
            name = "none"
            model = "example-model-30b"
            efforts = []
            description = "A test agent"
            [[account.agent]]
            name = "unset"
            model = "example-model-30b"
            description = "A test agent"

            [[account]]
            name = "codex"
            harness = "codex"
            agents = ["listed"]
            "#,
            None,
        )
        .unwrap();
        assert_eq!(routes(&roster, "none")[0].efforts, []);
        assert_eq!(routes(&roster, "unset")[0].efforts, BuiltIn::Claude.efforts());
        let [on_claude, on_codex] = routes(&roster, "listed")[..] else {
            panic!("two routes")
        };
        assert_eq!(on_claude.efforts, []);
        assert_eq!(on_codex.efforts, BuiltIn::Codex.efforts());

        assert_eq!(
            invalid(
                "[[account]]\nname = \"x\"\nharness = \"claude\"\n[[account.agent]]\nname = \"n\"\nmodel = \
                 \"m\"\neffort = \"high\"\nefforts = []\ndescription = \"x\"\n"
            ),
            (
                Subject::Agent("n".into()),
                "has effort `high`, but takes no effort levels".into()
            )
        );
    }

    #[test]
    fn rejects_unknown_fields() {
        let file = user_roster("[[account]]\nname = \"x\"\nsandbox = \"none\"\n");
        assert!(matches!(Roster::load(file.path()), Err(RosterError::Parse { .. })));
    }

    #[test]
    fn an_effort_brigade_doesnt_know_is_refused_by_its_place_in_the_file() {
        let catalog = "[[catalog]]\nname = \"n\"\ndescription = \"d\"\nmodels = { claude = \"m\" }\n";
        let own = "[[account]]\nname = \"x\"\nharness = \"claude\"\n[[account.agent]]\nname = \"n\"\nmodel = \"m\"\n";
        let harness = "[[harness]]\nname = \"h\"\nprogram = \"h\"\nargs = []\n";
        let unknown = |name: &str| {
            format!("unknown variant `{name}`, expected one of `low`, `medium`, `high`, `xhigh`, `max`, `ultra`")
        };
        for (before, line, at, problem) in [
            (
                catalog,
                "efforts = { claude = [\"low\", \"hgih\"] }",
                "\"hgih\"",
                unknown("hgih"),
            ),
            (
                catalog,
                "benchmark = { source = \"aa\", intelligence = 1.0, effort = \"Low\" }",
                "\"Low\"",
                unknown("Low"),
            ),
            (own, "effort = \"\"", "\"\"", unknown("")),
            (own, "effort = 3", "3", "wanted string or table".into()),
            (own, "efforts = [\"extreme\"]", "\"extreme\"", unknown("extreme")),
            (
                own,
                "efforts = \"low\"",
                "\"low\"",
                "invalid type: string \"low\", expected a sequence".into(),
            ),
            (harness, "efforts = [\"none\"]", "\"none\"", unknown("none")),
        ] {
            assert_unreadable(before, line, at, &problem);
        }
    }

    #[test]
    fn a_harness_that_isnt_written_as_one_is_refused_by_its_place_in_the_file() {
        let name = "[[harness]]\nname = \"h\"\n";
        let output = format!("{name}program = \"h\"\nargs = []\n");
        let whole = format!("{output}output = {{ format = \"text\" }}\n");
        let host = format!("{whole}[harness.host]\nagents_dir = \"~/a\"\nfile = \"{{name}}.md\"\n");
        let whole_host = format!("{host}template = \"{{marker}}\"\n");
        for (before, line, at, problem) in [
            (
                "",
                "harness = \"h\"",
                "\"h\"",
                "invalid type: string \"h\", expected a sequence",
            ),
            (
                "",
                "harness = [\"h\"]",
                "\"h\"",
                "invalid type: string \"h\", expected struct CustomHarness",
            ),
            ("", "[harness]", "[harness]", "invalid type: map, expected a sequence"),
            ("", "[[harness]]", "[[harness]]", "missing field `name`"),
            (name, "program = 7", "7", "invalid type: integer `7`, expected a string"),
            (
                &whole,
                "sandbox = \"none\"",
                "sandbox",
                "unknown field `sandbox`, expected one of `name`, `product`, `program`, `args`, `efforts`, \
                 `effort_args`, `read_only_args`, `write_args`, `resume_args`, `output`, `host`",
            ),
            (
                &whole,
                "product = 7",
                "7",
                "invalid type: integer `7`, expected a string",
            ),
            (
                &whole,
                "write_args = \"--yolo\"",
                "\"--yolo\"",
                "invalid type: string \"--yolo\", expected a sequence",
            ),
            (
                &output,
                "output = \"text\"",
                "\"text\"",
                "invalid type: string \"text\", expected internally tagged enum OutputSpec",
            ),
            (
                &output,
                "output = { reply = \"/r\" }",
                "{ reply = \"/r\" }",
                "missing field `format`",
            ),
            (
                &output,
                "output = { format = \"xml\" }",
                "\"xml\"",
                "unknown variant `xml`, expected one of `text`, `json`, `jsonl`",
            ),
            (
                &output,
                "output = { format = \"text\", reply = \"/r\" }",
                "{ format = \"text\", reply = \"/r\" }",
                "unknown field `reply`, expected `limit_signs`",
            ),
            (
                &output,
                "output = { format = \"json\" }",
                "{ format = \"json\" }",
                "missing field `reply`",
            ),
            (
                &output,
                "output = { format = \"json\", reply = \"/r\", sesion = \"/s\" }",
                "{ format = \"json\", reply = \"/r\", sesion = \"/s\" }",
                "unknown field `sesion`, expected one of `reply`, `session`, `error`, `limit_signs`",
            ),
            (
                &output,
                "output = { format = \"jsonl\", reply = \"/r\", session = 1 }",
                "{ format = \"jsonl\", reply = \"/r\", session = 1 }",
                "invalid type: integer `1`, expected a string",
            ),
            (
                &whole,
                "host = \"~/a\"",
                "\"~/a\"",
                "invalid type: string \"~/a\", expected struct HostSpec",
            ),
            (&whole, "[harness.host]", "[harness.host]", "missing field `agents_dir`"),
            (
                &whole_host,
                "shell = \"bash\"",
                "shell",
                "unknown field `shell`, expected one of `agents_dir`, `file`, `template`, `shell_tool`",
            ),
            (
                &whole_host,
                "shell_tool = 3",
                "3",
                "invalid type: integer `3`, expected a string",
            ),
        ] {
            assert_unreadable(before, line, at, problem);
        }
    }

    /// Checks that a roster of `before` and then `line` is refused with
    /// `problem`, at `at` in the line.
    fn assert_unreadable(before: &str, line: &str, at: &str, problem: &str) {
        let text = format!("{before}{line}\n");
        let number = text.lines().count().to_string();
        let gutter = " ".repeat(number.len());
        let marked = line.find(at).unwrap();
        let marks = format!("{}{}", " ".repeat(marked), "^".repeat(at.len()));
        let column = marked.saturating_add(1);
        assert_eq!(
            Roster::from_toml(&text, None).unwrap_err().to_string(),
            format!(
                "built-in roster: TOML parse error at line {number}, column {column}\n{gutter} |\n{number} | {line}\n\
                 {gutter} | {marks}\n{problem}\n"
            )
        );
    }

    /// The subject and problem of the error a user roster doesn't load with,
    /// which has to be about that file.
    fn invalid(text: &str) -> (Subject, String) {
        let file = user_roster(text);
        match Roster::load(file.path()) {
            Err(RosterError::Invalid {
                origin,
                subject,
                problem,
            }) => {
                assert_eq!(origin, Origin::User(file.path().to_path_buf()));
                (subject, problem)
            }
            other => panic!("not invalid: {other:?}"),
        }
    }

    #[test]
    fn a_duplicate_account_is_invalid_not_a_parse_error() {
        let account = "[[account]]\nname = \"x\"\n";
        assert_eq!(
            invalid(&format!("{account}{account}")),
            (Subject::Account("x".into()), "is defined twice".into())
        );
        let entry = "[[catalog]]\nname = \"example\"\ndescription = \"A test agent\"\nmodels = { claude = \"m\" }\n";
        assert_eq!(
            invalid(&format!("{entry}{entry}")),
            (Subject::Agent("example".into()), "is defined twice".into())
        );
        let model = "[[served_model]]\nid = \"example-model-30b\"\n";
        assert_eq!(
            invalid(&format!("{model}{model}")),
            (
                Subject::ServedModel("example-model-30b".into()),
                "is defined twice".into()
            )
        );
    }

    #[test]
    fn a_bad_benchmark_date_names_the_source() {
        let text =
            "[benchmark_sources.mine]\nname = \"My runs\"\nurl = \"https://example.com\"\nread = \"last week\"\n";
        assert_eq!(
            invalid(text),
            (
                Subject::BenchmarkSource("mine".into()),
                "was read on `last week`, which isn't a YYYY-MM-DD date".into()
            )
        );
        let file = user_roster(text);
        let error = Roster::load(file.path()).unwrap_err().to_string();
        assert_eq!(
            error,
            format!(
                "{}: benchmark source `mine` was read on `last week`, which isn't a YYYY-MM-DD date",
                file.path().display()
            )
        );
    }

    fn harness_with_output(output: &str) -> String {
        format!(
            "[[harness]]\nname = \"muse\"\nprogram = \"muse-code\"\nargs = [\"{{model}}\"]\n\n[harness.output]\n{output}"
        )
    }

    #[test]
    fn a_json_harness_without_a_reply_pointer_doesnt_load() {
        let file = user_roster(&harness_with_output("format = \"json\"\nsession = \"/session_id\"\n"));
        let error = Roster::load(file.path()).unwrap_err().to_string();
        assert!(error.contains("missing field `reply`"), "{error}");
    }

    #[test]
    fn a_text_harness_with_a_reply_pointer_doesnt_load() {
        let file = user_roster(&harness_with_output("format = \"text\"\nreply = \"/result\"\n"));
        let error = Roster::load(file.path()).unwrap_err().to_string();
        assert!(error.contains("unknown field `reply`"), "{error}");
        let file = user_roster(&harness_with_output(
            "format = \"text\"\nlimit_signs = [\"usage limit\"]\n",
        ));
        assert!(Roster::load(file.path()).is_ok(), "a text harness takes limit signs");
    }

    #[test]
    fn a_fallback_belongs_to_the_agent_not_to_each_route() {
        let file = user_roster(
            r#"
            [[account]]
            name = "agy"
            harness = "agy"
            agents = ["neon", "opus"]

            [fallbacks]
            sol = "opus"
            opus = "sol"
            "#,
        );
        let roster = Roster::load(file.path()).unwrap();
        assert_eq!(route_accounts(&roster, "opus"), ["claude", "agy"]);
        assert_eq!(roster.agent("opus").unwrap().fallback.as_deref(), Some("sol"));
        assert_eq!(
            roster.agent("sol").unwrap().fallback.as_deref(),
            Some("opus"),
            "a fallback can name a built-in account's agent"
        );
        assert_eq!(roster.agent("neon").unwrap().fallback, None);
    }

    #[test]
    fn a_disabled_account_offers_none_of_its_agents() {
        let file = user_roster("[[account]]\nname = \"agy\"\nenabled = false\n");
        let roster = Roster::load(file.path()).unwrap();
        let accounts: Vec<&str> = roster.accounts().iter().map(|a| a.name.as_str()).collect();
        assert_eq!(accounts, ["claude", "codex"]);
        let turn_off = TurnOff {
            account: "agy".into(),
            by: Switch::Enabled,
            origin: Origin::User(file.path().to_path_buf()),
        };
        assert_eq!(
            roster.find_agent("neon"),
            Err(NoAgent::TurnedOff {
                name: "neon".into(),
                by: vec![turn_off.clone()],
            })
        );
        assert_eq!(
            roster.find_account("agy"),
            Err(NoAccount::TurnedOff {
                name: "agy".into(),
                origin: turn_off.origin,
            })
        );
        assert_eq!(
            roster.find_agent("opus").map(|agent| &agent.name),
            Ok(&"opus".to_string()),
            "the claude account still offers it"
        );
    }

    #[test]
    fn a_turned_off_accounts_definition_isnt_checked() {
        let account = "[[account]]\nname = \"My Work\"\nagents = [\"opus\"]\n";
        assert_eq!(invalid(account), (Subject::Account("My Work".into()), name_rule()));

        let file = user_roster(&format!("{account}enabled = false\n"));
        let roster = Roster::load(file.path()).unwrap();
        assert!(matches!(
            roster.find_account("My Work"),
            Err(NoAccount::TurnedOff { .. })
        ));
    }

    #[test]
    fn an_entry_that_only_turns_agents_off_keeps_the_rest_of_the_account() {
        let file = user_roster("[[account]]\nname = \"agy\"\ndisabled_agents = [\"carbon\"]\n");
        let roster = Roster::load(file.path()).unwrap();
        assert_eq!(route_accounts(&roster, "neon"), ["agy"]);
        assert_eq!(route_accounts(&roster, "helium"), ["agy"]);
        assert_eq!(
            roster.find_agent("carbon").unwrap_err().to_string(),
            format!(
                "agent `carbon` is turned off by `disabled_agents` on account `agy` in {}",
                file.path().display()
            )
        );
        assert!(roster.find_account("agy").is_ok());
    }

    #[test]
    fn an_agent_is_turned_off_only_once_no_account_offers_it() {
        let file = user_roster(
            "[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\ndisabled_agents = \
             [\"opus\"]\n",
        );
        let roster = Roster::load(file.path()).unwrap();
        assert_eq!(route_accounts(&roster, "opus"), ["claude"]);
        assert_eq!(roster.turned_off_agents().count(), 0);

        let file = user_roster(&format!(
            "{}[[account]]\nname = \"claude\"\nenabled = false\n",
            std::fs::read_to_string(file.path()).unwrap()
        ));
        let roster = Roster::load(file.path()).unwrap();
        let origin = Origin::User(file.path().to_path_buf());
        let Err(NoAgent::TurnedOff { by, .. }) = roster.find_agent("opus") else {
            panic!("opus is turned off")
        };
        assert_eq!(
            by,
            [
                TurnOff {
                    account: "claude".into(),
                    by: Switch::Enabled,
                    origin: origin.clone(),
                },
                TurnOff {
                    account: "agy".into(),
                    by: Switch::DisabledAgents,
                    origin,
                },
            ],
            "every account that offered it, in account order"
        );
        assert_eq!(
            roster.find_agent("opus").unwrap_err().to_string(),
            format!(
                "agent `opus` is turned off by `enabled = false` on account `claude` and `disabled_agents` on \
                 account `agy` in {}",
                file.path().display()
            ),
            "the file they share, once"
        );
    }

    #[test]
    fn what_turned_something_off_names_each_file_once_and_not_the_one_already_named() {
        let user = Origin::User("/home/me/.config/brigade/roster.toml".into());
        let on = |account: &str, by, origin: &Origin| TurnOff {
            account: account.into(),
            by,
            origin: origin.clone(),
        };
        let by = [
            on("claude", Switch::Enabled, &user),
            on("lab", Switch::DisabledAgents, &Origin::BuiltIn),
            on("agy", Switch::DisabledAgents, &user),
        ];
        assert_eq!(
            turned_off_by(&by, None),
            "`enabled = false` on account `claude` and `disabled_agents` on account `agy` in \
             /home/me/.config/brigade/roster.toml and `disabled_agents` on account `lab` in built-in roster"
        );
        assert_eq!(
            turned_off_by(&by, Some(&user)),
            "`enabled = false` on account `claude` and `disabled_agents` on account `agy` and `disabled_agents` on \
             account `lab` in built-in roster"
        );
    }

    #[test]
    fn turning_off_an_agent_the_account_doesnt_offer_loads_with_a_warning_and_turns_nothing_off() {
        let file = user_roster("[[account]]\nname = \"agy\"\ndisabled_agents = [\"carbon\", \"argon\", \"sol\"]\n");
        let roster = Roster::load(file.path()).unwrap();
        let origin = Origin::User(file.path().to_path_buf());
        let offers: Vec<String> = ["neon", "helium", "carbon"].map(String::from).into();
        let warning = |agent: &str| RosterWarning::TurnsOffWhatItDoesntOffer {
            origin: origin.clone(),
            account: "agy".into(),
            agent: agent.into(),
            offers: offers.clone(),
        };
        assert_eq!(roster.warnings(), [warning("argon"), warning("sol")]);
        assert_eq!(
            warning("argon").to_string(),
            format!(
                "{}: account `agy` has `argon` in `disabled_agents`, but doesn't offer it, so that turns nothing off; \
                 try one of: neon, helium, carbon",
                file.path().display()
            )
        );
        assert!(
            matches!(roster.find_agent("carbon"), Err(NoAgent::TurnedOff { .. })),
            "the rest of the list still holds"
        );
        assert!(
            matches!(roster.find_agent("argon"), Err(NoAgent::Unknown { .. })),
            "what it turned off is only what the account offered"
        );
        assert_eq!(route_accounts(&roster, "sol"), ["codex"]);

        let file = user_roster("[[account]]\nname = \"agy\"\nenabled = false\ndisabled_agents = [\"carbn\"]\n");
        let roster = Roster::load(file.path()).unwrap();
        assert_eq!(
            roster.warnings().len(),
            1,
            "whether or not the account is on: {:?}",
            roster.warnings()
        );

        let file = user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\ndisabled_agents = [\"carbon\"]\n");
        let roster = Roster::load(file.path()).unwrap();
        let [warning] = roster.warnings() else {
            panic!("one warning")
        };
        assert!(
            warning.to_string().ends_with(
                "turns nothing off; it offers no agents: an entry that sets anything besides `enabled` and \
                 `disabled_agents` replaces the account of its name"
            ),
            "the harness makes the entry a new definition of agy: {warning}"
        );
    }

    #[test]
    fn an_entry_that_changes_nothing_of_the_account_of_its_name_loads_with_a_warning() {
        for entry in [
            "",
            "agents = []\n",
            "env = {}\n",
            "enabled = true\n",
            "disabled_agents = []\n",
        ] {
            let file = user_roster(&format!("[[account]]\nname = \"claude\"\n{entry}"));
            let roster = Roster::load(file.path()).unwrap();
            assert_eq!(roster.names(), Roster::built_in().names(), "{entry}");
            let warnings: Vec<String> = roster.warnings().iter().map(ToString::to_string).collect();
            assert_eq!(
                warnings,
                [format!(
                    "{}: account `claude` neither defines anything nor turns anything off, so the account of that \
                     name stays as it is; `enabled = false` turns it off, and an entry with a `harness` replaces it",
                    file.path().display()
                )],
                "{entry}"
            );
        }
        for entry in [
            "name = \"claude\"\nharness = \"claude\"\nagents = []\n",
            "name = \"claude\"\nenabled = false\n",
            "name = \"claude\"\ndisabled_agents = [\"opus\"]\n",
            "name = \"lab\"\n",
        ] {
            let file = user_roster(&format!("[[account]]\n{entry}"));
            assert_eq!(Roster::load(file.path()).unwrap().warnings(), [], "{entry}");
        }
    }

    #[test]
    fn an_entry_that_turns_off_an_account_the_roster_doesnt_have_is_invalid() {
        for entry in ["enabled = false", "disabled_agents = [\"carbon\"]"] {
            assert_eq!(
                invalid(&format!("[[account]]\nname = \"agyy\"\n{entry}\n")),
                (
                    Subject::Account("agyy".into()),
                    "only turns things off, but there's no account of that name; the accounts are claude, codex and \
                     agy"
                    .into()
                )
            );
        }
        let file = user_roster("[[account]]\nname = \"lab\"\n");
        assert!(
            Roster::load(file.path()).is_ok(),
            "an entry with only a name defines an empty account"
        );
    }

    #[test]
    fn turning_off_an_account_defined_in_the_same_file_says_where_to_put_the_switch() {
        let definition = "[[account]]\nname = \"lab\"\nharness = \"claude\"\nagents = [\"opus\"]\n";
        let turn_off = "[[account]]\nname = \"lab\"\nenabled = false\n";
        let hint = "is defined twice; put `enabled` and `disabled_agents` in its definition";
        assert_eq!(
            invalid(&format!("{definition}{turn_off}")),
            (Subject::Account("lab".into()), hint.into())
        );
        assert_eq!(
            invalid(&format!("{turn_off}{definition}")).1,
            "only turns things off, but there's no account of that name; the accounts are claude, codex and agy",
            "a turn-off has to come after what it turns off"
        );
    }

    #[test]
    fn a_catalog_agent_no_account_offers_is_told_apart_from_a_name_the_roster_doesnt_know() {
        let roster = Roster::from_toml(
            r#"
            [[catalog]]
            name = "offered"
            description = "A test agent"
            models = { claude = "m" }

            [[catalog]]
            name = "spare"
            description = "A test agent"
            models = { agy = "m", claude = "m" }

            [[account]]
            name = "claude"
            harness = "claude"
            agents = ["offered"]
            "#,
            None,
        )
        .unwrap();
        assert_eq!(
            roster.find_agent("nope").unwrap_err().to_string(),
            "no agent `nope` in the roster; try one of: offered"
        );
        assert_eq!(
            roster.find_agent("spare").unwrap_err().to_string(),
            "no account offers `spare`; the catalog has it for claude or agy, so declare an account in your roster \
             with one of those harnesses and `agents = [\"spare\"]`",
            "the built-in harnesses in their own order"
        );
    }

    #[test]
    fn a_fallback_is_between_two_agents_of_the_roster() {
        let known: Vec<String> = Roster::built_in().names().into_iter().map(String::from).collect();
        let offer_haiku = "the catalog has it for claude, so declare an account in your roster with `harness = \"claude\"` and \
             `agents = [\"haiku\"]`";
        for (fallbacks, problem) in [
            ("sol = \"sol\"", FallbackError::ItSelf.to_string()),
            (
                "sol = \"nope\"",
                FallbackError::NoAgent(NoAgent::Unknown {
                    name: "nope".into(),
                    known: known.clone(),
                })
                .to_string(),
            ),
            (
                "nope = \"sol\"",
                format!(
                    "has a fallback, but isn't in the roster; try one of: {}",
                    known.join(", ")
                ),
            ),
            (
                "sol = \"haiku\"",
                format!("can't fall back to `haiku`, which isn't offered by any account; {offer_haiku}"),
            ),
            (
                "haiku = \"sol\"",
                format!("has a fallback, but isn't offered by any account; {offer_haiku}"),
            ),
        ] {
            let (subject, found) = invalid(&format!("[fallbacks]\n{fallbacks}\n"));
            let agent = fallbacks.split(' ').next().unwrap();
            assert_eq!((subject, found), (Subject::Agent(agent.into()), problem));
        }
    }

    #[test]
    fn a_fallback_to_or_from_a_turned_off_agent_says_where_it_was_turned_off() {
        let turn_off = "[[account]]\nname = \"agy\"\ndisabled_agents = [\"carbon\"]\n";
        for (fallbacks, problem) in [
            (
                "sol = \"carbon\"",
                "agent `sol` can't fall back to `carbon`, which is turned off",
            ),
            ("carbon = \"sol\"", "agent `carbon` has a fallback, but is turned off"),
        ] {
            let file = user_roster(&format!("{turn_off}[fallbacks]\n{fallbacks}\n"));
            let error = Roster::load(file.path()).unwrap_err().to_string();
            assert_eq!(
                error,
                format!(
                    "{}: {problem} by `disabled_agents` on account `agy`",
                    file.path().display()
                ),
                "the file the error is about, named once"
            );
        }
    }

    #[test]
    fn a_routes_limit_model_and_an_accounts_model_ids_expand_variables_and_strip_effort_suffixes() {
        let roster = Roster::from_toml(
            r#"
[[account]]
name = "agy"
harness = "agy"
[[account.agent]]
name = "custom"
model = "$LAB_MODEL"
description = "Custom"
[[account.agent]]
name = "unset"
model = "$MISSING"
description = "Unset"
"#,
            None,
        )
        .unwrap();
        let env = Env::from_pairs([("LAB_MODEL", "claude-opus-5-5-low")]);
        let custom = routes(&roster, "custom")[0];
        let unset = routes(&roster, "unset")[0];
        assert_eq!(custom.limit_model(&env).unwrap(), "claude-opus-5-5");
        assert!(unset.limit_model(&env).is_err());

        let account = roster.find_account("agy").unwrap();
        assert_eq!(roster.model_ids(account, &env), ["claude-opus-5-5"]);
    }

    /// The agents a built-in host gets a forwarder for.
    fn forwarded_in(roster: &Roster, host: BuiltIn) -> Vec<&str> {
        let host = Host::BuiltIn(host);
        let forwarded = roster.agents().iter().filter(|agent| agent.forwarded_in(&host));
        forwarded.map(|agent| agent.name.as_str()).collect()
    }

    #[test]
    fn a_host_gets_no_forwarder_for_a_plain_agent_of_its_own_family() {
        let roster = Roster::from_toml(
            r#"
[[catalog]]
name = "plain"
description = "Test agent"
models = { claude = "claude-model", codex = "codex-model" }

[[account]]
name = "claude"
harness = "claude"
agents = ["plain"]

[[account]]
name = "codex"
harness = "codex"
agents = ["plain"]
"#,
            None,
        )
        .unwrap();
        assert_eq!(forwarded_in(&roster, BuiltIn::Claude), Vec::<&str>::new());
        assert_eq!(
            forwarded_in(&roster, BuiltIn::Codex),
            ["plain"],
            "its first route runs in Claude Code, so Codex forwards it though it has a Codex route"
        );
        assert_eq!(forwarded_in(&roster, BuiltIn::Agy), ["plain"]);
    }

    #[test]
    fn a_catalog_agent_stays_native_in_its_own_host_on_another_login() {
        let roster = Roster::from_toml(
            r#"
[[catalog]]
name = "plain"
description = "Test agent"
models = { claude = "claude-model" }

[[account]]
name = "second-login"
harness = "claude"
env = { CLAUDE_CONFIG_DIR = "$HOME/.claude-second" }
agents = ["plain"]
"#,
            None,
        )
        .unwrap();
        assert_eq!(forwarded_in(&roster, BuiltIn::Claude), Vec::<&str>::new());
        assert_eq!(forwarded_in(&roster, BuiltIn::Codex), ["plain"]);
    }

    #[test]
    fn an_agent_its_env_or_args_set_apart_keeps_its_forwarder_in_its_own_family() {
        let roster = Roster::from_toml(
            r#"
[[account]]
name = "second-login"
harness = "claude"
env = { CLAUDE_CONFIG_DIR = "$HOME/.claude-second" }
[[account.agent]]
name = "second-claude"
model = "claude-model"
description = "Test agent"

[[account]]
name = "local"
[[account.agent]]
name = "local-claude"
harness = "claude"
model = "example-model-30b"
description = "Test agent"
env = { ANTHROPIC_BASE_URL = "$MY_MODEL_SERVER" }
[[account.agent]]
name = "flagged-claude"
harness = "claude"
model = "claude-model"
description = "Test agent"
args = ["--example-flag"]
"#,
            None,
        )
        .unwrap();
        assert_eq!(
            forwarded_in(&roster, BuiltIn::Claude),
            ["second-claude", "local-claude", "flagged-claude"]
        );
    }

    /// An agent whose model, env and args all need variables.
    const LAB: &str = r#"
        [[account]]
        name = "lab"
        harness = "claude"
        env = { ENDPOINT = "${SERVER}/v1" }
        args = ["--endpoint=$SERVER"]
        [[account.agent]]
        name = "reader"
        model = "$MODEL"
        description = "A lab agent"
    "#;

    #[test]
    fn a_routes_model_env_and_args_expand_from_the_environment() {
        let roster = Roster::from_toml(LAB, None).unwrap();
        let vars = Env::from_pairs([("MODEL", "example-model"), ("SERVER", "https://example.org")]);
        let route = routes(&roster, "reader")[0].resolve(&vars).unwrap();
        assert_eq!(route.model, "example-model");
        assert_eq!(route.env, [("ENDPOINT".into(), "https://example.org/v1".into())]);
        assert_eq!(route.args, ["--endpoint=https://example.org"]);
    }

    #[test]
    fn an_unset_variable_is_named_with_the_route_or_account_that_needs_it() {
        let roster = Roster::from_toml(LAB, None).unwrap();
        let vars = Env::from_pairs([("MODEL", "example-model")]);
        let route = routes(&roster, "reader")[0].resolve(&vars).unwrap_err();
        assert_eq!(
            route.to_string(),
            "`reader` on the lab account needs $SERVER, which isn't set"
        );
        let account = roster.accounts()[0].resolve(&vars).unwrap_err();
        assert_eq!(account.to_string(), "the lab account needs $SERVER, which isn't set");
    }

    #[test]
    fn a_model_its_variable_leaves_blank_is_refused_naming_the_variable() {
        let roster = Roster::from_toml(LAB, None).unwrap();
        let route = routes(&roster, "reader")[0];
        for blank in ["", "  "] {
            let vars = Env::from_pairs([("MODEL", blank), ("SERVER", "https://example.org")]);
            let refused = route.resolve(&vars).unwrap_err();
            assert_eq!(
                refused.to_string(),
                "`reader` on the lab account needs $MODEL, which is blank"
            );
            assert_eq!(route.listed_model(&vars), "$MODEL");
        }
        let vars = Env::from_pairs([("SERVER", "")]);
        let account = roster.accounts()[0].resolve(&vars).unwrap();
        assert_eq!(
            account.args,
            ["--endpoint="],
            "only a model needs its variables to say something"
        );
    }

    #[test]
    fn a_route_whose_values_escape_a_dollar_needs_no_variable() {
        let roster = Roster::from_toml(
            r#"
            [[account]]
            name = "lab"
            harness = "claude"
            env = { PASSWORD = "pa$$word" }
            args = ["--price=$$5"]
            [[account.agent]]
            name = "reader"
            model = "model-$$HOME"
            description = "A lab agent"
            "#,
            None,
        )
        .unwrap();
        let route = routes(&roster, "reader")[0];
        let resolved = route.resolve(&Env::default()).unwrap();
        assert_eq!(resolved.model, "model-$HOME");
        assert_eq!(resolved.env, [("PASSWORD".into(), "pa$word".into())]);
        assert_eq!(resolved.args, ["--price=$5"]);
        assert_eq!(route.listed_model(&Env::default()), "model-$HOME");
    }

    #[test]
    fn every_agent_name_makes_a_valid_run_id() {
        let roster = Roster::built_in();
        let names = roster.names().into_iter().chain(["a", "lab-claude", "x9-"]);
        for name in names {
            for token in [0, 0xab_cdef, u32::MAX] {
                let id = RunId::new(name, token);
                assert_eq!(RunId::parse(id.as_str()), Ok(id.clone()), "{id}");
            }
        }
    }
}
