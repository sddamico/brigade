//! What each account and agent can take right now, for `brigade capacity`,
//! `brigade agents` and the orchestrators that read them.

use crate::accounts::{self, AccountState, Availability, Cause, Cleared, Lifts, LimitInEffect, Quota, Scope, Usage};
use crate::effort::Effort;
use crate::kinded::Kinded;
use crate::roster::{Account, Benchmark, Roster, Route, Source};
use crate::run_id::RunId;
use crate::runs::{self, State};
use crate::settings::Settings;
use crate::usage::{self, ReadError};
use crate::vars::UnsetVar;
use crate::worker;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// A limit or used-up quota holding runs back, as `--json` shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LimitView {
    /// The model it's on; left out when it's on the whole account.
    #[serde(skip_serializing_if = "Scope::is_account")]
    pub model: Scope,
    pub since: u64,
    /// The harness's own `message` about a limit, or the `quota` that is
    /// used up.
    #[serde(flatten)]
    pub cause: Cause,
    /// One of `until`, `retry_at` and `probe`.
    #[serde(flatten)]
    pub lifts: Lifts,
}

/// A limit in effect under the state it gives the route or account it
/// holds back.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LimitHold {
    Limited {
        limit: LimitView,
    },
    /// A backoff ran out and run `limit.probe` is trying the limit; the rest
    /// are held until it ends.
    Probing {
        limit: LimitView,
    },
}

impl LimitHold {
    pub fn of(limit: LimitInEffect) -> LimitHold {
        let LimitInEffect {
            scope,
            since,
            cause,
            lifts,
        } = limit;
        let probed = matches!(lifts, Lifts::Probe(_));
        let limit = LimitView {
            model: scope,
            since,
            cause,
            lifts,
        };
        if probed {
            LimitHold::Probing { limit }
        } else {
            LimitHold::Limited { limit }
        }
    }

    pub fn limit(&self) -> &LimitView {
        match self {
            LimitHold::Limited { limit } | LimitHold::Probing { limit } => limit,
        }
    }
}

/// Whether a run on a route would start now, and if not, what holds it back.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RouteState {
    Free,
    /// Its account is running as many runs as it takes.
    Full,
    /// A limit on the route's model or on its whole account.
    #[serde(untagged)]
    Held(LimitHold),
}

impl RouteState {
    fn of(availability: Availability) -> RouteState {
        match availability {
            Availability::Free => RouteState::Free,
            Availability::Full => RouteState::Full,
            Availability::Limited(limit) => RouteState::Held(LimitHold::of(limit)),
        }
    }
}

/// What an account can take now.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AccountAvailability {
    /// A run on at least one of its agents would start at once.
    Free,
    /// None would, and a slot or a model's limit holds each of them.
    Full,
    /// Each of its agents is held by a limit on its own model.
    EveryModelLimited,
    NoAgents,
    /// A limit on the whole account.
    #[serde(untagged)]
    Held(LimitHold),
}

