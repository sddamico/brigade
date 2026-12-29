//! The roster: a catalog of the agents brigade knows, and the accounts that
//! offer them. An account opts into catalog agents by name, or defines agents
//! of its own. An agent several accounts offer has a route through each, and a
//! run takes the first route with capacity, in account order.

pub mod entries;

use crate::class::Class;
use crate::custom::CustomHarness;
use crate::effort::{self, Effort};
use crate::harness::{self, BuiltIn, Harness, Host};
use crate::names::{AccountName, AgentName, NAME_RULE, is_valid_name};
use crate::prelude::*;
use crate::vars::{Env, NeededBy, Resolved, UnsetVar, is_blank};
use crate::words::listing;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use core::fmt;
use entries::{AccountEntry, BenchmarkEntry, CatalogEntry, OwnAgent, RosterFile, ServedModelEntry, SourceEntry};

/// The name of the generic forwarder every harness gets, so no roster agent may
/// take it.
pub const FORWARD: &str = "forward";

/// A named intelligence a task can go to, and where it runs: an agent is in
/// the roster because an account offers it.
#[derive(Clone, Debug, PartialEq)]
pub struct Agent {
    pub name: AgentName,
    /// As the roster writes it.
    pub description: String,
    /// What the agent is best at, for whoever picks agents for tasks.
    pub best_for: Option<String>,
    /// Agents of one class can stand in for each other.
    pub class: Option<Class>,
    pub benchmark: Option<Benchmark>,
    /// The agent a run switches to when every route of this one is limited.
    pub fallback: Option<AgentName>,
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
        core::iter::once(&self.first).chain(&self.rest)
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
    type IntoIter = core::iter::Chain<core::iter::Once<T>, vec::IntoIter<T>>;

