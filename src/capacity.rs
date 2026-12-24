//! What each account and agent can take right now, for the orchestrators that
//! choose between them, and the two ways to bring that up to date: reading the
//! accounts' quotas and clearing an account's limits. It returns facts;
//! `views/capacity.rs` says them.

use crate::accounts::{
    self, AccountState, At, Availability, ChangeError, Cleared, LimitInEffect, Quota, Scope, Unreadable, Usage,
};
use crate::roster::{Account, Agent, Benchmark, NoAccount, Origin, Roster, Route, Routes};
use crate::run_id::RunId;
use crate::runs::{self, State};
use crate::settings::Settings;
use crate::usage::{self, ReadError};
use crate::vars::VarGap;
use crate::worker::{self, Holds, Look};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

/// Whether a run on a route would start now, and if not, what holds it back.
#[derive(Clone, Debug, PartialEq)]
pub enum RouteState {
    Free,
    /// Its account is running as many runs as it takes.
    Full,
    /// Its model, env or args need the variable `var`, which isn't set, so
    /// `run` refuses it whatever its account has room for.
    UnsetVar {
        var: String,
        gap: VarGap,
    },
    /// A limit on the route's model or on its whole account.
    Limited(LimitInEffect),
}

impl RouteState {
    fn of(availability: Availability) -> RouteState {
        match availability {
            Availability::Free => RouteState::Free,
            Availability::Full { .. } => RouteState::Full,
            Availability::Limited(limit) => RouteState::Limited(limit),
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
#[derive(Clone, Debug, PartialEq)]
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
    /// `enabled = false` in `origin` turned it off while runs were going or
    /// waiting on it, so it's listed until they end.
    TurnedOff {
        origin: Origin,
    },
    /// A limit on the whole account.
    Limited(LimitInEffect),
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
            Some(limit) => AccountAvailability::Limited(limit),
            None if agents.is_empty() => AccountAvailability::NoAgents,
            None if set.is_empty() => AccountAvailability::EveryAgentUnsetVar,
            None if set.iter().all(|state| matches!(state, RouteState::Limited(_))) => {
                AccountAvailability::EveryModelLimited
            }
            None if set.contains(&&RouteState::Free) => AccountAvailability::Free,
            None => AccountAvailability::Full,
        }
    }
}

#[derive(Debug)]
pub struct AccountCapacity {
    pub account: String,
    pub agents: Vec<AgentCapacity>,
    pub max_runs: Option<u32>,
    pub running: usize,
    pub waiting: usize,
    pub state: AccountAvailability,
    /// The limits on models none of its routes use, which a run reaches by
    /// choosing its own model.
    pub other_limits: Vec<LimitInEffect>,
    pub usage: Option<Usage>,
    /// The quotas the harness reported when last asked, by `refresh`.
    pub quotas: Vec<Quota>,
    pub quotas_read_at: Option<u64>,
    /// The models the account's server said it had loaded, when last asked.
    pub serving: Vec<String>,
}

/// An agent as one account offers it.
#[derive(Debug)]
pub struct AgentCapacity {
    pub name: String,
    pub model: String,
    /// The limit holding it back may be on the whole account.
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
            quotas: state.current_quotas(now),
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
#[derive(Debug)]
pub struct ListedAgent<'a> {
    pub name: &'a str,
    /// What it is, as the roster writes it, or as the served model's entry
    /// does.
    pub description: &'a str,
    pub best_for: Option<&'a str>,
    pub benchmark: Option<&'a Benchmark>,
    /// The model the server of its first route's account reports serving,
    /// when the roster knows that model, which then gives the best-for and
    /// benchmark, and the description when its entry has one.
    pub served_model: Option<&'a str>,
    pub fallback: Option<&'a str>,
    /// Whether a run that names only the agent would start now: on one of
    /// its routes, or on one of its fallback's once its own are all limited.
    pub free: bool,
    pub routes: Routes<ListedRoute<'a>>,
}