impl AccountAvailability {
    /// `limit` is the limit on the whole account, if one holds it.
    fn of(limit: Option<LimitInEffect>, agents: &[AgentCapacity]) -> AccountAvailability {
        match limit {
            Some(limit) => AccountAvailability::Held(LimitHold::of(limit)),
            None if agents.is_empty() => AccountAvailability::NoAgents,
            None if agents.iter().all(|a| matches!(a.state, RouteState::Held(_))) => {
                AccountAvailability::EveryModelLimited
            }
            None if agents.iter().any(|a| a.state == RouteState::Free) => AccountAvailability::Free,
            None => AccountAvailability::Full,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AccountCapacity {
    pub account: String,
    pub agents: Vec<AgentCapacity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    pub running: usize,
    pub waiting: usize,
    /// With the `limit` holding the whole account back, when one does.
    #[serde(flatten)]
    pub state: AccountAvailability,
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
}

#[derive(Debug, Serialize)]
pub struct AgentCapacity {
    pub name: String,
    pub model: String,
    /// With the `limit` holding it back, which may be on the whole account.
    #[serde(flatten)]
    pub state: RouteState,
}

/// Every account of the roster, plus any brigade has state for, by name.
pub fn capacity(settings: &Settings, roster: &Roster, now: u64) -> Result<Vec<AccountCapacity>, String> {
    let names: BTreeSet<String> = roster
        .accounts()
        .iter()
        .map(|account| account.name.clone())
        .chain(accounts::known(settings))
        .collect();
    let (running, waiting) = (runs::running(settings), waiting(settings)?);
    let alive = |id: &RunId| runs::is_going(settings, id);
    names
        .into_iter()
        .map(|account| {
            let max_runs = roster.account(&account).and_then(|account| account.max_runs);
            let running = running.get(&account).copied().unwrap_or(0);
            let waiting = waiting.get(&account).copied().unwrap_or(0);
            let state = accounts::load(settings, &account)?;
            let agents: Vec<AgentCapacity> = roster
                .routes_on(&account)
                .into_iter()
                .map(|route| {
                    let model = route.listed_model(&settings.env);
                    let availability = state.availability(&model, None, &|| running, max_runs, now, &alive);
                    AgentCapacity {
                        state: RouteState::of(availability),
                        name: route.agent.clone(),
                        model,
                    }
                })
                .collect();
            Ok(AccountCapacity {
                state: AccountAvailability::of(state.account_limit(now, &alive), &agents),
                account,
                agents,
                max_runs,
                running,
                waiting,
                quotas: state.current_quotas(now),
                quotas_read_at: state.quotas.as_ref().map(|reading| reading.read_at),
                usage: state.usage,
                serving: state.serving,
            })
        })
        .collect()
}

/// An agent as an orchestrator picks it: what it's good for, and whether each
/// of its routes would take a run now.
#[derive(Debug, Serialize)]
pub struct AgentView {
    pub name: String,
    /// What it is, as the roster writes it, or as the served model's entry
    /// does. Each route says which product it runs in.
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_for: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub benchmark: Option<Benchmark>,
    /// The model its server reports serving, when the roster knows that model,
    /// which then gives the description, best-for and benchmark.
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
    /// What replies call the harness, e.g. Claude Code.
    pub product: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    pub efforts: Vec<Effort>,
    /// The roster the route's account is from.
    pub source: Source,
    /// With the `limit` holding it back, which may be on the whole account.
    #[serde(flatten)]
    pub state: RouteState,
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
fn waiting(settings: &Settings) -> Result<BTreeMap<String, usize>, String> {
    let mut waiting: BTreeMap<String, usize> = BTreeMap::new();
    for run in runs::list(settings).iter().filter(|run| run.state == State::Waiting) {
        *waiting
            .entry(worker::listed_on(settings, run)?.account.clone())
            .or_default() += 1;
    }
    Ok(waiting)
}

/// Every agent, in roster order, with its routes in account order.
pub fn agents(settings: &Settings, roster: &Roster, now: u64) -> Result<Vec<AgentView>, String> {
    let running = runs::running(settings);
    let mut by_agent: BTreeMap<&str, Vec<RouteView>> = BTreeMap::new();
    for account in roster.accounts() {
        let state = accounts::load(settings, &account.name)?;
        for on_account in roster.routes_on(&account.name) {
            by_agent
                .entry(&on_account.agent)
                .or_default()
                .push(route(settings, on_account, account, &state, &running, now));
        }
    }
    let agents = roster
        .agents()
        .iter()
        .map(|agent| {
            let routes = by_agent.remove(agent.name.as_str()).expect("each agent has a route");
            // A server listing several models may list every one it can load, so
            // the list doesn't say which one runs.
            let served = routes.iter().find_map(|route| match route.serving.as_slice() {
                [id] => roster.served_model(id),
                _ => None,
            });
            AgentView {
                name: agent.name.clone(),
                description: served
                    .and_then(|m| m.description.clone())
                    .unwrap_or_else(|| agent.description.clone()),
                best_for: served
                    .and_then(|m| m.best_for.clone())
                    .or_else(|| agent.best_for.clone()),
                benchmark: match served {
                    Some(model) => model.benchmark.clone(),
                    None => agent.benchmark.clone(),
                },
                served_model: served.map(|m| m.id.clone()),
                fallback: agent.fallback.clone(),
                free: routes.iter().any(|r| r.state == RouteState::Free),
                routes,
            }
        })
        .collect();
    Ok(agents)
}

fn route(
    settings: &Settings,
    route: &Route,
    account: &Account,
    state: &AccountState,
    running: &BTreeMap<String, usize>,
    now: u64,
) -> RouteView {
    let model = route.listed_model(&settings.env);
    let running = running.get(&account.name).copied().unwrap_or(0);
    let quotas: Vec<Quota> = state
        .current_quotas(now)
        .into_iter()
        .filter(|q| q.covers.includes(&model))
        .collect();
    let availability = state.availability(&model, None, &|| running, account.max_runs, now, &|id| {
        runs::is_going(settings, id)
    });
    RouteView {
        account: account.name.clone(),
        harness: route.harness.name().to_string(),
        product: route.harness.product().to_string(),
        effort: route.effort,
        efforts: route.efforts.clone(),
        source: account.source,
        state: RouteState::of(availability),
        running,
        max_runs: account.max_runs,
        quotas_read_at: state
            .quotas
            .as_ref()
            .map(|reading| reading.read_at)
            .filter(|_| !quotas.is_empty()),
        quotas,
        serving: state.serving.clone(),
        model,
    }
}

/// Something a refresh couldn't read from an account, or read and couldn't
/// record.
#[derive(Debug)]
pub struct RefreshFailure {
    pub account: String,
    pub what: Refreshed,
    pub error: RefreshError,
}

/// A refresh failure as `--json` and the MCP tools show it, with the
/// `message` the command line prints.
#[derive(Debug, Serialize)]
pub struct RefreshFailureView {
    pub account: String,
    pub what: Refreshed,
    pub kind: &'static str,
    pub message: String,
}

/// What a refresh reads from an account.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Refreshed {
    Usage,
    ServedModels,
}

#[derive(Debug, PartialEq)]
pub enum RefreshError {
    /// The read needs a variable that isn't set, so it was never tried.
    Unset(UnsetVar),
    Unread(String),
    /// It was read, but didn't reach the account's state.
    Unrecorded(String),
}

impl Kinded for RefreshFailure {
    fn kind(&self) -> &'static str {
        match self.error {
            RefreshError::Unset(_) => "unset_var",
            RefreshError::Unread(_) => "unread",
            RefreshError::Unrecorded(_) => "unrecorded",
        }
    }

    fn message_for(&self, mcp_host: Option<&str>) -> String {
        match &self.error {
            RefreshError::Unset(unset) => unset.message_for(mcp_host),
            _ => self.to_string(),
        }
    }
}

impl From<ReadError> for RefreshError {
    fn from(error: ReadError) -> RefreshError {
        match error {
            ReadError::Unset(unset) => RefreshError::Unset(unset),
            ReadError::Failed(error) => RefreshError::Unread(error),
        }
    }
}

impl fmt::Display for RefreshFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let account = &self.account;
        let what = match self.what {
            Refreshed::Usage => format!("the {account} account's usage"),
            Refreshed::ServedModels => format!("which models the {account} account serves"),
        };
        match &self.error {
            // An unset variable already names the account that needs it.
            RefreshError::Unset(unset) => write!(f, "{unset}"),
            RefreshError::Unread(error) => write!(f, "couldn't read {what}: {error}"),
            RefreshError::Unrecorded(error) => write!(f, "read {what} but couldn't record it: {error}"),
        }
    }
}

