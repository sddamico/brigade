//! What each account and agent can take right now, for the orchestrators that
//! choose between them: decided from the roster, each account's state and the
//! runs on it, which the backend reads. It gives facts; the frontends say them.

use crate::class::Class;
use crate::limits::{AccountState, At, Availability, LimitInEffect, Quota, Scope, Usage};
use crate::names::{AccountName, AgentName};
use crate::plan::{self, Unset};
use crate::prelude::*;
use crate::roster::{Account, Agent, Benchmark, Origin, Roster, Route, Routes};
use crate::routing::{Holds, Look, look_over};
use crate::vars::{Env, VarGap};
use alloc::collections::{BTreeMap, BTreeSet};
use core::convert::Infallible;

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
    route: &Route,
    env: &Env,
    state: &AccountState,
    running: usize,
    max_runs: Option<u32>,
    at: At<'_>,
) -> (String, RouteState) {
    let model = route.listed_model(env);
    let route_state = match route.resolve(env).and_then(|_| route.limit_model(env)) {
        Err(unset) => RouteState::UnsetVar {
            var: unset.name,
            gap: unset.gap,
        },
        Ok(meant) => RouteState::of(state.availability(&meant, None, &|| running, max_runs, at)),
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
    pub account: AccountName,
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
    pub name: AgentName,
    pub model: String,
    /// The limit holding it back may be on the whole account.
    pub state: RouteState,
}

/// An account that `accounts` lists, with the runs on it.
#[derive(Debug)]
pub struct AccountRuns<'a> {
    pub name: &'a AccountName,
    max_runs: Option<u32>,
    /// The file that turned it off, if one did.
    turned_off: Option<&'a Origin>,
    running: usize,
    waiting: usize,
}

/// Every account of the roster, in the order runs try them, then those it
/// turned off that runs are still going or waiting on, given how many are on
/// each account.
pub fn accounts<'a>(
    roster: &'a Roster,
    running: &'a BTreeMap<AccountName, usize>,
    waiting: &'a BTreeMap<AccountName, usize>,
) -> impl Iterator<Item = AccountRuns<'a>> {
    let runs_on = |name: &'a AccountName, max_runs: Option<u32>, turned_off: Option<&'a Origin>| AccountRuns {
        name,
        max_runs,
        turned_off,
        running: running.get(name).copied().unwrap_or(0),
        waiting: waiting.get(name).copied().unwrap_or(0),
    };
    let turned_off = roster.turned_off_accounts().filter_map(|turn_off| {
        let account = turn_off.account.as_str();
        let (name, _) = running
            .get_key_value(account)
            .or_else(|| waiting.get_key_value(account))?;
        Some((name, &turn_off.origin))
    });
    roster
        .accounts()
        .iter()
        .map(move |account| runs_on(&account.name, account.max_runs, None))
        .chain(turned_off.map(move |(name, origin)| runs_on(name, None, Some(origin))))
}

impl AccountRuns<'_> {
    /// What the account, whose state is `state`, can take at `at`.
    pub fn capacity(self, roster: &Roster, env: &Env, state: AccountState, at: At<'_>) -> AccountCapacity {
        let AccountRuns {
            name,
            max_runs,
            turned_off,
            running,
            waiting,
        } = self;
        let routes = roster.routes_on(name);
        let agents: Vec<AgentCapacity> = routes
            .iter()
            .map(|route| {
                let (model, route_state) = listed(route, env, &state, running, max_runs, at);
                AgentCapacity {
                    name: route.agent.clone(),
                    model,
                    state: route_state,
                }
            })
            .collect();
        let routed: Vec<String> = routes.iter().filter_map(|route| route.limit_model(env).ok()).collect();
        let routed: Vec<&str> = routed.iter().map(String::as_str).collect();
        let other_limits = state
            .in_effect(&routed, at)
            .into_iter()
            .filter(|limit| matches!(&limit.scope, Scope::Model(model) if !routed.contains(&model.as_str())))
            .collect();
        AccountCapacity {
            state: match turned_off {
                Some(origin) => AccountAvailability::TurnedOff { origin: origin.clone() },
                None => AccountAvailability::of(state.account_limit(at), &agents),
            },
            other_limits,
            account: name.clone(),
            agents,
            max_runs,
            running,
            waiting,
            quotas: state.current_quotas(at.now),
            quotas_read_at: state.quotas.as_ref().map(|reading| reading.read_at),
            usage: state.current_usage(at.now),
            serving: state.serving,
        }
    }
}

