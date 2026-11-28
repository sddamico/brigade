//! What each account and agent can take right now, for `brigade capacity`,
//! `brigade agents` and the orchestrators that read them.

use crate::accounts::{self, AccountState, Limit, Quota, Usage};
use crate::harness::Effort;
use crate::invocation::expand;
use crate::roster::{Benchmark, Entry, Roster, ServedModel, Source};
use crate::runs::{self, State};
use crate::settings::Settings;
use crate::usage;
use serde::Serialize;
use std::collections::BTreeMap;

/// Whether a run on a route would start now.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Availability {
    Free,
    /// Its account is running as many runs as it takes.
    Full,
    Limited {
        limit: Limit,
    },
}

fn availability(state: &AccountState, model: &str, running: usize, max_runs: Option<u32>, now: u64) -> Availability {
    if let Some((limit, _)) = state.limit_on(model, now) {
        return Availability::Limited { limit };
    }
    if max_runs.is_some_and(|max| running >= max as usize) {
        return Availability::Full;
    }
    Availability::Free
}

/// Runs going on each account.
fn running(settings: &Settings) -> BTreeMap<String, (usize, usize)> {
    let mut counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for run in runs::list(settings) {
        let count = counts.entry(run.record.agent.account.name.clone()).or_default();
        match run.state {
            State::Running => count.0 += 1,
            State::Waiting => count.1 += 1,
            _ => {}
        }
    }
    counts
}

#[derive(Debug, Serialize)]
pub struct AccountCapacity {
    pub account: String,
    pub agents: Vec<AgentCapacity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    pub running: usize,
    pub waiting: usize,
    /// A limit in effect now on the whole account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<Limit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// The quotas the harness reported when last asked, by `capacity --refresh`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quotas: Vec<Quota>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quotas_read_at: Option<u64>,
    /// The models the account's server said it had loaded, when last asked.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub serving: Vec<String>,
    /// Whether a run on at least one of its agents would start at once.
    pub free: bool,
}

#[derive(Debug, Serialize)]
pub struct AgentCapacity {
    pub name: String,
    pub model: String,
    /// A limit in effect now on this agent's model alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<Limit>,
    /// Whether a run on this agent would start at once.
    pub free: bool,
}

/// Every account the roster's agents use, plus any brigade has state for.
pub fn capacity(
    settings: &Settings,
    roster: &Roster,
    now: u64,
    var: &dyn Fn(&str) -> Option<String>,
) -> Vec<AccountCapacity> {
    // Per account: its agents with their models, and its max_runs.
    type Members = (Vec<(String, String)>, Option<u32>);
    let mut accounts: BTreeMap<String, Members> = BTreeMap::new();
    for entry in roster.entries() {
        let agent = &entry.agent;
        let slot = accounts.entry(agent.account.name.clone()).or_default();
        let model = expand(&agent.model, var).unwrap_or_else(|_| agent.model.clone());
        slot.0.push((agent.name.clone(), model));
        slot.1 = agent.account.max_runs;
    }
    for name in accounts::known(settings) {
        accounts.entry(name).or_default();
    }
    let counts = running(settings);
    accounts
        .into_iter()
        .map(|(account, (agents, max_runs))| {
            let (running, waiting) = counts.get(&account).copied().unwrap_or_default();
            let state = accounts::load(settings, &account);
            // A limit or used-up quota on every model is the account's.
            let limit = state.limit_on("", now).map(|(limit, _)| limit);
            let agents: Vec<AgentCapacity> = agents
                .into_iter()
                .map(|(name, model)| AgentCapacity {
                    free: matches!(availability(&state, &model, running, max_runs, now), Availability::Free),
                    limit: state
                        .limit_on(&model, now)
                        .filter(|(_, scope)| scope.is_some())
                        .map(|(limit, _)| limit),
                    name,
                    model,
                })
                .collect();
            let free = agents.iter().any(|a| a.free);
            AccountCapacity {
                account,
                agents,
                max_runs,
                running,
                waiting,
                limit,
                quotas: state.current_quotas(now),
                usage: state.usage,
                quotas_read_at: state.quotas_read_at,
                serving: state.serving,
                free,
            }
        })
        .collect()
}

/// An agent as an orchestrator picks it: what it's good for, and whether each
/// of its routes would take a run now.
#[derive(Debug, Serialize)]
pub struct AgentView {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_for: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub benchmark: Option<Benchmark>,
    /// The model its server reports serving, when the roster knows that model,
    /// which then gives the best-for and benchmark.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    /// Whether a run on it would start now, on one route or another.
    pub free: bool,
    pub routes: Vec<RouteView>,
}

#[derive(Debug, Serialize)]
pub struct RouteView {
    pub account: String,
    pub harness: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    pub efforts: Vec<Effort>,
    pub description: String,
    pub source: Source,
    #[serde(flatten)]
    pub availability: Availability,
    pub running: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    /// The account's quotas covering the route's model, as last read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quotas: Vec<Quota>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quotas_read_at: Option<u64>,
    /// The models the account's server said it had loaded, when last asked.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub serving: Vec<String>,
}

