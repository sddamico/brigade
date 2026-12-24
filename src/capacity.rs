//! What each account and agent can take right now, for `brigade capacity`,
//! `brigade agents` and the orchestrators that read them.

use crate::accounts::{
    self, AccountState, At, Availability, Cause, Cleared, Lifts, LimitInEffect, Quota, Scope, Unreadable, Usage,
};
use crate::effort::Effort;
use crate::kinded::Kinded;
use crate::roster::{Account, Benchmark, NoAccount, Origin, Roster, Route, Source};
use crate::run_id::RunId;
use crate::runs::{self, State};
use crate::settings::Settings;
use crate::usage::{self, ReadError};
use crate::vars::{UnsetVar, VarGap};
use crate::worker::{self, Holds, Look};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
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
    /// Its model, env or args need the variable `var`, which isn't set, so
    /// `run` refuses it whatever its account has room for.
    UnsetVar {
        var: String,
        /// Says how in a listing; `run` refuses either alike.
        #[serde(skip)]
        gap: VarGap,
    },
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

    fn is_unset_var(&self) -> bool {
        matches!(self, RouteState::UnsetVar { .. })
    }
}

impl Holds for RouteState {
    fn is_full(&self) -> bool {
        *self == RouteState::Full
    }
}

/// The account's quotas as a listing shows them: each one's use to four
/// places, so agy's 0.93 remaining reads as 0.07 used and not
/// 0.06999999999999995. One with any room left stays under 1, which is what
/// holds runs back.
fn shown_quotas(state: &AccountState, now: u64) -> Vec<Quota> {
    let mut quotas = state.current_quotas(now);
    for quota in &mut quotas {
        let rounded = (quota.used * 10_000.0).round() / 10_000.0;
        quota.used = if quota.used < 1.0 { rounded.min(0.9999) } else { rounded };
    }
    quotas
}

/// What a listing shows of a route: its model as `Route::listed_model` names
/// it, and whether a run on it would start now. `running` counts the runs
/// going on its account, which takes `max_runs`.
fn listed(
    settings: &Settings,
    route: &Route,
    state: &AccountState,
    running: usize,
    max_runs: Option<u32>,
    now: u64,
) -> (String, RouteState) {
    let model = route.listed_model(&settings.env);
    let route_state = match route
        .resolve(&settings.env)
        .and_then(|_| route.limit_model(&settings.env))
    {
        Err(unset) => RouteState::UnsetVar {
            var: unset.name,
            gap: unset.gap,
        },
        Ok(meant) => {
            let alive = |id: &RunId| runs::is_going(settings, id);
            RouteState::of(state.availability(&meant, None, &|| running, max_runs, At::new(now, &alive)))
        }
    };
    (model, route_state)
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
    /// Each of its agents needs a variable that isn't set.
    EveryAgentUnsetVar,
    NoAgents,
    /// `enabled = false` in `file` turned it off while runs were going or
    /// waiting on it, so it's listed until they end.
    TurnedOff {
        #[serde(rename = "file")]
        origin: Origin,
    },
    /// A limit on the whole account.
    #[serde(untagged)]
    Held(LimitHold),
}