    fn into_iter(self) -> Self::IntoIter {
        core::iter::once(self.first).chain(self.rest)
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
    pub name: AccountName,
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
    agents: Vec<AgentName>,
}

impl Account {
    pub fn resolve(&self, vars: &Env) -> Result<Resolved<()>, UnsetVar> {
        NeededBy::Account(self.name.clone()).resolve((), &self.env, &self.args, vars)
    }
}

/// An agent as one account offers it: what a run on it starts there.
#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub agent: AgentName,
    pub account: AccountName,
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
pub(crate) struct ServedModel {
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
#[derive(Clone, Debug, PartialEq)]
pub enum Origin {
    BuiltIn,
    /// The user's, by its path.
    User(String),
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
            Origin::User(path) => f.write_str(path),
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
    unoffered: BTreeMap<AgentName, Vec<String>>,
    /// Harness name to the model ids the catalog has in it.
    catalog_models: BTreeMap<String, Vec<String>>,
    /// What the roster files turned off, each with the agents it took off its
    /// account.
    turned_off: Vec<Switched>,
    warnings: Vec<RosterWarning>,
}

/// Something in a roster file that loads but does nothing, for whoever reads
/// the roster to tell its user. It names accounts and agents as the file does,
/// since the names in an entry that turns things off aren't checked.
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
#[derive(Clone, Debug, PartialEq)]
pub struct TurnOff {
    /// As the entry has it: the name of an account that's turned off isn't
    /// checked.
    pub account: String,
    pub by: Switch,
    pub origin: Origin,
}

/// The key of an account entry that turns something off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// A turn-off and the agents it took off its account, as the entry has them.
#[derive(Debug)]
struct Switched {
    turn_off: TurnOff,
    agents: Vec<String>,
}

/// One thing in a roster file that can't work.
#[derive(Clone, Debug, PartialEq)]
pub struct RosterError {
    pub origin: Origin,
    pub subject: Subject,
    pub problem: String,
}

/// Why a name, as it was typed or a roster file has it, isn't one of the
/// roster's agents.
#[derive(Clone, Debug, PartialEq)]
pub enum NoAgent {
    /// Not the catalog's either: `known` are the roster's agents.
    Unknown { name: String, known: Vec<AgentName> },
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
            NoAgent::Unknown { known, .. } => {
                let known: Vec<&str> = known.iter().map(AgentName::as_str).collect();
                format!("try one of: {}", known.join(", "))
            }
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

/// Why a name, as it was typed, isn't one of the roster's accounts.
#[derive(Clone, Debug, PartialEq)]
pub enum NoAccount {
    /// `known` are the roster's accounts.
    Unknown { name: String, known: Vec<AccountName> },
    /// `enabled = false` on it, in `origin`.
    TurnedOff { name: String, origin: Origin },
}

impl fmt::Display for NoAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NoAccount::Unknown { name, known } => {
                let known: Vec<&str> = known.iter().map(AccountName::as_str).collect();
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
        let RosterError {
            origin,
            subject,
            problem,
        } = self;
        write!(f, "{origin}: {subject} {problem}")
    }
}

/// Builds the error for one subject of one roster file from what's wrong
/// with it.
fn problem_with<'a>(origin: &'a Origin, subject: Subject) -> impl Fn(String) -> RosterError + 'a {
    move |problem| RosterError {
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
    name: AgentName,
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
        self.agents.iter().find(|agent| agent.name.as_str() == name)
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
    /// The roster `built_in` writes, with the user's, given as its file's path
    /// and what the file writes, laid over it: the user's catalog entries and
    /// accounts replace the built-in ones of the same name and add the rest.
    pub fn build(built_in: RosterFile, user: Option<(String, RosterFile)>) -> Result<Roster, RosterError> {
        let built_in = Loaded {
            file: built_in,
            origin: Origin::BuiltIn,
        };
        let user = user.map(|(path, file)| Loaded {
            file,
            origin: Origin::User(path),
        });
        let merged = merge(&built_in, user.as_ref())?;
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
            let fallback = self
                .check_fallback(name, fallback)
                .map_err(|error| invalid(error.reason(Some(origin))))?
                .name
                .clone();
            if let Err(no_agent) = self.find_agent(name) {
                return Err(invalid(format!(
                    "has a fallback, but {}",
                    no_agent.reason(Some(origin))
                )));
            }
            for agent in self.agents.iter_mut().filter(|agent| agent.name.as_str() == name) {
                agent.fallback = Some(fallback.clone());
            }
        }
        Ok(())
    }

    /// Whether `fallback` can take over runs of `agent`, as the roster's
    /// `[fallbacks]` or a call may ask, each in its own words: the fallback's
    /// agent when it can.
    pub fn check_fallback(&self, agent: &str, fallback: &str) -> Result<&Agent, FallbackError> {
        if agent == fallback {
            return Err(FallbackError::ItSelf);
        }
        self.find_agent(fallback).map_err(FallbackError::NoAgent)
    }

    /// The agent called `name`, as it was typed or a roster file has it, or why
    /// the roster has none by that name.
    pub fn find_agent(&self, name: &str) -> Result<&Agent, NoAgent> {
        if let Some(agent) = self.agents.iter().find(|agent| agent.name.as_str() == name) {
            return Ok(agent);
        }
        let by: Vec<TurnOff> = self
            .turned_off
            .iter()
            .filter(|switched| switched.agents.iter().any(|agent| agent == name))
            .map(|switched| switched.turn_off.clone())
            .collect();
        let harnesses = self.unoffered.get(name);
        let name = name.to_string();
        Err(match harnesses {
            _ if !by.is_empty() => NoAgent::TurnedOff { name, by },
            Some(harnesses) => NoAgent::NotOffered {
                name,
                harnesses: harnesses.clone(),
            },
            None => NoAgent::Unknown {
                name,
                known: self.names().into_iter().cloned().collect(),
            },
        })
    }

    /// What in the roster files loaded but does nothing.
    pub fn warnings(&self) -> &[RosterWarning] {
        &self.warnings
    }