#[derive(Debug)]
pub struct ListedRoute<'a> {
    pub route: &'a Route,
    pub account: &'a Account,
    /// The route's model as `Route::listed_model` names it.
    pub model: String,
    /// The limit holding it back may be on the whole account.
    pub state: RouteState,
    /// The runs going on its account.
    pub running: usize,
    /// The account's quotas covering the route's model, as last read.
    pub quotas: Vec<Quota>,
    pub quotas_read_at: Option<u64>,
    /// The models the account's server said it had loaded, when last asked.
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
pub fn agents<'a>(settings: &Settings, roster: &'a Roster, now: u64) -> Result<Vec<ListedAgent<'a>>, Unreadable> {
    let running = runs::running(settings);
    // Agents come in the order of their first routes, as the roster has them.
    let mut listed: Vec<(&Agent, Routes<ListedRoute>)> = Vec::new();
    for account in roster.accounts() {
        let state = accounts::load(settings, &account.name)?;
        for (agent, on_account) in roster.offered_on(&account.name) {
            let route = route(settings, on_account, account, &state, &running, now);
            match listed.iter_mut().find(|(other, _)| other.name == agent.name) {
                Some((_, routes)) => routes.rest.push(route),
                None => listed.push((agent, Routes::only(route))),
            }
        }
    }
    let needs_unset_var: BTreeSet<&str> = listed
        .iter()
        .filter(|(_, routes)| routes.iter().any(|route| route.state.is_unset_var()))
        .map(|(agent, _)| agent.name.as_str())
        .collect();
    // A run that names only the agent looks at the agent's routes and then
    // its fallback's, by the rule its worker looks by.
    let mut starts_now: BTreeSet<&str> = BTreeSet::new();
    for (agent, own) in &listed {
        let fallback = agent
            .fallback
            .as_deref()
            .and_then(|name| listed.iter().find(|(other, _)| other.name == name))
            .map(|(_, routes)| routes);
        let mut planned: Vec<&RouteState> = own.iter().map(|route| &route.state).collect();
        let own_routes = planned.len();
        planned.extend(fallback.into_iter().flat_map(Routes::iter).map(|route| &route.state));
        let Ok(look) = worker::look_over::<_, Infallible>(own_routes, planned.len(), |route, _| {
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
    let agents = listed
        .into_iter()
        .map(|(agent, routes)| {
            // The agent is described by the account of its first route, so
            // only what that account serves can describe it instead. A server
            // listing several models may list every one it can load, so the
            // list doesn't say which one runs.
            let served = match routes.first.serving.as_slice() {
                [id] => roster.served_model(id),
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
            ListedAgent {
                name: &agent.name,
                description,
                best_for: best_for.as_deref(),
                benchmark: benchmark.as_ref(),
                served_model: served.map(|m| m.id.as_str()),
                fallback: agent.fallback.as_deref(),
                free: !refused && starts_now.contains(agent.name.as_str()),
                routes,
            }
        })
        .collect();
    Ok(agents)
}

fn route<'a>(
    settings: &Settings,
    route: &'a Route,
    account: &'a Account,
    state: &AccountState,
    running: &BTreeMap<String, usize>,
    now: u64,
) -> ListedRoute<'a> {
    let running = running.get(&account.name).copied().unwrap_or(0);
    let (model, route_state) = listed(settings, route, state, running, account.max_runs, now);
    let meant = route.limit_model(&settings.env).ok();
    let quotas: Vec<Quota> = state
        .current_quotas(now)
        .into_iter()
        .filter(|q| meant.as_deref().map_or(q.covers.is_all(), |m| q.covers.includes(m)))
        .collect();
    ListedRoute {
        route,
        account,
        model,
        state: route_state,
        running,
        quotas_read_at: state
            .quotas
            .as_ref()
            .map(|reading| reading.read_at)
            .filter(|_| !quotas.is_empty()),
        quotas,
        serving: state.serving.clone(),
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

/// What a refresh reads from an account.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Refreshed {
    Usage,
    ServedModels,
}

#[derive(Debug)]
pub enum RefreshError {
    Unread(ReadError),
    /// It was read, but didn't reach the account's state.
    Unrecorded(ChangeError),
}

/// Reads every account's quotas from its harness, and the models each model
/// server lists, all at once since each read takes a few seconds, and records
/// them. Returns what it couldn't read or record.
pub fn refresh(settings: &Settings, roster: &Roster, now: u64) -> Vec<RefreshFailure> {
    let (served, quotas) = std::thread::scope(|scope| {
        let served: Vec<_> = roster
            .accounts()
            .iter()
            .map(|account| {
                scope.spawn(move || {
                    let url = account.models_url.as_deref()?;
                    Some((account, usage::served_models(&account.name, url, &settings.env)))
                })
            })
            .collect();
        let quotas: Vec<_> = roster
            .accounts()
            .iter()
            .map(|account| scope.spawn(move || Some((account, usage::read(settings, roster, account, now)?))))
            .collect();
        (
            served
                .into_iter()
                .filter_map(|read| read.join().ok()?)
                .collect::<Vec<_>>(),
            quotas
                .into_iter()
                .filter_map(|read| read.join().ok()?)
                .collect::<Vec<_>>(),
        )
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
        let recorded = record(&account.name, &|state| state.serving = models.clone());
        if let Err(error) = result.map_err(RefreshError::Unread).and(recorded) {
            failures.push(RefreshFailure {
                account: account.name.clone(),
                what: Refreshed::ServedModels,
                error,
            });
        }
    }
    for (account, result) in quotas {
        let recorded = result
            .map_err(RefreshError::Unread)
            .and_then(|quotas| record(&account.name, &|state| state.record_quotas(quotas.clone(), now)));
        if let Err(error) = recorded {
            failures.push(RefreshFailure {
                account: account.name.clone(),
                what: Refreshed::Usage,
                error,
            });
        }
    }
    failures
}

/// Why `clear` changed nothing.
#[derive(Debug, PartialEq)]
pub enum ClearError {
    NoAccount(NoAccount),
    /// The account's state couldn't be locked or saved.
    State(String),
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
    use crate::accounts::{Cause, Forgot, Lifts};
    use crate::fixtures::settings;
    use crate::vars::Env;

    #[test]
    fn a_route_whose_model_variable_is_unset_is_listed_under_its_template() {
        let roster = Roster::from_toml(
            r#"
            [[account]]
            name = "lab"
            harness = "claude"
            [[account.agent]]
            name = "reader"
            model = "example-$MODEL"
            description = "A lab agent"
        "#,
            None,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (unset, _) = settings(dir.path());
        assert_eq!(
            capacity(&unset, &roster, 0).unwrap()[0].agents[0].model,
            "example-$MODEL"
        );
        assert_eq!(
            agents(&unset, &roster, 0).unwrap()[0].routes.first.model,
            "example-$MODEL"
        );

        let (mut set, _) = settings(dir.path());
        set.env = Env::from_pairs([("MODEL", "model-30b")]);
        assert_eq!(
            capacity(&set, &roster, 0).unwrap()[0].agents[0].model,
            "example-model-30b"
        );
        assert_eq!(
            agents(&set, &roster, 0).unwrap()[0].routes.first.model,
            "example-model-30b"
        );
    }

    #[test]
    fn agents_come_in_roster_order_and_an_accounts_in_the_order_it_offers_them() {
        let roster = Roster::from_toml(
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
            agents = ["reader", "writer"]

            [[account]]
            name = "work"
            harness = "claude"
            agents = ["editor", "writer", "reader"]
        "#,
            None,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());

        let listed: Vec<(&str, Vec<&str>)> = agents(&settings, &roster, 0)
            .unwrap()
            .iter()
            .map(|agent| {
                let accounts = agent.routes.iter().map(|route| route.account.name.as_str());
                (agent.name, accounts.collect())
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("reader", vec!["home", "work"]),
                ("writer", vec!["home", "work"]),
                ("editor", vec!["work"]),
            ]
        );
        assert_eq!(roster.names(), ["reader", "writer", "editor"]);

        let accounts = capacity(&settings, &roster, 0).unwrap();
        let on_work: Vec<&str> = accounts[1].agents.iter().map(|agent| agent.name.as_str()).collect();
        assert_eq!(on_work, ["editor", "writer", "reader"]);
    }

    #[test]
    fn a_route_that_needs_an_unset_variable_is_listed_as_unable_to_start() {
        let roster = Roster::from_toml(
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
            None,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (unset, _) = settings(dir.path());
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
        assert_eq!(reader.routes.first.state, RouteState::Free);
        assert_eq!(reader.routes.rest[0].state, needs_profile);
        assert!(!reader.free, "a run on reader plans its work route too, and is refused");
        assert!(!writer.free, "and so is a run on writer, whose fallback is reader");
        assert!(editor.free);

        let (mut set, _) = settings(dir.path());
        set.env = Env::from_pairs([("WORK_PROFILE", "day")]);
        assert_eq!(capacity(&set, &roster, 0).unwrap()[1].agents[0].state, RouteState::Free);
        assert!(agents(&set, &roster, 0).unwrap().iter().all(|agent| agent.free));
    }

    /// reader on the lab account, then writer on the shop account, with
    /// writer as reader's fallback.
    fn reader_falling_back_to_writer() -> Roster {
        Roster::from_toml(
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
            None,
        )
        .unwrap()
    }

    #[test]
    fn an_agent_is_free_when_its_routes_are_all_limited_and_its_fallback_has_room() {
        let roster = reader_falling_back_to_writer();
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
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
        assert!(matches!(listed.routes.first.state, RouteState::Limited(_)));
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
    fn a_limit_on_a_model_no_route_uses_is_listed_under_its_account() {
        let roster = Roster::from_toml(
            r#"
            [[account]]
            name = "lab"
            harness = "claude"
            [[account.agent]]
            name = "reader"
            model = "example-model-30b"
            description = "A lab agent"
        "#,
            None,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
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
        let other: Vec<&Scope> = lab.other_limits.iter().map(|limit| &limit.scope).collect();
        assert_eq!(
            other,
            [&Scope::Model("example-model-70b".into())],
            "reader's own limit is reader's to show"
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
        Roster::from_toml(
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
            None,
        )
        .unwrap()
    }

    fn serving(settings: &Settings, account: &str, model: &str) {
        accounts::update(settings, account, |state| state.serving = vec![model.to_string()])
            .saved()
            .unwrap();
    }

    #[test]
    fn a_served_model_describes_an_agent_only_through_its_first_route() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = served_roster();
        serving(&settings, "proxy", "example-model-30b");
        serving(&settings, "local", "example-model-30b");
        let listed = agents(&settings, &roster, 0).unwrap();

        let reader = &listed[0];
        assert_eq!(reader.description, "A test agent");
        assert_eq!(reader.best_for, Some("reading"));
        assert_eq!(reader.benchmark.unwrap().intelligence, 55.0);
        assert_eq!(
            reader.served_model, None,
            "the home account describes reader, and it serves nothing"
        );

        let lab = &listed[1];
        assert_eq!(lab.description, "Example Model 30B");
        assert_eq!(lab.served_model, Some("example-model-30b"));
    }

    #[test]
    fn a_served_models_entry_gives_best_for_and_benchmark_whole() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = served_roster();
        let lab = |settings: &Settings| agents(settings, &roster, 0).unwrap().remove(1);

        serving(&settings, "local", "example-model-30b");
        let full = lab(&settings);
        assert_eq!(full.best_for, Some("private work"));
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
        let roster = Roster::from_toml(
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
            None,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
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
            state(&[limited("neon"), agent("helium", Availability::Full { max_runs: 1 })]),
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
            AccountAvailability::Limited(on_account),
            "not every model limited, which is for limits on each model alone"
        );
    }

    #[test]
    fn clear_takes_only_an_account_of_the_roster() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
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