/// An agent as an orchestrator picks it: what it's good for, and whether each
/// of its routes would take a run now.
#[derive(Debug)]
pub struct ListedAgent<'a> {
    pub name: &'a AgentName,
    /// What it is, as the roster writes it, or as the served model's entry
    /// does.
    pub description: &'a str,
    pub best_for: Option<&'a str>,
    pub class: Option<Class>,
    pub benchmark: Option<&'a Benchmark>,
    /// The model the server of its first route's account reports serving,
    /// when the roster knows that model, which then gives the best-for and
    /// benchmark, and the description when its entry has one.
    pub served_model: Option<&'a str>,
    pub fallback: Option<&'a AgentName>,
    /// Whether a run that names only the agent would start now: on one of
    /// its routes, or on one of its fallback's once its own are all limited.
    pub free: bool,
    /// Why such a run is refused, whatever its routes have room for.
    pub refused: Option<Box<Unset>>,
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

/// The agents `account` offers, in its order, each with its route there, given
/// the account's state and how many runs are going on it.
pub fn offers<'a>(
    roster: &'a Roster,
    env: &Env,
    account: &'a Account,
    state: &AccountState,
    running: usize,
    at: At<'_>,
) -> Vec<(&'a Agent, ListedRoute<'a>)> {
    roster
        .offered_on(&account.name)
        .map(|(agent, on_account)| (agent, route(on_account, env, account, state, running, at)))
        .collect()
}

/// Every agent, in roster order, with its routes in account order. `offers` is
/// what each account of the roster offers, in that order.
pub fn agents<'a>(
    roster: &'a Roster,
    env: &Env,
    offers: impl IntoIterator<Item = (&'a Agent, ListedRoute<'a>)>,
) -> Vec<ListedAgent<'a>> {
    // Agents come in the order of their first routes, as the roster has them.
    let mut listed: Vec<(&Agent, Routes<ListedRoute>)> = Vec::new();
    for (agent, route) in offers {
        match listed.iter_mut().find(|(other, _)| other.name == agent.name) {
            Some((_, routes)) => routes.rest.push(route),
            None => listed.push((agent, Routes::only(route))),
        }
    }
    let mut starting: BTreeSet<&AgentName> = BTreeSet::new();
    for (agent, own) in &listed {
        let fallback = agent
            .fallback
            .as_ref()
            .and_then(|name| listed.iter().find(|(other, _)| other.name == *name))
            .map(|(_, routes)| routes);
        if starts_now(states(own), fallback.into_iter().flat_map(states)) {
            starting.insert(&agent.name);
        }
    }
    listed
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
            let refused = plan::bare(roster, agent, env).err();
            ListedAgent {
                name: &agent.name,
                description,
                best_for: best_for.as_deref(),
                class: agent.class,
                benchmark: benchmark.as_ref(),
                served_model: served.map(|m| m.id.as_str()),
                fallback: agent.fallback.as_ref(),
                free: refused.is_none() && starting.contains(&agent.name),
                refused,
                routes,
            }
        })
        .collect()
}

fn states<'r>(routes: &'r Routes<ListedRoute<'_>>) -> impl Iterator<Item = &'r RouteState> {
    routes.iter().map(|route| &route.state)
}

/// Whether a run that names only an agent would start now, given how the
/// agent's routes stand and then its fallback's. It looks at them by the rule
/// its worker looks by.
fn starts_now<'r>(own: impl Iterator<Item = &'r RouteState>, fallback: impl Iterator<Item = &'r RouteState>) -> bool {
    let mut planned: Vec<&RouteState> = own.collect();
    let own_routes = planned.len();
    planned.extend(fallback);
    let Ok(look) = look_over::<_, Infallible>(own_routes, planned.len(), |route, _| {
        Ok(planned
            .get(route)
            .copied()
            .filter(|state| **state != RouteState::Free)
            .cloned())
    });
    matches!(look, Look::Free(_))
}

