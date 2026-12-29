//! Which routes a run may take, and every reason to refuse one that the
//! roster, the environment and the call's options give between them.

use crate::access::Access;
use crate::effort::Effort;
use crate::harness::{self, BuiltIn, Harness};
use crate::names::{AccountName, AgentName};
use crate::prelude::*;
use crate::roster::{Agent, FallbackError, NoAccount, NoAgent, Roster, Route, Routes, TurnOff};
use crate::vars::{Env, Resolved, UnsetVar, is_blank};
use alloc::vec;

/// The options of a call that decide which routes its run may take, or that
/// it's refused.
pub struct Request<'a> {
    /// As the caller typed it, like `account` and the fallback.
    pub agent: &'a str,
    pub model: Option<&'a str>,
    pub effort: Option<Effort>,
    pub access: Access,
    pub worktree: bool,
    pub resume: Option<&'a str>,
    pub account: Option<&'a str>,
    pub fallback: &'a FallbackChoice,
}

/// Which agent takes the run over when none of its agent's routes can.
#[derive(Clone, Debug, PartialEq)]
pub enum FallbackChoice {
    /// The one the roster gives the agent, if any.
    Roster,
    Agent(String),
    None,
}

/// Why a run can't start with the options its call gives.
#[derive(Debug, PartialEq)]
pub enum Refusal {
    NoAgent(NoAgent),
    NoAccount(NoAccount),
    AccountDoesntOffer {
        account: AccountName,
        agent: AgentName,
        /// The accounts that do, in account order.
        offered_by: Vec<AccountName>,
        /// Set when the account offers it but turned it off.
        turned_off: Option<Box<TurnOff>>,
    },
    /// A session is on one account, and the agent has routes through several.
    ResumeNeedsAccount {
        agent: AgentName,
        accounts: Vec<AccountName>,
    },
    /// None of the routes the run could take takes the effort asked for.
    EffortNotTaken {
        agent: AgentName,
        routes: Vec<RouteEfforts>,
    },
    CantResume {
        agent: AgentName,
        harness: Harness,
    },
    /// A custom harness says how it runs a task, not how it opens.
    CantOpen {
        agent: AgentName,
        harness: Harness,
    },
    Fallback {
        agent: AgentName,
        error: FallbackError,
    },
    UnsetVar(Box<Unset>),
    /// The call gives an option whose value says nothing.
    Blank(Blank),
    WorktreeNeedsWrite,
    WorktreeWithResume,
    FallbackWithResume,
}

impl From<Box<Unset>> for Refusal {
    fn from(unset: Box<Unset>) -> Refusal {
        Refusal::UnsetVar(unset)
    }
}

/// An option of a run whose value names something, so can't be blank.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Blank {
    Model,
    Resume,
}

/// A variable the route of `agent` on `account` needs that isn't set.
#[derive(Debug, PartialEq)]
pub struct Unset {
    pub agent: AgentName,
    pub account: AccountName,
    pub var: UnsetVar,
    /// What the route is to the run.
    pub role: RouteRole,
}

/// The efforts one route takes.
#[derive(Debug, PartialEq)]
pub struct RouteEfforts {
    pub account: AccountName,
    pub harness: Harness,
    pub takes: Vec<Effort>,
}

/// What a route that needs an unset variable is to the run, which decides
/// how the run can go ahead without it.
#[derive(Debug, PartialEq)]
pub enum RouteRole {
    /// The route the run tries first: the run needs it.
    First,
    /// Another route of the agent, which a run pinned to `first_account`
    /// leaves out.
    Later { first_account: AccountName },
    /// A route of the fallback of agent `of`.
    Fallback { of: AgentName, named_by: NamedBy },
}

/// Where a run's fallback was named, which decides what runs without it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NamedBy {
    /// The call alone: without it, the run takes the roster's fallback, if any.
    Call,
    /// The roster, whether or not the call names the same agent.
    Roster,
}

/// A route a run may take.
#[derive(Debug, PartialEq)]
pub struct PlannedRoute<'a> {
    pub route: &'a Route,
    /// The route's model, env and args, with their variables expanded, so a
    /// missing one is reported before anything starts and the run names the
    /// model its harness really gets.
    pub resolved: Resolved,
}