/// Every agent, in roster order, with its routes in account order.
pub fn agents(settings: &Settings, roster: &Roster, now: u64, var: &dyn Fn(&str) -> Option<String>) -> Vec<AgentView> {
    let counts = running(settings);
    let mut states: BTreeMap<&str, AccountState> = BTreeMap::new();
    for entry in roster.entries() {
        let account = entry.agent.account.name.as_str();
        states
            .entry(account)
            .or_insert_with(|| accounts::load(settings, account));
    }
    roster
        .agents()
        .into_iter()
        .map(|first| {
            let agent = &first.agent;
            let served = served_model(roster, &states, &agent.name);
            let routes: Vec<RouteView> = roster
                .routes(&agent.name)
                .into_iter()
                .map(|entry| route(entry, &states[entry.agent.account.name.as_str()], &counts, now, var))
                .collect();
            AgentView {
                name: agent.name.clone(),
                best_for: served
                    .and_then(|m| m.best_for.clone())
                    .or_else(|| agent.best_for.clone()),
                benchmark: match served {
                    Some(model) => model.benchmark.clone(),
                    None => agent.benchmark.clone(),
                },
                served_model: served.map(|m| m.id.clone()),
                fallback: first.fallback.clone(),
                free: routes.iter().any(|r| matches!(r.availability, Availability::Free)),
                routes,
            }
        })
        .collect()
}

fn route(
    entry: &Entry,
    state: &AccountState,
    counts: &BTreeMap<String, (usize, usize)>,
    now: u64,
    var: &dyn Fn(&str) -> Option<String>,
) -> RouteView {
    let agent = &entry.agent;
    let model = expand(&agent.model, var).unwrap_or_else(|_| agent.model.clone());
    let running = counts.get(&agent.account.name).map_or(0, |count| count.0);
    let quotas: Vec<Quota> = state
        .current_quotas(now)
        .into_iter()
        .filter(|q| q.covers(&model))
        .collect();
    RouteView {
        account: agent.account.name.clone(),
        harness: agent.harness.name().to_string(),
        effort: agent.effort,
        efforts: agent.efforts().to_vec(),
        description: agent.description.clone(),
        source: entry.source,
        availability: availability(state, &model, running, agent.account.max_runs, now),
        running,
        max_runs: agent.account.max_runs,
        quotas_read_at: state.quotas_read_at.filter(|_| !quotas.is_empty()),
        quotas,
        serving: state.serving.clone(),
        model,
    }
}

/// The roster's entry for the model an agent's server reports, if it has one.
fn served_model<'a>(roster: &'a Roster, states: &BTreeMap<&str, AccountState>, agent: &str) -> Option<&'a ServedModel> {
    roster
        .routes(agent)
        .iter()
        .filter_map(|route| states.get(route.agent.account.name.as_str()))
        // A server listing several models may list every one it can load, so
        // the list doesn't say which one runs.
        .find_map(|state| match state.serving.as_slice() {
            [id] => roster.served_model(id),
            _ => None,
        })
}

/// Reads every account's quotas from its harness, and the models each model
/// server lists, all at once since each read takes a few seconds, and records
/// them. Returns what it couldn't read, and why.
pub fn refresh(settings: &Settings, roster: &Roster, now: u64) -> Vec<String> {
    let var = |name: &str| std::env::var(name).ok();
    let readable: Vec<_> = roster.accounts().iter().filter(|a| a.harness.is_some()).collect();
    let results: Vec<(String, Result<Vec<Quota>, String>)> = std::thread::scope(|scope| {
        let reads: Vec<_> = readable
            .iter()
            .map(|account| scope.spawn(move || (account.name.clone(), usage::read(account, &var, now))))
            .collect();
        reads.into_iter().filter_map(|read| read.join().ok()).collect()
    });
    let served: Vec<(String, Result<Vec<String>, String>)> = std::thread::scope(|scope| {
        let reads: Vec<_> = roster
            .accounts()
            .iter()
            .filter_map(|account| Some((account.name.clone(), account.models_url.clone()?)))
            .map(|(name, url)| scope.spawn(move || (name, usage::served_models(&url, &var))))
            .collect();
        reads.into_iter().filter_map(|read| read.join().ok()).collect()
    });
    let mut failures = Vec::new();
    for (account, result) in served {
        // What a server served before a failed read may not be what it serves now.
        let models = result.as_ref().cloned().unwrap_or_default();
        let recorded = accounts::record_serving(settings, &account, models);
        if let Err(error) = result.and(recorded) {
            failures.push(format!(
                "couldn't read which models the {account} account serves: {error}"
            ));
        }
    }
    for (account, result) in results {
        if let Err(error) = result.and_then(|quotas| accounts::record_quotas(settings, &account, quotas, now)) {
            failures.push(format!("couldn't read the {account} account's usage: {error}"));
        }
    }
    failures
}