fn route<'a>(
    route: &'a Route,
    env: &Env,
    account: &'a Account,
    state: &AccountState,
    running: usize,
    at: At<'_>,
) -> ListedRoute<'a> {
    let (model, route_state) = listed(route, env, state, running, account.max_runs, at);
    let meant = route.limit_model(env).ok();
    let quotas: Vec<Quota> = state
        .current_quotas(at.now)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::{Cause, Covers, Lifts, Limit, QuotaReading, Reset, Window};
    use crate::names::named;
    use crate::roster::entries::{AccountEntry, OwnAgent, RosterFile, ServedModelEntry};
    use crate::run_id::RunId;

    /// An account in Claude Code that offers `agents`, each a name and its
    /// model.
    fn account(name: &str, agents: &[(&str, &str)]) -> AccountEntry {
        let agent = |&(name, model): &(&str, &str)| OwnAgent {
            name: name.into(),
            harness: None,
            model: model.into(),
            effort: None,
            efforts: None,
            description: "A test agent".into(),
            best_for: None,
            class: None,
            benchmark: None,
            env: BTreeMap::new(),
            args: Vec::new(),
        };
        AccountEntry {
            name: name.into(),
            enabled: true,
            disabled_agents: Vec::new(),
            harness: Some("claude".into()),
            agents: Vec::new(),
            agent: agents.iter().map(agent).collect(),
            max_runs: None,
            models_url: None,
            env: BTreeMap::new(),
            args: Vec::new(),
        }
    }

    fn roster(account: Vec<AccountEntry>) -> Roster {
        Roster::build(file(account), None).unwrap()
    }

    fn file(account: Vec<AccountEntry>) -> RosterFile {
        RosterFile {
            benchmark_sources: BTreeMap::new(),
            catalog: Vec::new(),
            served_model: Vec::new(),
            account,
            harness: Vec::new(),
            fallbacks: BTreeMap::new(),
        }
    }

    fn on(accounts: &[(&str, usize)]) -> BTreeMap<AccountName, usize> {
        accounts.iter().map(|&(account, runs)| (named(account), runs)).collect()
    }

    fn uncalled(run: &RunId) -> bool {
        panic!("asked whether {run} is going")
    }

    /// What the roster's one account can take at 2,000, with `state` and
    /// `running` runs.
    fn capacity_of(roster: &Roster, state: AccountState, running: usize) -> AccountCapacity {
        let (running, waiting) = (on(&[("lab", running)]), on(&[]));
        let lab = accounts(roster, &running, &waiting).next().unwrap();
        lab.capacity(roster, &Env::default(), state, At::new(2_000, &uncalled))
    }

    #[test]
    fn an_account_turned_off_is_listed_only_while_runs_are_on_it() {
        let off = |name| AccountEntry {
            enabled: false,
            ..account(name, &[])
        };
        let roster = roster(vec![off("retired"), account("lab", &[]), off("moved"), off("quiet")]);
        let (running, waiting) = (on(&[("retired", 2)]), on(&[("moved", 1), ("lab", 3), ("gone", 1)]));
        let listed: Vec<_> = accounts(&roster, &running, &waiting)
            .map(|runs| {
                let account = runs.capacity(&roster, &Env::default(), AccountState::default(), At::new(0, &uncalled));
                (account.account, account.running, account.waiting, account.state)
            })
            .collect();
        let turned_off = || AccountAvailability::TurnedOff {
            origin: Origin::BuiltIn,
        };
        assert_eq!(
            listed,
            [
                (named("lab"), 0, 3, AccountAvailability::NoAgents),
                (named("retired"), 2, 0, turned_off()),
                (named("moved"), 0, 1, turned_off()),
            ],
            "after the roster's own, and never one the roster doesn't know"
        );
    }

    #[test]
    fn an_account_is_full_once_it_runs_as_many_as_it_takes() {
        let capped = roster(vec![AccountEntry {
            max_runs: Some(2),
            ..account("lab", &[("reader", "example-model-30b")])
        }]);
        let states = |roster: &Roster, running| {
            let lab = capacity_of(roster, AccountState::default(), running);
            (lab.agents[0].state.clone(), lab.state)
        };
        assert_eq!(states(&capped, 1), (RouteState::Free, AccountAvailability::Free));
        assert_eq!(states(&capped, 2), (RouteState::Full, AccountAvailability::Full));
        let uncapped = roster(vec![account("lab", &[("reader", "example-model-30b")])]);
        assert_eq!(states(&uncapped, 9), (RouteState::Free, AccountAvailability::Free));
    }

    #[test]
    fn a_listing_asks_whether_a_probe_is_going_only_once_its_backoff_ran_out() {
        let roster = roster(vec![account("lab", &[("reader", "example-model-30b")])]);
        let probe = RunId::parse("reader-000001").unwrap();
        let probed = |retry_at| AccountState {
            limit: Some(Limit {
                since: 1_000,
                last_hit: 1_000,
                message: "out of usage".into(),
                reset: Reset::Backoff {
                    retry_at,
                    secs: 1_800,
                    probe: Some(probe.clone()),
                },
            }),
            ..AccountState::default()
        };
        // `capacity_of` fails if it's asked.
        assert!(matches!(
            capacity_of(&roster, probed(2_001), 0).state,
            AccountAvailability::Limited(LimitInEffect {
                lifts: Lifts::RetryAt(2_001),
                ..
            })
        ));

        let at = |alive: &dyn Fn(&RunId) -> bool| {
            let lab = &roster.accounts()[0];
            let (_, route) = offers(&roster, &Env::default(), lab, &probed(2_000), 0, At::new(2_000, alive)).remove(0);
            route.state
        };
        assert_eq!(at(&|_| false), RouteState::Free);
        assert!(matches!(
            at(&|run| *run == probe),
            RouteState::Limited(LimitInEffect { lifts: Lifts::Probe(run), .. }) if run == probe
        ));
    }

    #[test]
    fn a_route_shows_the_quotas_on_its_model_and_when_they_were_read() {
        let roster = roster(vec![account(
            "lab",
            &[
                ("reader", "example-model-30b"),
                ("writer", "example-model-70b"),
                ("editor", "$MODEL"),
            ],
        )]);
        let quota = |name: &str, covers, resets_at| Quota {
            name: name.into(),
            window: Window::Unnamed,
            used: 0.5,
            resets_at: Some(resets_at),
            covers,
        };
        let small = || Covers::Models(vec!["Example Model 30B".into()]);
        let shown = |quotas: Vec<Quota>| -> Vec<(Vec<String>, Option<u64>)> {
            let state = AccountState {
                quotas: Some(QuotaReading { read_at: 1_500, quotas }),
                ..AccountState::default()
            };
            let lab = &roster.accounts()[0];
            offers(&roster, &Env::default(), lab, &state, 0, At::new(2_000, &uncalled))
                .into_iter()
                .map(|(_, route)| {
                    let names = route.quotas.into_iter().map(|quota| quota.name).collect();
                    (names, route.quotas_read_at)
                })
                .collect()
        };
        assert_eq!(
            shown(vec![
                quota("weekly", Covers::All, 9_000),
                quota("small", small(), 9_000)
            ]),
            [
                (vec!["weekly".into(), "small".into()], Some(1_500)),
                (vec!["weekly".into()], Some(1_500)),
                (vec!["weekly".into()], Some(1_500)),
            ],
            "a model no variable gives yet is covered only by what covers them all"
        );
        assert_eq!(
            shown(vec![
                quota("small", small(), 9_000),
                quota("weekly", Covers::All, 2_000)
            ]),
            [
                (vec!["small".into()], Some(1_500)),
                (Vec::new(), None),
                (Vec::new(), None),
            ],
            "a quota that has reset says nothing about now"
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
            name: named(name),
            model: format!("example-{name}"),
            state: RouteState::of(availability),
        }
    }

    fn limited(name: &str) -> AgentCapacity {
        let on_model = limit_on(Scope::Model(format!("example-{name}")), Lifts::Until(9_000));
        agent(name, Availability::Limited(on_model))
    }

    /// Every agent of `roster` at 2,000, each account's state as `state_of`
    /// gives it.
    fn agents_of<'a>(roster: &'a Roster, env: &Env, state_of: &dyn Fn(&str) -> AccountState) -> Vec<ListedAgent<'a>> {
        let at = At::new(2_000, &uncalled);
        let offered = roster
            .accounts()
            .iter()
            .flat_map(|account| offers(roster, env, account, &state_of(account.name.as_str()), 0, at));
        agents(roster, env, offered)
    }

    #[test]
    fn an_agent_is_free_by_its_fallback_unless_a_run_of_it_is_refused() {
        let roster = Roster::build(
            RosterFile {
                fallbacks: BTreeMap::from([("reader".into(), "writer".into())]),
                ..file(vec![
                    account("lab", &[("reader", "example-model-30b")]),
                    account("shop", &[("writer", "$MODEL")]),
                ])
            },
            None,
        )
        .unwrap();
        let limited_on = |limited: &'static [&str]| {
            move |account: &str| {
                let mut state = AccountState::default();
                if limited.contains(&account) {
                    state.record_limit(&Scope::Account, "out of usage", Some(9_000), 1_000);
                }
                state
            }
        };
        let reader = |env: &Env, limited| {
            let reader = agents_of(&roster, env, &limited_on(limited)).remove(0);
            (reader.free, reader.refused.map(|unset| unset.var.name))
        };
        let set = Env::from_pairs([("MODEL", "example-model-70b")]);
        assert_eq!(reader(&set, &["lab"]), (true, None), "a run starts on writer");
        assert_eq!(reader(&set, &["lab", "shop"]), (false, None));
        assert_eq!(
            reader(&Env::default(), &[]),
            (false, Some("MODEL".into())),
            "a run plans writer's route too, however free reader's own is"
        );
    }

    #[test]
    fn a_served_model_describes_an_agent_only_when_its_the_one_listed_and_known() {
        let roster = Roster::build(
            RosterFile {
                served_model: vec![ServedModelEntry {
                    id: "example-model-30b".into(),
                    description: None,
                    best_for: Some("private work".into()),
                    benchmark: None,
                }],
                ..file(vec![account("lab", &[("reader", "local")])])
            },
            None,
        )
        .unwrap();
        let described = |serving: &[&str]| {
            let state = AccountState {
                serving: serving.iter().map(ToString::to_string).collect(),
                ..AccountState::default()
            };
            let reader = agents_of(&roster, &Env::default(), &|_| state.clone()).remove(0);
            (reader.served_model, reader.description, reader.best_for)
        };
        assert_eq!(
            described(&["example-model-30b"]),
            (Some("example-model-30b"), "A test agent", Some("private work")),
            "an entry with no description leaves the agent's"
        );
        let by_the_roster = (None, "A test agent", None);
        assert_eq!(described(&[]), by_the_roster);
        assert_eq!(described(&["example-model-70b"]), by_the_roster);
        assert_eq!(
            described(&["example-model-30b", "example-model-70b"]),
            by_the_roster,
            "the list doesn't say which one runs"
        );
    }

    #[test]
    fn a_run_waits_out_a_full_route_however_its_fallback_stands() {
        let full = || RouteState::Full;
        let limited = || RouteState::Limited(limit_on(Scope::Account, Lifts::Until(9_000)));
        // An agent's own routes, then its fallback's one free route.
        let starts_now = |own: Vec<RouteState>| starts_now(own.iter(), [RouteState::Free].iter());
        assert!(starts_now(vec![limited(), limited()]));
        assert!(!starts_now(vec![limited(), full()]), "the run waits for the slot");
        assert!(!starts_now(vec![full()]));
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
            name: named(name),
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
}