/// Reads every account's quotas from its harness, and the models each model
/// server lists, all at once since each read takes a few seconds, and records
/// them. Returns what it couldn't read or record.
pub fn refresh(settings: &Settings, roster: &Roster, now: u64) -> Vec<RefreshFailure> {
    let readable: Vec<_> = roster
        .accounts()
        .iter()
        .filter_map(|account| Some((account, usage::readable(account)?)))
        .collect();
    let results: Vec<(String, Result<Vec<Quota>, ReadError>)> = std::thread::scope(|scope| {
        let reads: Vec<_> = readable
            .iter()
            .map(|&(account, harness)| {
                scope.spawn(move || {
                    (
                        account.name.clone(),
                        usage::read(account, harness, &settings.env, settings.local_zone.as_deref(), now),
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
    let record = |account: &str, change: &dyn Fn(&mut AccountState)| {
        accounts::update(settings, account, change)
            .saved()
            .map_err(RefreshError::Unrecorded)
    };
    let mut failures = Vec::new();
    for (account, result) in served {
        // What a server served before a failed read may not be what it serves now.
        let models = result.as_ref().cloned().unwrap_or_default();
        let recorded = record(&account, &|state| state.serving = models.clone());
        if let Err(error) = result.map_err(RefreshError::from).and(recorded) {
            failures.push(RefreshFailure {
                account,
                what: Refreshed::ServedModels,
                error,
            });
        }
    }
    for (account, result) in results {
        let recorded = result
            .map_err(RefreshError::from)
            .and_then(|quotas| record(&account, &|state| state.record_quotas(quotas.clone(), now)));
        if let Err(error) = recorded {
            failures.push(RefreshFailure {
                account,
                what: Refreshed::Usage,
                error,
            });
        }
    }
    failures
}

/// What `brigade agents` reports, as `--json` and the MCP tool print it.
#[derive(Debug, Serialize)]
pub struct AgentsReport {
    pub agents: Vec<AgentView>,
    /// What a refresh couldn't read or record; none unless one was asked for.
    pub refresh_failures: Vec<RefreshFailureView>,
}

/// What `brigade capacity` reports, as `--json` and the MCP tool print it.
#[derive(Debug, Serialize)]
pub struct CapacityReport {
    pub accounts: Vec<AccountCapacity>,
    /// What a refresh couldn't read or record; none unless one was asked for.
    pub refresh_failures: Vec<RefreshFailureView>,
}

/// Every agent as it stands now, after reading every account's quotas when
/// `refresh` asks. `mcp_host` is the host of the session the report is for,
/// when it's for one.
pub fn agents_report(
    settings: &Settings,
    roster: &Roster,
    refresh: bool,
    mcp_host: Option<&str>,
) -> Result<AgentsReport, String> {
    let refresh_failures = refreshed(settings, roster, refresh, mcp_host);
    Ok(AgentsReport {
        agents: agents(settings, roster, settings.now())?,
        refresh_failures,
    })
}

/// Every account as it stands now, after reading its quotas when `refresh`
/// asks, for a session in `mcp_host` when it's for one.
pub fn capacity_report(
    settings: &Settings,
    roster: &Roster,
    refresh: bool,
    mcp_host: Option<&str>,
) -> Result<CapacityReport, String> {
    let refresh_failures = refreshed(settings, roster, refresh, mcp_host);
    Ok(CapacityReport {
        accounts: capacity(settings, roster, settings.now())?,
        refresh_failures,
    })
}

fn refreshed(settings: &Settings, roster: &Roster, refresh: bool, mcp_host: Option<&str>) -> Vec<RefreshFailureView> {
    if !refresh {
        return Vec::new();
    }
    self::refresh(settings, roster, settings.now())
        .into_iter()
        .map(|failure| RefreshFailureView {
            kind: failure.kind(),
            message: failure.message_for(mcp_host),
            account: failure.account,
            what: failure.what,
        })
        .collect()
}

/// Why `clear` changed nothing.
#[derive(Debug, PartialEq)]
pub enum ClearError {
    NoSuchAccount {
        account: String,
    },
    /// The account's state couldn't be locked or saved.
    State(String),
}

impl fmt::Display for ClearError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClearError::NoSuchAccount { account } => write!(f, "there's no {account} account"),
            ClearError::State(error) => write!(f, "{error}"),
        }
    }
}

/// Forgets every limit and used-up quota on `account`, which is one of the
/// roster's or one brigade has state for. State that can't be read is
/// replaced.
pub fn clear(settings: &Settings, roster: &Roster, account: &str) -> Result<Cleared, ClearError> {
    // The name becomes a file name, so it has to be one brigade knows.
    let known = roster.accounts().iter().any(|a| a.name == account)
        || accounts::known(settings).iter().any(|known| known == account);
    if !known {
        return Err(ClearError::NoSuchAccount {
            account: account.to_string(),
        });
    }
    accounts::clear(settings, account, settings.now()).map_err(ClearError::State)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{Forgot, UsedUp, Window};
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
        assert_eq!(
            capacity(&unset, &roster, 0).unwrap()[0].agents[0].model,
            "example-$MODEL"
        );
        assert_eq!(agents(&unset, &roster, 0).unwrap()[0].routes[0].model, "example-$MODEL");

        let set = Settings {
            env: Env::from_pairs([("MODEL", "model-30b")]),
            ..test_settings(dir.path()).0
        };
        assert_eq!(
            capacity(&set, &roster, 0).unwrap()[0].agents[0].model,
            "example-model-30b"
        );
        assert_eq!(
            agents(&set, &roster, 0).unwrap()[0].routes[0].model,
            "example-model-30b"
        );
    }

    #[test]
    fn capacity_lists_each_roster_account_once_with_its_routes() {
        let roster = Roster::from_test_toml(
            r#"
            [[catalog]]
            name = "reader"
            description = "A test agent"
            models = { claude = "example-model-30b", codex = "example-model-70b" }

            [[account]]
            name = "work"
            harness = "claude"
            max_runs = 2
            agents = ["reader"]

            [[account]]
            name = "home"
            harness = "codex"
            agents = ["reader"]
            [[account.agent]]
            name = "writer"
            model = "example-model-9b"
            description = "A test agent"

            [[account]]
            name = "idle"
            max_runs = 1
        "#,
        );
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let accounts = capacity(&settings, &roster, 0).unwrap();
        let listed: Vec<_> = accounts
            .iter()
            .map(|account| {
                let agents: Vec<_> = account
                    .agents
                    .iter()
                    .map(|agent| (agent.name.as_str(), agent.model.as_str()))
                    .collect();
                (account.account.as_str(), account.max_runs, agents)
            })
            .collect();
        assert_eq!(
            listed,
            [
                (
                    "home",
                    None,
                    vec![("reader", "example-model-70b"), ("writer", "example-model-9b")]
                ),
                ("idle", Some(1), vec![]),
                ("work", Some(2), vec![("reader", "example-model-30b")]),
            ]
        );
        assert_eq!(
            accounts[1].state,
            AccountAvailability::NoAgents,
            "an account that offers nothing is still the roster's"
        );
    }

    fn limit_on(scope: Scope, lifts: Lifts) -> LimitInEffect {
        LimitInEffect {
            scope,
            since: 1_000,
            cause: Cause::Message("credits too low".into()),
            lifts,
        }
    }

    fn agent(name: &str, availability: Availability) -> AgentCapacity {
        AgentCapacity {
            name: name.into(),
            model: format!("example-{name}"),
            state: RouteState::of(availability),
        }
    }

    fn limited(name: &str) -> AgentCapacity {
        let on_model = limit_on(Scope::Model(format!("example-{name}")), Lifts::Until(9_000));
        agent(name, Availability::Limited(on_model))
    }

    #[test]
    fn an_account_whose_every_model_is_limited_says_so_in_its_state() {
        let state = |agents: &[AgentCapacity]| AccountAvailability::of(None, agents);
        assert_eq!(
            state(&[limited("neon"), limited("hydrogen")]),
            AccountAvailability::EveryModelLimited
        );
        assert_eq!(
            state(&[limited("neon"), agent("hydrogen", Availability::Free)]),
            AccountAvailability::Free,
            "a run on hydrogen would start"
        );
        assert_eq!(
            state(&[limited("neon"), agent("hydrogen", Availability::Full)]),
            AccountAvailability::Full,
            "hydrogen waits for a slot, not a limit"
        );
        assert_eq!(state(&[]), AccountAvailability::NoAgents);
    }

    #[test]
    fn a_limit_on_the_whole_account_is_the_accounts_state() {
        let on_account = limit_on(Scope::Account, Lifts::Until(9_000));
        let agents = [agent("neon", Availability::Limited(on_account.clone()))];
        assert_eq!(
            AccountAvailability::of(Some(on_account.clone()), &agents),
            AccountAvailability::Held(LimitHold::of(on_account)),
            "not every model limited, which is for limits on each model alone"
        );
    }

    #[test]
    fn a_limit_shows_when_it_lifts_and_nothing_of_its_backoff() {
        let json = |limit: LimitInEffect| serde_json::to_value(RouteState::of(Availability::Limited(limit))).unwrap();
        assert_eq!(
            json(limit_on(Scope::Account, Lifts::Until(9_000))),
            serde_json::json!({"state": "limited",
                "limit": {"since": 1_000, "message": "credits too low", "until": 9_000}})
        );
        assert_eq!(
            json(limit_on(Scope::Model("example-neon".into()), Lifts::RetryAt(2_800))),
            serde_json::json!({"state": "limited",
                "limit": {"model": "example-neon", "since": 1_000, "message": "credits too low", "retry_at": 2_800}})
        );
        let probe = RunId::parse("neon-000001").unwrap();
        assert_eq!(
            json(limit_on(Scope::Account, Lifts::Probe(probe))),
            serde_json::json!({"state": "probing",
                "limit": {"since": 1_000, "message": "credits too low", "probe": "neon-000001"}})
        );
        assert_eq!(
            serde_json::to_value(RouteState::of(Availability::Full)).unwrap(),
            serde_json::json!({"state": "full"})
        );
    }

    #[test]
    fn a_limit_from_a_used_up_quota_names_the_quota_not_a_message() {
        let limit = LimitInEffect {
            scope: Scope::Account,
            since: 1_000,
            cause: Cause::Quota(UsedUp {
                name: "codex".into(),
                window: Window::Minutes(300),
            }),
            lifts: Lifts::Until(9_000),
        };
        assert_eq!(
            serde_json::to_value(RouteState::of(Availability::Limited(limit))).unwrap(),
            serde_json::json!({"state": "limited",
                "limit": {"since": 1_000, "quota": {"name": "codex", "window": {"minutes": 300}}, "until": 9_000}})
        );
    }

    #[test]
    fn a_refresh_that_read_but_couldnt_record_says_so() {
        let failure = |what, error| {
            RefreshFailure {
                account: "agy".into(),
                what,
                error,
            }
            .to_string()
        };
        assert_eq!(
            failure(
                Refreshed::Usage,
                RefreshError::Unrecorded("can't write the file".into())
            ),
            "read the agy account's usage but couldn't record it: can't write the file"
        );
        assert_eq!(
            failure(Refreshed::ServedModels, RefreshError::Unread("no reply".into())),
            "couldn't read which models the agy account serves: no reply"
        );
    }

    #[test]
    fn clear_takes_only_an_account_brigade_knows() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::built_in();
        assert_eq!(
            clear(&settings, &roster, "../elsewhere"),
            Err(ClearError::NoSuchAccount {
                account: "../elsewhere".into()
            })
        );
        assert!(
            !settings.state_dir.join("accounts").exists(),
            "a name that isn't an account's names no file"
        );

        // An account the roster no longer has, with state from when it did.
        accounts::update(&settings, "retired", |state| {
            state.record_limit(&Scope::Account, "out of usage", Some(9_000), 1_000);
        })
        .saved()
        .unwrap();
        assert_eq!(
            clear(&settings, &roster, "retired"),
            Ok(Cleared::Forgot(Forgot { limits: 1, quotas: 0 }))
        );
    }
}
