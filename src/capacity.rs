//! What each account and agent can take right now, for `brigade capacity`,
//! `brigade agents` and the orchestrators that read them.

use crate::accounts::{self, AccountState, Availability, Limit, Quota, Usage};
use crate::effort::Effort;
use crate::roster::{Benchmark, Entry, Roster, Source};
use crate::run_id::RunId;
use crate::runs::{self, State};
use crate::settings::Settings;
use crate::usage::{self, ReadError};
use crate::worker;
use serde::Serialize;
use std::collections::BTreeMap;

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
    /// The run trying the account's limit now that its backoff ran out; the
    /// account holds other runs until it ends.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe: Option<RunId>,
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
    /// Whether a run on this agent would start now, and if not, what holds it
    /// back, which may be a limit on the whole account.
    #[serde(flatten)]
    pub availability: Availability,
    /// Whether a run on this agent would start at once.
    pub free: bool,
}

/// Every account the roster's agents use, plus any brigade has state for.
pub fn capacity(settings: &Settings, roster: &Roster, now: u64) -> Vec<AccountCapacity> {
    let mut accounts: BTreeMap<_, _> = roster
        .models_by_account(&settings.env)
        .map(|(account, routes)| (account.name.clone(), (routes, account.max_runs)))
        .collect();
    for name in accounts::known(settings) {
        accounts.entry(name).or_default();
    }
    let (running, waiting) = (runs::running(settings), waiting(settings));
    let alive = |id: &RunId| runs::is_going(settings, id);
    accounts
        .into_iter()
        .map(|(account, (agents, max_runs))| {
            let running = running.get(&account).copied().unwrap_or(0);
            let waiting = waiting.get(&account).copied().unwrap_or(0);
            let state = accounts::load(settings, &account);
            let (limit, probe) = match state.account_availability(now, &alive) {
                Availability::Limited { limit, .. } => (Some(limit), None),
                Availability::Probing { limit, probe, .. } => (Some(limit), Some(probe)),
                Availability::Free | Availability::Full => (None, None),
            };
            let agents: Vec<AgentCapacity> = agents
                .into_iter()
                .map(|(entry, model)| {
                    let availability = state.availability(&model, None, &|| running, max_runs, now, &alive);
                    AgentCapacity {
                        free: availability == Availability::Free,
                        availability,
                        name: entry.agent.name.clone(),
                        model,
                    }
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
                probe,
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

/// The waiting runs on each account, each on the route holding it.
fn waiting(settings: &Settings) -> BTreeMap<String, usize> {
    let mut waiting: BTreeMap<String, usize> = BTreeMap::new();
    for run in runs::list(settings).iter().filter(|run| run.state == State::Waiting) {
        *waiting
            .entry(worker::listed_on(settings, run).account.clone())
            .or_default() += 1;
    }
    waiting
}

/// Every agent, in roster order, with its routes in account order.
pub fn agents(settings: &Settings, roster: &Roster, now: u64) -> Vec<AgentView> {
    let running = runs::running(settings);
    let mut by_agent: BTreeMap<&str, Vec<RouteView>> = BTreeMap::new();
    for (account, routes) in roster.models_by_account(&settings.env) {
        let state = accounts::load(settings, &account.name);
        for (entry, model) in routes {
            by_agent
                .entry(&entry.agent.name)
                .or_default()
                .push(route(settings, entry, &state, &running, now, model));
        }
    }
    roster
        .agents()
        .into_iter()
        .map(|first| {
            let agent = &first.agent;
            let routes = by_agent.remove(agent.name.as_str()).expect("each agent has a route");
            // A server listing several models may list every one it can load, so
            // the list doesn't say which one runs.
            let served = routes.iter().find_map(|route| match route.serving.as_slice() {
                [id] => roster.served_model(id),
                _ => None,
            });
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
    settings: &Settings,
    entry: &Entry,
    state: &AccountState,
    running: &BTreeMap<String, usize>,
    now: u64,
    model: String,
) -> RouteView {
    let agent = &entry.agent;
    let running = running.get(&agent.account.name).copied().unwrap_or(0);
    let quotas: Vec<Quota> = state
        .current_quotas(now)
        .into_iter()
        .filter(|q| q.covers(&model))
        .collect();
    RouteView {
        account: agent.account.name.clone(),
        harness: agent.harness.name().to_string(),
        effort: agent.effort,
        efforts: agent.efforts().as_slice().to_vec(),
        description: agent.description.clone(),
        source: entry.source,
        availability: state.availability(&model, None, &|| running, agent.account.max_runs, now, &|id| {
            runs::is_going(settings, id)
        }),
        running,
        max_runs: agent.account.max_runs,
        quotas_read_at: state.quotas_read_at.filter(|_| !quotas.is_empty()),
        quotas,
        serving: state.serving.clone(),
        model,
    }
}

/// Reads every account's quotas from its harness, and the models each model
/// server lists, all at once since each read takes a few seconds, and records
/// them. Returns what it couldn't read, and why.
pub fn refresh(settings: &Settings, roster: &Roster, now: u64) -> Vec<String> {
    let readable: Vec<_> = roster.accounts().iter().filter(|a| a.harness.is_some()).collect();
    let results: Vec<(String, Result<Vec<Quota>, ReadError>)> = std::thread::scope(|scope| {
        let reads: Vec<_> = readable
            .iter()
            .map(|account| {
                scope.spawn(move || {
                    (
                        account.name.clone(),
                        usage::read(account, &settings.env, settings.local_zone.as_deref(), now),
                    )
                })
            })
            .collect();
        reads.into_iter().filter_map(|read| read.join().ok()).collect()
    });
    let served: Vec<(String, Result<Vec<String>, ReadError>)> = std::thread::scope(|scope| {
        let reads: Vec<_> = roster
            .accounts()
            .iter()
            .filter_map(|account| Some((&account.name, account.models_url.as_deref()?)))
            .map(|(name, url)| scope.spawn(move || (name.clone(), usage::served_models(name, url, &settings.env))))
            .collect();
        reads.into_iter().filter_map(|read| read.join().ok()).collect()
    });
    let mut failures = Vec::new();
    for (account, result) in served {
        // What a server served before a failed read may not be what it serves now.
        let models = result.as_ref().cloned().unwrap_or_default();
        let recorded = accounts::record_serving(settings, &account, models).map_err(ReadError::Failed);
        if let Err(error) = result.and(recorded) {
            failures.push(failure(error, &format!("which models the {account} account serves")));
        }
    }
    for (account, result) in results {
        let recorded = result
            .and_then(|quotas| accounts::record_quotas(settings, &account, quotas, now).map_err(ReadError::Failed));
        if let Err(error) = recorded {
            failures.push(failure(error, &format!("the {account} account's usage")));
        }
    }
    failures
}

/// An unset variable already names the account that needs it.
fn failure(error: ReadError, what: &str) -> String {
    match error {
        ReadError::Unset(unset) => unset.to_string(),
        ReadError::Failed(error) => format!("couldn't read {what}: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::test_settings;
    use crate::vars::Env;

    #[test]
    fn a_route_whose_model_variable_is_unset_is_listed_under_its_template() {
        let roster = Roster::from_test_toml(
            r#"
            [[account]]
            name = "lab"
            harness = "claude"
            [[account.agent]]
            name = "reader"
            model = "example-$MODEL"
            description = "A lab agent"
        "#,
        );
        let dir = tempfile::tempdir().unwrap();
        let (unset, _) = test_settings(dir.path());
        assert_eq!(capacity(&unset, &roster, 0)[0].agents[0].model, "example-$MODEL");
        assert_eq!(agents(&unset, &roster, 0)[0].routes[0].model, "example-$MODEL");

        let set = Settings {
            env: Env::from_pairs([("MODEL", "model-30b")]),
            ..test_settings(dir.path()).0
        };
        assert_eq!(capacity(&set, &roster, 0)[0].agents[0].model, "example-model-30b");
        assert_eq!(agents(&set, &roster, 0)[0].routes[0].model, "example-model-30b");
    }
}