    /// What turned `agent` off on `account`, if anything did.
    pub fn turned_off_on(&self, account: &AccountName, agent: &AgentName) -> Option<&TurnOff> {
        self.turned_off
            .iter()
            .find(|switched| {
                switched.turn_off.account == account.as_str() && switched.agents.iter().any(|a| a == agent.as_str())
            })
            .map(|switched| &switched.turn_off)
    }

    /// The account called `name`, as it was typed, or why the roster has none
    /// by that name.
    pub fn find_account(&self, name: &str) -> Result<&Account, NoAccount> {
        if let Some(account) = self.accounts.iter().find(|account| account.name.as_str() == name) {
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
    pub(crate) fn turned_off_accounts(&self) -> impl Iterator<Item = &TurnOff> {
        self.turned_off
            .iter()
            .map(|switched| &switched.turn_off)
            .filter(|turn_off| turn_off.by == Switch::Enabled)
    }

    /// The agents the roster files turned off that no account offers, as the
    /// files have them.
    pub fn turned_off_agents(&self) -> impl Iterator<Item = &str> {
        self.turned_off
            .iter()
            .flat_map(|switched| &switched.agents)
            .map(String::as_str)
            .filter(|name| self.find_agent(name).is_err())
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
    pub(crate) fn served_model(&self, id: &str) -> Option<&ServedModel> {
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

    pub fn agent(&self, name: &AgentName) -> Option<&Agent> {
        self.agents.iter().find(|agent| agent.name == *name)
    }

    pub fn names(&self) -> Vec<&AgentName> {
        self.agents.iter().map(|agent| &agent.name).collect()
    }

    /// Every account, in the order runs try them.
    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    pub fn account(&self, name: &AccountName) -> Option<&Account> {
        self.accounts.iter().find(|account| account.name == *name)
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
    pub fn routes_on(&self, account: &AccountName) -> Vec<&Route> {
        self.offered_on(account).map(|(_, route)| route).collect()
    }

    /// The agents an account offers, in its order, each with its route there.
    pub(crate) fn offered_on(&self, account: &AccountName) -> impl Iterator<Item = (&Agent, &Route)> {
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

/// Lays the user's roster over the built-in one: an entry replaces the one of
/// the same name, in its place, and the rest are added. A file that names one
/// thing twice is invalid.
fn merge<'a>(built_in: &'a Loaded, user: Option<&'a Loaded>) -> Result<Merged<'a>, RosterError> {
    let mut merged = Merged::default();
    for Loaded { file, origin } in core::iter::once(built_in).chain(user) {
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
    let mut seen = BTreeSet::new();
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
    let mut seen: BTreeMap<&str, &AccountEntry> = BTreeMap::new();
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
        let name = agent_name(&entry.name).map_err(&invalid)?;
        if is_blank(&entry.description) {
            return Err(invalid(NO_DESCRIPTION.into()));
        }
        let names_harness = |name: &str| catalog.known_harness(name).map_err(|e| invalid(format!("names {e}")));
        for (harness, model) in &entry.models {
            names_harness(harness)?;
            if is_blank(model) {
                return Err(invalid(format!("needs a model for {harness}")));
            }
        }
        for (harness, efforts) in &entry.efforts {
            check_efforts(efforts, &names_harness(harness)?).map_err(&invalid)?;
        }
        let benchmark = catalog.benchmark(entry.benchmark.as_ref()).map_err(&invalid)?;
        catalog.agents.push(CatalogAgent {
            name,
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
        let Ok(name) = AccountName::parse(&account.name) else {
            return Err(invalid(name_rule()));
        };
        if account.max_runs == Some(0) {
            return Err(invalid("has max_runs 0, so it could never run anything".into()));
        }
        let harness = account
            .harness
            .as_deref()
            .map(|name| runs_in(name, &catalog))
            .transpose()
            .map_err(&invalid)?;
        let mut offered: Vec<AgentName> = Vec::new();
        for listed in account.agents.iter().filter(|name| enabled(name)) {
            let agent = catalog_offer(listed, &name, (account, origin), harness.as_ref(), &catalog, &offered)?;
            offered.push(agent.name.clone());
            roster.add_offer(agent);
        }
        for own in account.agent.iter().filter(|own| enabled(&own.name)) {
            let agent = own_offer(own, &name, (account, origin), &catalog, &offered)?;
            offered.push(agent.name.clone());
            roster.add_offer(agent);
        }
        roster.accounts.push(Account {
            name,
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
    for CatalogAgent { name, entry, .. } in &catalog.agents {
        for (harness, model) in &entry.models {
            roster
                .catalog_models
                .entry(harness.clone())
                .or_default()
                .push(model.clone());
        }
        if roster.agent(name).is_none() {
            let harnesses = harness_names.iter().filter(|name| entry.models.contains_key(**name));
            roster
                .unoffered
                .insert(name.clone(), harnesses.map(|name| name.to_string()).collect());
        }
    }
    Ok(roster)
}

/// The catalog agent that `account`, called `account_name`, lists as `listed`,
/// as the account offers it, in its `harness`. `offered` are the agents the
/// account already offers.
fn catalog_offer(
    listed: &str,
    account_name: &AccountName,
    (account, origin): Sourced<'_, AccountEntry>,
    harness: Option<&Harness>,
    catalog: &Catalog<'_>,
    offered: &[AgentName],
) -> Result<Agent, RosterError> {
    let invalid = problem_with(origin, Subject::Account(account.name.clone()));
    let harness = harness.ok_or_else(|| invalid(format!("offers `{listed}` but names no harness to run it in")))?;
    let CatalogAgent {
        name,
        entry,
        origin: entry_origin,
        benchmark,
    } = catalog.agent(listed).ok_or_else(|| {
        invalid(with_choices(
            format!("offers `{listed}`, which isn't in the catalog"),
            catalog.agents.iter().map(|agent| agent.name.as_str()),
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
    if offered.contains(name) {
        return Err(invalid(format!("offers `{name}` twice")));
    }
    Ok(Agent {
        name: name.clone(),
        description: entry.description.clone(),
        best_for: entry.best_for.clone(),
        class: entry.class,
        benchmark: benchmark.clone(),
        fallback: None,
        defined_by: DefinedBy::Catalog,
        routes: Routes::only(Route {
            agent: name.clone(),
            account: account_name.clone(),
            harness: harness.clone(),
            model: model.clone(),
            effort: None,
            efforts: efforts_in(harness, entry.efforts.get(harness.name()).map(Vec::as_slice)),
            env: account.env.clone(),
            args: account.args.clone(),
        }),
    })
}

/// The agent `own` as `account`, which defines it and is called
/// `account_name`, offers it. `offered` are the agents the account already
/// offers.
fn own_offer(
    own: &OwnAgent,
    account_name: &AccountName,
    (account, origin): Sourced<'_, AccountEntry>,
    catalog: &Catalog<'_>,
    offered: &[AgentName],
) -> Result<Agent, RosterError> {
    let invalid = problem_with(origin, Subject::Agent(own.name.clone()));
    let name = agent_name(&own.name).map_err(&invalid)?;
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
    if offered.contains(&name) {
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
        name: name.clone(),
        description: own.description.clone(),
        best_for: own.best_for.clone(),
        class: own.class,
        benchmark,
        fallback: None,
        defined_by: DefinedBy::Account,
        routes: Routes::only(Route {
            agent: name,
            account: account_name.clone(),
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

/// An agent's name as a roster file has it, or what's wrong with it.
fn agent_name(text: &str) -> Result<AgentName, String> {
    let Ok(name) = AgentName::parse(text) else {
        return Err(name_rule());
    };
    if text == FORWARD {
        return Err(format!("can't be called `{FORWARD}`, the generic forwarder's name"));
    }
    Ok(name)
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
}