impl<'a> PlannedRoute<'a> {
    fn of(route: &'a Route, env: &Env, role: RouteRole) -> Result<PlannedRoute<'a>, Box<Unset>> {
        let resolved = route.resolve(env).map_err(|var| Unset {
            agent: route.agent.clone(),
            account: route.account.clone(),
            var,
            role,
        })?;
        Ok(PlannedRoute { route, resolved })
    }
}

/// The agent of the run `request` asks for, and the routes the run may take,
/// in the order it tries them.
pub fn routes<'a>(
    roster: &'a Roster,
    env: &Env,
    request: &Request<'_>,
) -> Result<(&'a Agent, Vec<PlannedRoute<'a>>), Refusal> {
    for (blank, value) in [(Blank::Model, request.model), (Blank::Resume, request.resume)] {
        if value.is_some_and(is_blank) {
            return Err(Refusal::Blank(blank));
        }
    }
    if request.worktree && request.access != Access::Write {
        return Err(Refusal::WorktreeNeedsWrite);
    }
    if request.worktree && request.resume.is_some() {
        return Err(Refusal::WorktreeWithResume);
    }
    // A resumed session lives in its own harness, where no other agent can
    // pick it up.
    if request.resume.is_some() && matches!(request.fallback, FallbackChoice::Agent(_)) {
        return Err(Refusal::FallbackWithResume);
    }
    let agent = roster.find_agent(request.agent).map_err(Refusal::NoAgent)?;
    let own = own_routes(roster, agent, request)?;
    let harness = &own.first.harness;
    let routes = planned(agent, env, own, || {
        if request.resume.is_some() && !harness.can_resume() {
            return Err(Refusal::CantResume {
                agent: agent.name.clone(),
                harness: harness.clone(),
            });
        }
        asked_fallback(roster, agent, request)
    })?;
    Ok((agent, routes))
}

/// What a call to open an agent's own interactive CLI asks for.
pub struct InteractiveRequest<'a> {
    /// As the caller typed it, like `account`.
    pub agent: &'a str,
    pub account: Option<&'a str>,
    pub effort: Option<Effort>,
}

/// A route whose harness can open as its own interactive CLI.
#[derive(Debug, PartialEq)]
pub struct InteractiveRoute<'a> {
    pub route: &'a Route,
    pub harness: BuiltIn,
    pub resolved: Resolved,
    /// None leaves the effort to the harness's own default.
    pub effort: Option<Effort>,
}

impl InteractiveRoute<'_> {
    /// The model the route's account keeps limits by.
    pub fn limit_model(&self) -> &str {
        harness::model_id(&self.route.harness, &self.resolved.model).model
    }
}

/// The routes an agent's CLI may open on, in account order: at least one. It's
/// refused as a run with the same options is.
pub fn interactive_routes<'a>(
    roster: &'a Roster,
    env: &Env,
    request: &InteractiveRequest<'_>,
) -> Result<Vec<InteractiveRoute<'a>>, Refusal> {
    let InteractiveRequest { agent, account, effort } = *request;
    let (agent, planned) = routes(
        roster,
        env,
        &Request {
            agent,
            model: None,
            effort,
            access: Access::Write,
            worktree: false,
            resume: None,
            account,
            fallback: &FallbackChoice::None,
        },
    )?;
    let headless = |route: &Route| Refusal::CantOpen {
        agent: agent.name.clone(),
        harness: route.harness.clone(),
    };
    let mut refused = None;
    let mut open = Vec::new();
    for PlannedRoute { route, resolved } in planned {
        match route.harness {
            Harness::BuiltIn(harness) => open.push(InteractiveRoute {
                route,
                harness,
                resolved,
                effort: effort.or(route.effort),
            }),
            Harness::Custom(_) => refused = refused.or_else(|| Some(headless(route))),
        }
    }
    match refused {
        Some(refusal) if open.is_empty() => Err(refusal),
        Some(_) | None => Ok(open),
    }
}

/// The routes a run of `agent`, one of the roster's, tries when the call gives
/// no options, or why it's refused, as `routes` answers that call.
pub fn bare<'a>(roster: &'a Roster, agent: &'a Agent, env: &Env) -> Result<Vec<PlannedRoute<'a>>, Box<Unset>> {
    planned(agent, env, agent.routes.as_ref(), || Ok(roster_fallback(roster, agent)))
}