impl AccountAvailability {
    /// `limit` is the limit on the whole account, if one holds it. Without
    /// one, the account is judged by the agents whose variables are set: the
    /// rest wait for neither a slot nor a limit.
    fn of(limit: Option<LimitInEffect>, agents: &[AgentCapacity]) -> AccountAvailability {
        let set: Vec<&RouteState> = agents
            .iter()
            .map(|agent| &agent.state)
            .filter(|state| !state.is_unset_var())
            .collect();
        match limit {
            Some(limit) => AccountAvailability::Held(LimitHold::of(limit)),
            None if agents.is_empty() => AccountAvailability::NoAgents,
            None if set.is_empty() => AccountAvailability::EveryAgentUnsetVar,
            None if set.iter().all(|state| matches!(state, RouteState::Held(_))) => {
                AccountAvailability::EveryModelLimited
            }
            None if set.contains(&&RouteState::Free) => AccountAvailability::Free,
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
    /// The limits on models none of its routes use, which a run reaches by
    /// choosing its own model.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub other_limits: Vec<LimitHold>,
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

/// Every account of the roster, in the order runs try them, then those it
/// turned off that runs are still going or waiting on. State brigade holds
/// for an account the roster no longer has is left alone.
pub fn capacity(settings: &Settings, roster: &Roster, now: u64) -> Result<Vec<AccountCapacity>, Unreadable> {
    let (running, waiting) = (runs::running(settings), waiting(settings)?);
    let alive = |id: &RunId| runs::is_going(settings, id);
    let listing = |name: &str, max_runs: Option<u32>, turned_off: Option<&Origin>| {
        let running = running.get(name).copied().unwrap_or(0);
        let waiting = waiting.get(name).copied().unwrap_or(0);
        let state = accounts::load(settings, name)?;
        let routes = roster.routes_on(name);
        let agents: Vec<AgentCapacity> = routes
            .iter()
            .map(|route| {
                let (model, route_state) = listed(settings, route, &state, running, max_runs, now);
                AgentCapacity {
                    name: route.agent.clone(),
                    model,
                    state: route_state,
                }
            })
            .collect();
        let routed: Vec<String> = routes
            .iter()
            .filter_map(|route| route.limit_model(&settings.env).ok())
            .collect();
        let routed: Vec<&str> = routed.iter().map(String::as_str).collect();
        let at = At::new(now, &alive);
        let other_limits = state
            .in_effect(&routed, at)
            .into_iter()
            .filter(|limit| matches!(&limit.scope, Scope::Model(model) if !routed.contains(&model.as_str())))
            .map(LimitHold::of)
            .collect();
        Ok(AccountCapacity {
            state: match turned_off {
                Some(origin) => AccountAvailability::TurnedOff { origin: origin.clone() },
                None => AccountAvailability::of(state.account_limit(at), &agents),
            },
            other_limits,
            account: name.to_string(),
            agents,
            max_runs,
            running,
            waiting,
            quotas: shown_quotas(&state, now),
            quotas_read_at: state.quotas.as_ref().map(|reading| reading.read_at),
            usage: state.current_usage(now),
            serving: state.serving,
        })
    };
    let turned_off = roster
        .turned_off_accounts()
        .filter(|turn_off| running.contains_key(&turn_off.account) || waiting.contains_key(&turn_off.account));
    roster
        .accounts()
        .iter()
        .map(|account| listing(&account.name, account.max_runs, None))
        .chain(turned_off.map(|turn_off| listing(&turn_off.account, None, Some(&turn_off.origin))))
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
    /// The model the server of its first route's account reports serving,
    /// when the roster knows that model, which then gives the best-for and
    /// benchmark, and the description when its entry has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    /// Whether a run that names only the agent would start now: on one of
    /// its routes, or on one of its fallback's once its own are all limited.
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
fn waiting(settings: &Settings) -> Result<BTreeMap<String, usize>, Unreadable> {
    let mut waiting: BTreeMap<String, usize> = BTreeMap::new();
    for run in runs::list(settings).iter().filter(|run| run.state == State::Waiting) {
        let on_account = waiting
            .entry(worker::listed_on(settings, run)?.account.clone())
            .or_default();
        *on_account = on_account.saturating_add(1);
    }
    Ok(waiting)
}

/// Every agent, in roster order, with its routes in account order.
pub fn agents(settings: &Settings, roster: &Roster, now: u64) -> Result<Vec<AgentView>, Unreadable> {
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
    let needs_unset_var: BTreeSet<&str> = by_agent
        .iter()
        .filter(|(_, routes)| routes.iter().any(|route| route.state.is_unset_var()))
        .map(|(agent, _)| *agent)
        .collect();
    // A run that names only the agent looks at the agent's routes and then
    // its fallback's, by the rule its worker looks by.
    let mut starts_now: BTreeSet<&str> = BTreeSet::new();
    for agent in roster.agents() {
        let routes_of = |name: &str| by_agent.get(name).map_or(&[][..], Vec::as_slice);
        let own = routes_of(&agent.name);
        let fallback = agent.fallback.as_deref().map_or(&[][..], routes_of);
        let planned: Vec<&RouteState> = own.iter().chain(fallback).map(|route| &route.state).collect();
        let Ok(look) = worker::look_over::<_, Infallible>(own.len(), planned.len(), |route, _| {
            Ok(planned
                .get(route)
                .copied()
                .filter(|state| **state != RouteState::Free)
                .cloned())
        });
        if matches!(look, Look::Free) {
            starts_now.insert(&agent.name);
        }
    }
    let agents = roster
        .agents()
        .iter()
        .map(|agent| {
            let routes = by_agent.remove(agent.name.as_str()).unwrap_or_default();
            // The agent is described by the account of its first route, so
            // only what that account serves can describe it instead. A server
            // listing several models may list every one it can load, so the
            // list doesn't say which one runs.
            let served = match routes.first().map(|route| route.serving.as_slice()) {
                Some([id]) => roster.served_model(id),
                _ => None,
            };
            // The roster's best-for and benchmark are of the model it names,
            // not of the one being served.
            let (description, best_for, benchmark) = match served {
                Some(model) => (
                    model.description.as_ref().unwrap_or(&agent.description),
                    &model.best_for,
                    &model.benchmark,
                ),
                None => (&agent.description, &agent.best_for, &agent.benchmark),
            };
            // A run plans every route of its agent and of its fallback, and
            // is refused when one of them needs a variable that isn't set.
            let refused = [Some(&agent.name), agent.fallback.as_ref()]
                .into_iter()
                .flatten()
                .any(|planned| needs_unset_var.contains(planned.as_str()));
            AgentView {
                name: agent.name.clone(),
                description: description.clone(),
                best_for: best_for.clone(),
                benchmark: benchmark.clone(),
                served_model: served.map(|m| m.id.clone()),
                fallback: agent.fallback.clone(),
                free: !refused && starts_now.contains(agent.name.as_str()),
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
    let running = running.get(&account.name).copied().unwrap_or(0);
    let (model, route_state) = listed(settings, route, state, running, account.max_runs, now);
    let meant = route.limit_model(&settings.env).ok();
    let quotas: Vec<Quota> = shown_quotas(state, now)
        .into_iter()
        .filter(|q| meant.as_deref().map_or(q.covers.is_all(), |m| q.covers.includes(m)))
        .collect();
    RouteView {
        account: account.name.clone(),
        harness: route.harness.name().to_string(),
        product: route.harness.product().to_string(),
        effort: route.effort,
        efforts: route.efforts.clone(),
        source: account.source,
        state: route_state,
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
        let account = &self.account;
        let what = match self.what {
            Refreshed::Usage => format!("the {account} account's usage"),
            Refreshed::ServedModels => format!("which models the {account} account serves"),
        };
        match &self.error {
            RefreshError::Unset(unset) => format!("couldn't read {what}: {}", unset.message_for(mcp_host)),
            RefreshError::Unread(error) => format!("couldn't read {what}: {error}"),
            RefreshError::Unrecorded(error) => format!("read {what} but couldn't record it: {error}"),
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
        f.write_str(&self.message_for(None))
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
                        usage::read(settings, roster, account, harness, now),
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
            .map_err(|error| RefreshError::Unrecorded(error.to_string()))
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
    pub roster_warnings: Vec<RosterWarningView>,
}

/// A roster warning as `--json` and the MCP tools show it, with the `message`
/// the command line prints.
#[derive(Debug, Serialize)]
pub struct RosterWarningView {
    pub kind: &'static str,
    pub message: String,
}

fn roster_warnings(roster: &Roster, mcp_host: Option<&str>) -> Vec<RosterWarningView> {
    roster
        .warnings()
        .iter()
        .map(|warning| RosterWarningView {
            kind: warning.kind(),
            message: warning.message_for(mcp_host),
        })
        .collect()
}

/// What `brigade capacity` reports, as `--json` and the MCP tool print it.
#[derive(Debug, Serialize)]
pub struct CapacityReport {
    pub accounts: Vec<AccountCapacity>,
    /// What a refresh couldn't read or record; none unless one was asked for.
    pub refresh_failures: Vec<RefreshFailureView>,
    pub roster_warnings: Vec<RosterWarningView>,
}

/// What `brigade capacity --clear` reports, as `--json` and the MCP tool print
/// it: what the clear did, then every account as it stands after it.
#[derive(Debug, Serialize)]
pub struct ClearedReport {
    pub cleared: ClearedView,
    #[serde(flatten)]
    pub report: CapacityReport,
}

#[derive(Debug, Serialize)]
pub struct ClearedView {
    pub account: String,
    #[serde(flatten)]
    pub cleared: Cleared,
}

/// Every agent as it stands now, after reading every account's quotas when
/// `refresh` asks. `mcp_host` is the host of the session the report is for,
/// when it's for one.
pub fn agents_report(
    settings: &Settings,
    roster: &Roster,
    refresh: bool,
    mcp_host: Option<&str>,
) -> Result<AgentsReport, Unreadable> {
    let refresh_failures = refreshed(settings, roster, refresh, mcp_host);
    Ok(AgentsReport {
        agents: agents(settings, roster, settings.now())?,
        refresh_failures,
        roster_warnings: roster_warnings(roster, mcp_host),
    })
}

/// Every account as it stands now, after reading its quotas when `refresh`
/// asks, for a session in `mcp_host` when it's for one.
pub fn capacity_report(
    settings: &Settings,
    roster: &Roster,
    refresh: bool,
    mcp_host: Option<&str>,
) -> Result<CapacityReport, Unreadable> {
    let refresh_failures = refreshed(settings, roster, refresh, mcp_host);
    Ok(CapacityReport {
        accounts: capacity(settings, roster, settings.now())?,
        refresh_failures,
        roster_warnings: roster_warnings(roster, mcp_host),
    })
}

/// What clearing `account` did, then every account as it stands after it.
pub fn cleared_report(
    settings: &Settings,
    roster: &Roster,
    account: String,
    cleared: Cleared,
    mcp_host: Option<&str>,
) -> Result<ClearedReport, Unreadable> {
    Ok(ClearedReport {
        report: capacity_report(settings, roster, false, mcp_host)?,
        cleared: ClearedView { account, cleared },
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

/// Why `clear` changed nothing. report.rs words it.
#[derive(Debug, PartialEq)]
pub enum ClearError {
    NoAccount(NoAccount),
    /// The account's state couldn't be locked or saved.
    State(String),
}

impl Kinded for ClearError {
    fn kind(&self) -> &'static str {
        match self {
            ClearError::NoAccount(no_account) => no_account.kind(),
            ClearError::State(_) => "state",
        }
    }
}

/// Forgets every limit and used-up quota on `account`, one of the roster's.
/// State that can't be read is replaced.
pub fn clear(settings: &Settings, roster: &Roster, account: &str) -> Result<Cleared, ClearError> {
    // The name becomes a file name, so it has to be an account's.
    roster.find_account(account).map_err(ClearError::NoAccount)?;
    let alive = |id: &RunId| runs::is_going(settings, id);
    accounts::clear(settings, account, At::new(settings.now(), &alive)).map_err(ClearError::State)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{Forgot, UsedUp, Window};
    use crate::settings::test_settings;
    use crate::vars::{Env, NeededBy};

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
    fn a_route_that_needs_an_unset_variable_is_listed_as_unable_to_start() {
        let roster = Roster::from_test_toml(
            r#"
            [[catalog]]
            name = "reader"
            description = "A test agent"
            models = { claude = "example-model-30b" }

            [[catalog]]
            name = "writer"
            description = "A test agent"
            models = { claude = "example-model-70b" }

            [[catalog]]
            name = "editor"
            description = "A test agent"
            models = { claude = "example-model-9b" }

            [[account]]
            name = "home"
            harness = "claude"
            agents = ["reader", "writer", "editor"]

            [[account]]
            name = "work"
            harness = "claude"
            agents = ["reader"]
            args = ["--profile", "$WORK_PROFILE"]

            [fallbacks]
            writer = "reader"
        "#,
        );
        let dir = tempfile::tempdir().unwrap();
        let (unset, _) = test_settings(dir.path());
        let needs_profile = RouteState::UnsetVar {
            var: "WORK_PROFILE".into(),
            gap: VarGap::Unset,
        };

        let accounts = capacity(&unset, &roster, 0).unwrap();
        assert_eq!(accounts[1].agents[0].state, needs_profile);
        assert_eq!(accounts[1].state, AccountAvailability::EveryAgentUnsetVar);
        assert_eq!(accounts[0].state, AccountAvailability::Free);

        let listed = agents(&unset, &roster, 0).unwrap();
        let (reader, writer, editor) = (&listed[0], &listed[1], &listed[2]);
        assert_eq!(reader.routes[0].state, RouteState::Free);
        assert_eq!(reader.routes[1].state, needs_profile);
        assert!(!reader.free, "a run on reader plans its work route too, and is refused");
        assert!(!writer.free, "and so is a run on writer, whose fallback is reader");
        assert!(editor.free);

        let set = Settings {
            env: Env::from_pairs([("WORK_PROFILE", "day")]),
            ..test_settings(dir.path()).0
        };
        assert_eq!(capacity(&set, &roster, 0).unwrap()[1].agents[0].state, RouteState::Free);
        assert!(agents(&set, &roster, 0).unwrap().iter().all(|agent| agent.free));
    }

    #[test]
    fn a_route_that_needs_an_unset_variable_names_it_in_its_state() {
        let state = RouteState::UnsetVar {
            var: "WORK_PROFILE".into(),
            gap: VarGap::Unset,
        };
        assert_eq!(
            serde_json::to_value(state).unwrap(),
            serde_json::json!({"state": "unset_var", "var": "WORK_PROFILE"})
        );
    }

    /// reader on the lab account, then writer on the shop account, with
    /// writer as reader's fallback.
    fn reader_falling_back_to_writer() -> Roster {
        Roster::from_test_toml(
            r#"
            [[account]]
            name = "lab"
            harness = "claude"
            [[account.agent]]
            name = "reader"
            model = "example-model-30b"
            description = "A lab agent"

            [[account]]
            name = "shop"
            harness = "claude"
            [[account.agent]]
            name = "writer"
            model = "example-model-70b"
            description = "A shop agent"

            [fallbacks]
            reader = "writer"
        "#,
        )
    }

    #[test]
    fn an_agent_is_free_when_its_routes_are_all_limited_and_its_fallback_has_room() {
        let roster = reader_falling_back_to_writer();
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let limit = |account: &str| {
            accounts::update(&settings, account, |state| {
                state.record_limit(&Scope::Account, "out of usage", Some(9_000), 1_000);
            })
            .saved()
            .unwrap();
        };
        let reader = || agents(&settings, &roster, 2_000).unwrap().swap_remove(0);
        assert!(reader().free);

        limit("lab");
        let listed = reader();
        assert!(matches!(listed.routes[0].state, RouteState::Held(_)));
        assert!(listed.free, "a run on reader starts at once, on writer");

        limit("shop");
        assert!(!reader().free, "its fallback is limited too");
    }

    #[test]
    fn a_run_waits_out_a_full_route_however_its_fallback_stands() {
        let full = || RouteState::Full;
        let limited = || {
            RouteState::of(Availability::Limited(LimitInEffect {
                scope: Scope::Account,
                since: 1_000,
                cause: Cause::Message("out of usage".into()),
                lifts: Lifts::Until(9_000),
            }))
        };
        // An agent's own routes, then its fallback's one free route.
        let starts_now = |own: Vec<RouteState>| {
            let planned: Vec<RouteState> = own.iter().cloned().chain([RouteState::Free]).collect();
            let Ok(look) = worker::look_over::<_, Infallible>(own.len(), planned.len(), |route, _| {
                Ok(Some(planned[route].clone()).filter(|state| *state != RouteState::Free))
            });
            matches!(look, Look::Free)
        };
        assert!(starts_now(vec![limited(), limited()]));
        assert!(!starts_now(vec![limited(), full()]), "the run waits for the slot");
        assert!(!starts_now(vec![full()]));
    }

    #[test]
    fn a_listing_shows_a_quotas_use_to_four_places_and_never_as_used_up_with_room_left() {
        let roster = reader_falling_back_to_writer();
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let quota = |name: &str, remaining: f64| Quota {
            name: name.into(),
            window: Window::Unnamed,
            used: 1.0 - remaining,
            resets_at: Some(9_000),
            covers: accounts::Covers::All,
        };
        accounts::update(&settings, "lab", |state| {
            state.record_quotas(
                vec![
                    quota("most left", 0.93),
                    quota("a sliver left", 0.00004),
                    quota("none left", 0.0),
                ],
                1_000,
            )
        })
        .saved()
        .unwrap();
        let used = |quotas: &[Quota]| -> Vec<f64> { quotas.iter().map(|quota| quota.used).collect() };

        let lab = &capacity(&settings, &roster, 2_000).unwrap()[0];
        assert_eq!(used(&lab.quotas), [0.07, 0.9999, 1.0]);
        let reader = &agents(&settings, &roster, 2_000).unwrap()[0];
        assert_eq!(used(&reader.routes[0].quotas), [0.07, 0.9999, 1.0]);
    }

    #[test]
    fn a_limit_on_a_model_no_route_uses_is_listed_under_its_account() {
        let roster = Roster::from_test_toml(
            r#"
            [[account]]
            name = "lab"
            harness = "claude"
            [[account.agent]]
            name = "reader"
            model = "example-model-30b"
            description = "A lab agent"
        "#,
        );
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        accounts::update(&settings, "lab", |state| {
            state.record_limit(
                &Scope::Model("example-model-70b".into()),
                "out of usage",
                Some(9_000),
                1_000,
            );
            state.record_limit(
                &Scope::Model("example-model-30b".into()),
                "out of usage",
                Some(9_000),
                1_000,
            );
        })
        .saved()
        .unwrap();

        let lab = &capacity(&settings, &roster, 2_000).unwrap()[0];
        let other: Vec<&Scope> = lab.other_limits.iter().map(|held| &held.limit().model).collect();
        assert_eq!(
            other,
            [&Scope::Model("example-model-70b".into())],
            "reader's own limit is reader's to show"
        );
        assert_eq!(
            serde_json::to_value(lab).unwrap()["other_limits"],
            serde_json::json!([{"state": "limited",
                "limit": {"model": "example-model-70b", "since": 1_000, "message": "out of usage", "until": 9_000}}])
        );
        assert!(
            capacity(&settings, &roster, 9_000).unwrap()[0].other_limits.is_empty(),
            "a limit that has lifted holds nothing"
        );
    }

    /// A roster whose `lab` account, with a model server, comes after one
    /// without: `proxy` offers the catalog's reader second, and `local` offers
    /// an agent of its own first.
    fn served_roster() -> Roster {
        Roster::from_test_toml(
            r#"
            [benchmark_sources.mine]
            name = "My own runs"
            url = "https://example.com/evals"
            read = "2026-11-20"

            [[catalog]]
            name = "reader"
            description = "A test agent"
            best_for = "reading"
            benchmark = { source = "mine", intelligence = 55 }
            models = { claude = "example-model-70b" }

            [[served_model]]
            id = "example-model-30b"
            description = "Example Model 30B"
            best_for = "private work"
            benchmark = { source = "mine", intelligence = 30 }

            [[served_model]]
            id = "example-model-9b"
            description = "Example Model 9B"

            [[account]]
            name = "home"
            harness = "claude"
            agents = ["reader"]

            [[account]]
            name = "proxy"
            harness = "claude"
            agents = ["reader"]
            models_url = "http://localhost/v1/models"

            [[account]]
            name = "local"
            models_url = "http://localhost/v1/models"
            [[account.agent]]
            name = "lab"
            harness = "claude"
            model = "local"
            description = "The local model"
            best_for = "whatever is loaded"
            benchmark = { source = "mine", intelligence = 44 }
        "#,
        )
    }

    fn serving(settings: &Settings, account: &str, model: &str) {
        accounts::update(settings, account, |state| state.serving = vec![model.to_string()])
            .saved()
            .unwrap();
    }

    #[test]
    fn a_served_model_describes_an_agent_only_through_its_first_route() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = served_roster();
        serving(&settings, "proxy", "example-model-30b");
        serving(&settings, "local", "example-model-30b");
        let listed = agents(&settings, &roster, 0).unwrap();

        let reader = &listed[0];
        assert_eq!(reader.description, "A test agent");
        assert_eq!(reader.best_for.as_deref(), Some("reading"));
        assert_eq!(reader.benchmark.as_ref().unwrap().intelligence, 55.0);
        assert_eq!(
            reader.served_model, None,
            "the home account describes reader, and it serves nothing"
        );

        let lab = &listed[1];
        assert_eq!(lab.description, "Example Model 30B");
        assert_eq!(lab.served_model.as_deref(), Some("example-model-30b"));
    }

    #[test]
    fn a_served_models_entry_gives_best_for_and_benchmark_whole() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = served_roster();
        let lab = |settings: &Settings| agents(settings, &roster, 0).unwrap().remove(1);

        serving(&settings, "local", "example-model-30b");
        let full = lab(&settings);
        assert_eq!(full.best_for.as_deref(), Some("private work"));
        assert_eq!(full.benchmark.unwrap().intelligence, 30.0);

        serving(&settings, "local", "example-model-9b");
        let bare = lab(&settings);
        assert_eq!(bare.description, "Example Model 9B");
        assert_eq!(
            (bare.best_for, bare.benchmark),
            (None, None),
            "the roster's best-for and score are of another model"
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
                ("work", Some(2), vec![("reader", "example-model-30b")]),
                (
                    "home",
                    None,
                    vec![("reader", "example-model-70b"), ("writer", "example-model-9b")]
                ),
                ("idle", Some(1), vec![]),
            ],
            "in the order runs try them"
        );
        assert_eq!(
            accounts[2].state,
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
            state(&[limited("neon"), limited("helium")]),
            AccountAvailability::EveryModelLimited
        );
        assert_eq!(
            state(&[limited("neon"), agent("helium", Availability::Free)]),
            AccountAvailability::Free,
            "a run on helium would start"
        );
        assert_eq!(
            state(&[limited("neon"), agent("helium", Availability::Full)]),
            AccountAvailability::Full,
            "helium waits for a slot, not a limit"
        );
        assert_eq!(state(&[]), AccountAvailability::NoAgents);
    }

    #[test]
    fn an_account_is_judged_by_the_agents_whose_variables_are_set() {
        let unset = |name: &str| AgentCapacity {
            name: name.into(),
            model: "$MODEL".into(),
            state: RouteState::UnsetVar {
                var: "MODEL".into(),
                gap: VarGap::Unset,
            },
        };
        let state = |agents: &[AgentCapacity]| AccountAvailability::of(None, agents);
        assert_eq!(state(&[unset("neon")]), AccountAvailability::EveryAgentUnsetVar);
        assert_eq!(
            state(&[unset("neon"), limited("helium")]),
            AccountAvailability::EveryModelLimited,
            "neon waits for no slot, so the account isn't full"
        );
        assert_eq!(
            state(&[unset("neon"), agent("helium", Availability::Free)]),
            AccountAvailability::Free
        );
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
    fn a_refresh_an_unset_variable_stops_says_what_it_didnt_read() {
        let failure = RefreshFailure {
            account: "agy".into(),
            what: Refreshed::Usage,
            error: RefreshError::Unset(UnsetVar {
                name: "AGY_HOME".into(),
                needed_by: NeededBy::Account("agy".into()),
                gap: VarGap::Unset,
            }),
        };
        assert_eq!(
            failure.to_string(),
            "couldn't read the agy account's usage: the agy account needs $AGY_HOME, which isn't set"
        );
        assert_eq!(
            failure.message_for(Some("Codex")),
            "couldn't read the agy account's usage: the agy account needs $AGY_HOME, which isn't set in the \
             environment Codex gave brigade's MCP server, so write the value into the roster"
        );
    }

    #[test]
    fn clear_takes_only_an_account_of_the_roster() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::built_in();
        let no_such = |account: &str| {
            Err(ClearError::NoAccount(NoAccount::Unknown {
                name: account.into(),
                known: vec!["claude".into(), "codex".into(), "agy".into()],
            }))
        };
        assert_eq!(clear(&settings, &roster, "../elsewhere"), no_such("../elsewhere"));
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
        assert_eq!(clear(&settings, &roster, "retired"), no_such("retired"));

        accounts::update(&settings, "agy", |state| {
            state.record_limit(&Scope::Account, "out of usage", Some(9_000), 1_000);
        })
        .saved()
        .unwrap();
        assert_eq!(
            clear(&settings, &roster, "agy"),
            Ok(Cleared::Forgot(Forgot {
                limits: 1,
                ..Forgot::default()
            }))
        );
    }
}