/// The routes a run of `agent` tries, in order: its `own`, then its
/// fallback's. The run is refused when any of them needs a variable that isn't
/// set, and the first that does says why. `fallback` is asked for only once
/// every route of the agent's own has what it needs.
fn planned<'a, E: From<Box<Unset>>>(
    agent: &Agent,
    env: &Env,
    own: Routes<&'a Route>,
    fallback: impl FnOnce() -> Result<Option<(&'a Agent, NamedBy)>, E>,
) -> Result<Vec<PlannedRoute<'a>>, E> {
    let first = own.first;
    let mut routes = vec![PlannedRoute::of(first, env, RouteRole::First)?];
    for route in own.rest {
        let role = RouteRole::Later {
            first_account: first.account.clone(),
        };
        routes.push(PlannedRoute::of(route, env, role)?);
    }
    // The fallback's own fallback isn't followed: a run switches agent once.
    if let Some((fallback, named_by)) = fallback()? {
        for route in fallback.routes.iter() {
            let role = RouteRole::Fallback {
                of: agent.name.clone(),
                named_by,
            };
            routes.push(PlannedRoute::of(route, env, role)?);
        }
    }
    Ok(routes)
}

fn roster_fallback<'a>(roster: &'a Roster, agent: &Agent) -> Option<(&'a Agent, NamedBy)> {
    let fallback = roster.agent(agent.fallback.as_ref()?)?;
    Some((fallback, NamedBy::Roster))
}

/// The fallback the run may switch to, and where it was named.
fn asked_fallback<'a>(
    roster: &'a Roster,
    agent: &Agent,
    request: &Request<'_>,
) -> Result<Option<(&'a Agent, NamedBy)>, Refusal> {
    match request.fallback {
        FallbackChoice::Agent(name) => {
            let fallback = roster
                .check_fallback(agent.name.as_str(), name)
                .map_err(|error| Refusal::Fallback {
                    agent: agent.name.clone(),
                    error,
                })?;
            let named_by = match &agent.fallback {
                Some(roster_fallback) if *roster_fallback == fallback.name => NamedBy::Roster,
                _ => NamedBy::Call,
            };
            Ok(Some((fallback, named_by)))
        }
        // A resumed session leaves the roster's fallback out, too.
        FallbackChoice::Roster if request.resume.is_none() => Ok(roster_fallback(roster, agent)),
        FallbackChoice::Roster | FallbackChoice::None => Ok(None),
    }
}

/// The routes of `agent`, one of the roster's, that the run may take.
fn own_routes<'a>(roster: &Roster, agent: &'a Agent, request: &Request<'_>) -> Result<Routes<&'a Route>, Refusal> {
    let mut routes = agent.routes.as_ref();
    if let Some(account) = request.account {
        let account = &roster.find_account(account).map_err(Refusal::NoAccount)?.name;
        routes = routes
            .filter(|route| route.account == *account)
            .ok_or_else(|| Refusal::AccountDoesntOffer {
                account: account.clone(),
                agent: agent.name.clone(),
                offered_by: agent.routes.iter().map(|route| route.account.clone()).collect(),
                turned_off: roster.turned_off_on(account, &agent.name).cloned().map(Box::new),
            })?;
    }
    if request.resume.is_some() && !routes.rest.is_empty() {
        return Err(Refusal::ResumeNeedsAccount {
            agent: agent.name.clone(),
            accounts: routes.iter().map(|route| route.account.clone()).collect(),
        });
    }
    // A chosen model belongs to one route's harness.
    if request.model.is_some() {
        routes.rest.clear();
    }
    let Some(effort) = request.effort else {
        return Ok(routes);
    };
    routes
        .clone()
        .filter(|route| route.efforts.contains(&effort))
        .ok_or_else(|| Refusal::EffortNotTaken {
            agent: agent.name.clone(),
            routes: routes
                .iter()
                .map(|route| RouteEfforts {
                    account: route.account.clone(),
                    harness: route.harness.clone(),
                    takes: route.efforts.clone(),
                })
                .collect(),
        })
}
