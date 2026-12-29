//! What `--json` output and the MCP tools say about what each account and
//! agent can take, as `capacity.rs` finds it. `report.rs` writes the same
//! views as text.

use super::roster_file;
use crate::wording::{Kinded, Reader};
use brigade_backend::accounts::{Cleared, Unreadable};
use brigade_backend::capacity::{self, RefreshFailure, Refreshed};
use brigade_backend::settings::Settings;
use brigade_domain::capacity::{
    AccountAvailability, AccountCapacity, AgentCapacity, ListedAgent, ListedRoute, RouteState,
};
use brigade_domain::class::Class;
use brigade_domain::effort::Effort;
use brigade_domain::limits::{
    Cause, Covers, Forgot, Lifts, LimitInEffect, Quota, Scope, Usage, UsageStatus, UsedUp, Window,
};
use brigade_domain::names::AgentName;
use brigade_domain::plan::{RouteRole, Unset};
use brigade_domain::roster::{Benchmark, BenchmarkSource, Roster, Route, Source};
use brigade_domain::vars::{UnsetVar, needs};
use serde::Serialize;
use std::path::PathBuf;

/// A limit or used-up quota holding runs back.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LimitView {
    /// The model it's on; left out when it's on the whole account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub since: u64,
    /// The harness's own `message` about a limit, or the `quota` that is
    /// used up.
    #[serde(flatten)]
    pub cause: CauseView,
    /// One of `until`, `retry_at` and `probe`.
    #[serde(flatten)]
    pub lifts: LiftsView,
}

/// The model a limit is on; None when it's on the whole account.
pub(super) fn limited_model(scope: Scope) -> Option<String> {
    match scope {
        Scope::Account => None,
        Scope::Model(model) => Some(model),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CauseView {
    Message(String),
    Quota(UsedUpView),
}

impl CauseView {
    pub fn of(cause: Cause) -> CauseView {
        match cause {
            Cause::Message(message) => CauseView::Message(message),
            Cause::Quota(quota) => CauseView::Quota(UsedUpView::of(quota)),
        }
    }
}

/// The quota a limit comes from, by the harness's name for it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UsedUpView {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowView>,
}

impl UsedUpView {
    pub(super) fn of(quota: UsedUp) -> UsedUpView {
        let UsedUp { name, window } = quota;
        UsedUpView {
            name,
            window: WindowView::of(window),
        }
    }
}

/// The length of a quota's or usage report's window: its `minutes`, or as the
/// harness `named` it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowView {
    Minutes(u64),
    Named(String),
}

impl WindowView {
    fn of(window: Window) -> Option<WindowView> {
        match window {
            Window::Minutes(minutes) => Some(WindowView::Minutes(minutes)),
            Window::Named(name) => Some(WindowView::Named(name)),
            Window::Unnamed => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiftsView {
    /// When the harness said it resets.
    Until(u64),
    /// With no reset time, when brigade lets one run try it again.
    RetryAt(u64),
    /// The run trying it now, which holds the rest until it ends.
    Probe(String),
}

impl LiftsView {
    pub(super) fn of(lifts: Lifts) -> LiftsView {
        match lifts {
            Lifts::Until(at) => LiftsView::Until(at),
            Lifts::RetryAt(at) => LiftsView::RetryAt(at),
            Lifts::Probe(run) => LiftsView::Probe(run.into()),
        }
    }
}

/// One `state` value a view prints in `--json` and MCP output, with what it
/// means, as a phrase with no full stop, parentheses or semicolons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Described {
    pub name: &'static str,
    pub meaning: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
#[cfg_attr(test, serde(rename_all = "snake_case"))]
enum LimitState {
    Limited,
    Probing,
}

impl LimitState {
    const ALL: [LimitState; 2] = [LimitState::Limited, LimitState::Probing];

    fn as_str(self) -> &'static str {
        match self {
            LimitState::Limited => "limited",
            LimitState::Probing => "probing",
        }
    }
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
            model: limited_model(scope),
            since,
            cause: CauseView::of(cause),
            lifts: LiftsView::of(lifts),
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

    /// Every `state` value a `LimitHold` prints, in order.
    pub fn state_names() -> Vec<&'static str> {
        LimitState::ALL.into_iter().map(LimitState::as_str).collect()
    }

    #[cfg(test)]
    fn state_name(&self) -> LimitState {
        match self {
            LimitHold::Limited { .. } => LimitState::Limited,
            LimitHold::Probing { .. } => LimitState::Probing,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
#[cfg_attr(test, serde(rename_all = "snake_case"))]
enum RouteStateName {
    Free,
    Full,
    Limited,
    Probing,
    UnsetVar,
}

impl RouteStateName {
    const ALL: [RouteStateName; 5] = [
        RouteStateName::Free,
        RouteStateName::Full,
        RouteStateName::Limited,
        RouteStateName::Probing,
        RouteStateName::UnsetVar,
    ];

    fn as_str(self) -> &'static str {
        match self {
            RouteStateName::Free => "free",
            RouteStateName::Full => "full",
            RouteStateName::Limited => "limited",
            RouteStateName::Probing => "probing",
            RouteStateName::UnsetVar => "unset_var",
        }
    }

    fn described(self) -> &'static str {
        match self {
            RouteStateName::Free => "can take a run now",
            RouteStateName::Full => "its account is running all the runs it takes, so a run waits for a slot",
            RouteStateName::Limited => {
                "held by a usage limit, with `limit.until`, or `limit.retry_at` when the reset time isn't known"
            }
            RouteStateName::Probing => {
                "run `limit.probe` is trying a limit whose backoff ran out, and other runs wait for it"
            }
            RouteStateName::UnsetVar => {
                "its model, env or args need the variable `var`, which isn't set or leaves its model blank, so a run \
                 that would take it is refused"
            }
        }
    }
}

/// `RouteState`, with the `limit` holding the route back when one does.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RouteStateView {
    Free,
    Full,
    UnsetVar {
        var: String,
        /// The same in words, which also say whether it's unset or blank:
        /// "needs $EXAMPLE, which isn't set".
        #[serde(skip)]
        needs: String,
    },
    #[serde(untagged)]
    Held(LimitHold),
}

impl RouteStateView {
    fn of(state: RouteState) -> RouteStateView {
        match state {
            RouteState::Free => RouteStateView::Free,
            RouteState::Full => RouteStateView::Full,
            RouteState::UnsetVar { var, gap } => RouteStateView::UnsetVar {
                needs: needs(&var, gap),
                var,
            },
            RouteState::Limited(limit) => RouteStateView::Held(LimitHold::of(limit)),
        }
    }

    /// Every `state` value a route prints in `--json` and MCP output, in
    /// order, with what each means.
    pub fn described() -> Vec<Described> {
        RouteStateName::ALL
            .into_iter()
            .map(|state| Described {
                name: state.as_str(),
                meaning: state.described(),
            })
            .collect()
    }

    #[cfg(test)]
    fn state_name(&self) -> RouteStateName {
        match self {
            RouteStateView::Free => RouteStateName::Free,
            RouteStateView::Full => RouteStateName::Full,
            RouteStateView::Held(LimitHold::Limited { .. }) => RouteStateName::Limited,
            RouteStateView::Held(LimitHold::Probing { .. }) => RouteStateName::Probing,
            RouteStateView::UnsetVar { .. } => RouteStateName::UnsetVar,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
#[cfg_attr(test, serde(rename_all = "snake_case"))]
enum AccountStateName {
    Free,
    Full,
    Limited,
    Probing,
    EveryModelLimited,
    EveryAgentUnsetVar,
    NoAgents,
    TurnedOff,
}

impl AccountStateName {
    const ALL: [AccountStateName; 8] = [
        AccountStateName::Free,
        AccountStateName::Full,
        AccountStateName::Limited,
        AccountStateName::Probing,
        AccountStateName::EveryModelLimited,
        AccountStateName::EveryAgentUnsetVar,
        AccountStateName::NoAgents,
        AccountStateName::TurnedOff,
    ];

    fn as_str(self) -> &'static str {
        match self {
            AccountStateName::Free => "free",
            AccountStateName::Full => "full",
            AccountStateName::Limited => "limited",
            AccountStateName::Probing => "probing",
            AccountStateName::EveryModelLimited => "every_model_limited",
            AccountStateName::EveryAgentUnsetVar => "every_agent_unset_var",
            AccountStateName::NoAgents => "no_agents",
            AccountStateName::TurnedOff => "turned_off",
        }
    }

    fn described(self) -> &'static str {
        match self {
            AccountStateName::Free => "a run on at least one of its agents would start",
            AccountStateName::Full => "at its `max_runs`",
            AccountStateName::Limited => "held by `limit` on the whole account",
            AccountStateName::Probing => "run `limit.probe` is trying `limit` on the whole account",
            AccountStateName::EveryModelLimited => "each agent is held by a limit on its own model",
            AccountStateName::EveryAgentUnsetVar => "each agent needs a variable that isn't set or is blank",
            AccountStateName::NoAgents => "offers no agents",
            AccountStateName::TurnedOff => "turned off in the roster, listed only until the runs still on it end",
        }
    }
}

/// `AccountAvailability`, with the `limit` holding the whole account back when
/// one does.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AccountStateView {
    Free,
    Full,
    EveryModelLimited,
    EveryAgentUnsetVar,
    NoAgents,
    /// `enabled = false` in `file` turned it off.
    TurnedOff {
        file: Option<String>,
    },
    #[serde(untagged)]
    Held(LimitHold),
}

impl AccountStateView {
    fn of(availability: AccountAvailability) -> AccountStateView {
        match availability {
            AccountAvailability::Free => AccountStateView::Free,
            AccountAvailability::Full => AccountStateView::Full,
            AccountAvailability::EveryModelLimited => AccountStateView::EveryModelLimited,
            AccountAvailability::EveryAgentUnsetVar => AccountStateView::EveryAgentUnsetVar,
            AccountAvailability::NoAgents => AccountStateView::NoAgents,
            AccountAvailability::TurnedOff { origin } => AccountStateView::TurnedOff {
                file: roster_file(&origin).map(str::to_string),
            },
            AccountAvailability::Limited(limit) => AccountStateView::Held(LimitHold::of(limit)),
        }
    }

    /// Every `state` value an account prints in `--json` and MCP output, in
    /// order, with what each means.
    pub fn described() -> Vec<Described> {
        AccountStateName::ALL
            .into_iter()
            .map(|state| Described {
                name: state.as_str(),
                meaning: state.described(),
            })
            .collect()
    }

    #[cfg(test)]
    fn state_name(&self) -> AccountStateName {
        match self {
            AccountStateView::Free => AccountStateName::Free,
            AccountStateView::Full => AccountStateName::Full,
            AccountStateView::Held(LimitHold::Limited { .. }) => AccountStateName::Limited,
            AccountStateView::Held(LimitHold::Probing { .. }) => AccountStateName::Probing,
            AccountStateView::EveryModelLimited => AccountStateName::EveryModelLimited,
            AccountStateView::EveryAgentUnsetVar => AccountStateName::EveryAgentUnsetVar,
            AccountStateView::NoAgents => AccountStateName::NoAgents,
            AccountStateView::TurnedOff { .. } => AccountStateName::TurnedOff,
        }
    }
}

/// A usage window the models on an account share, as its harness reports it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct QuotaView {
    /// The harness's name for the window, model group or limit.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowView>,
    /// The share of the window used, from 0 to 1.
    pub used: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    /// The models it covers; left out when it covers the whole account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
}

impl QuotaView {
    fn new(quota: Quota) -> QuotaView {
        let Quota {
            name,
            window,
            used,
            resets_at,
            covers,
        } = quota;
        QuotaView {
            name,
            window: WindowView::of(window),
            used: shown_use(used),
            resets_at,
            models: match covers {
                Covers::All => None,
                Covers::Models(models) => Some(models),
            },
        }
    }
}

/// A quota's use to four places, so agy's 0.93 remaining reads as 0.07 used
/// and not 0.06999999999999995. One with any room left stays under 1, which is
/// what holds runs back.
fn shown_use(used: f64) -> f64 {
    let rounded = (used * 10_000.0).round() / 10_000.0;
    if used < 1.0 { rounded.min(0.9999) } else { rounded }
}

/// The harness's latest word on how much of a usage window the account has
/// used.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UsageView {
    pub at: u64,
    pub status: UsageStatusView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowView>,
    /// How much of the window is used, from 0 to 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utilization: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

impl UsageView {
    fn new(usage: Usage) -> UsageView {
        let Usage {
            at,
            status,
            window,
            utilization,
            resets_at,
        } = usage;
        UsageView {
            at,
            status: match status {
                UsageStatus::Allowed => UsageStatusView::Allowed,
                UsageStatus::AllowedWarning => UsageStatusView::AllowedWarning,
                UsageStatus::Rejected => UsageStatusView::Rejected,
                UsageStatus::Other(status) => UsageStatusView::Other(status),
            },
            window: WindowView::of(window),
            utilization,
            resets_at,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageStatusView {
    Allowed,
    /// Close to the window's limit.
    AllowedWarning,
    /// At the window's limit.
    Rejected,
    /// A status brigade doesn't know, by the harness's name for it.
    Other(String),
}

/// A share of a window as a whole percentage: "40% used". A window with any
/// room left never reads as 100%, which is what holds runs back.
pub fn percent_used(share: f64) -> String {
    let nearest = (share * 100.0).round();
    let shown = if share < 1.0 { nearest.min(99.0) } else { nearest };
    format!("{shown:.0}% used")
}

/// An account as `brigade capacity` lists it.
#[derive(Debug, Serialize)]
pub struct AccountView {
    pub account: String,
    pub agents: Vec<AccountAgentView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    pub running: usize,
    pub waiting: usize,
    #[serde(flatten)]
    pub state: AccountStateView,
    /// The limits on models none of its routes use, which a run reaches by
    /// choosing its own model.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub other_limits: Vec<LimitHold>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageView>,
    /// The quotas the harness reported when last asked, by `capacity --refresh`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quotas: Vec<QuotaView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quotas_read_at: Option<u64>,
    /// The models the account's server said it had loaded, when last asked.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub serving: Vec<String>,
}

impl AccountView {
    fn new(account: AccountCapacity) -> AccountView {
        let AccountCapacity {
            account,
            agents,
            max_runs,
            running,
            waiting,
            state,
            other_limits,
            usage,
            quotas,
            quotas_read_at,
            serving,
        } = account;
        AccountView {
            account: account.to_string(),
            agents: agents.into_iter().map(AccountAgentView::new).collect(),
            max_runs,
            running,
            waiting,
            state: AccountStateView::of(state),
            other_limits: other_limits.into_iter().map(LimitHold::of).collect(),
            usage: usage.map(UsageView::new),
            quotas: quotas.into_iter().map(QuotaView::new).collect(),
            quotas_read_at,
            serving,
        }
    }
}

/// An agent in the listing of an account that offers it.
#[derive(Debug, Serialize)]
pub struct AccountAgentView {
    pub name: String,
    pub model: String,
    #[serde(flatten)]
    pub state: RouteStateView,
}

impl AccountAgentView {
    fn new(agent: AgentCapacity) -> AccountAgentView {
        let AgentCapacity { name, model, state } = agent;
        AccountAgentView {
            name: name.to_string(),
            model,
            state: RouteStateView::of(state),
        }
    }
}

/// An agent as `brigade agents` lists it.
#[derive(Debug, Serialize)]
pub struct AgentView {
    pub name: String,
    /// What it is. Each route says which product it runs in.
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_for: Option<String>,
    /// Agents of one class can stand in for each other.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub benchmark: Option<BenchmarkView>,
    /// The model its first route's server has loaded, when that is what
    /// describes the agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    /// Whether a run that names only the agent would start now.
    pub free: bool,
    /// Why such a run is refused, for the text. `--json` has it in the states
    /// of the routes.
    #[serde(skip)]
    pub refused: Option<RefusedView>,
    pub routes: Vec<RouteView>,
}

/// Why a run that names only an agent is refused: a route it plans needs a
/// variable.
#[derive(Debug)]
pub struct RefusedView {
    /// The agent whose route it is: the one named, or its fallback.
    pub agent: String,
    pub account: String,
    /// "needs $EXAMPLE, which isn't set".
    pub needs: String,
    pub route: RefusedRouteView,
}

/// What the route is to the run.
#[derive(Debug)]
pub enum RefusedRouteView {
    First,
    Later {
        /// The account of the agent's first route, which a run pinned to it
        /// takes alone.
        first_account: String,
    },
    Fallback,
}

impl RefusedView {
    fn new(unset: Unset) -> RefusedView {
        let Unset {
            agent,
            account,
            var: UnsetVar {
                name,
                needed_by: _,
                gap,
            },
            role,
        } = unset;
        RefusedView {
            agent: agent.to_string(),
            account: account.to_string(),
            needs: needs(&name, gap),
            route: match role {
                RouteRole::First => RefusedRouteView::First,
                RouteRole::Later { first_account } => RefusedRouteView::Later {
                    first_account: first_account.to_string(),
                },
                RouteRole::Fallback { of: _, named_by: _ } => RefusedRouteView::Fallback,
            },
        }
    }
}

impl AgentView {
    fn new(agent: ListedAgent) -> AgentView {
        let ListedAgent {
            name,
            description,
            best_for,
            class,
            benchmark,
            served_model,
            fallback,
            free,
            refused,
            routes,
        } = agent;
        AgentView {
            name: name.to_string(),
            description: description.to_string(),
            best_for: best_for.map(String::from),
            class: class.map(Class::as_str),
            benchmark: benchmark.map(BenchmarkView::new),
            served_model: served_model.map(String::from),
            fallback: fallback.map(AgentName::to_string),
            free,
            refused: refused.map(|unset| RefusedView::new(*unset)),
            routes: routes.into_iter().map(RouteView::new).collect(),
        }
    }
}

/// How an agent's model scored on a benchmark.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BenchmarkView {
    pub source: BenchmarkSourceView,
    /// Its score on the source's index, out of 100.
    pub intelligence: f64,
    /// What one of the index's tasks cost, in US dollars.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_per_task: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minutes_per_task: Option<f64>,
    /// The effort the figures were measured at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<&'static str>,
}

impl BenchmarkView {
    fn new(benchmark: &Benchmark) -> BenchmarkView {
        let Benchmark {
            source: BenchmarkSource { key, name, url, read },
            intelligence,
            cost_per_task,
            minutes_per_task,
            effort,
        } = benchmark;
        BenchmarkView {
            source: BenchmarkSourceView {
                key: key.clone(),
                name: name.clone(),
                url: url.clone(),
                read: read.clone(),
            },
            intelligence: *intelligence,
            cost_per_task: *cost_per_task,
            minutes_per_task: *minutes_per_task,
            effort: effort.map(Effort::as_str),
        }
    }
}

/// Where benchmark figures come from, and when they were read.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BenchmarkSourceView {
    /// What the roster calls it, e.g. `aa`.
    pub key: String,
    pub name: String,
    pub url: String,
    /// A date, YYYY-MM-DD.
    pub read: String,
}

#[derive(Debug, Serialize)]
pub struct RouteView {
    pub account: String,
    pub harness: String,
    /// What replies call the harness, e.g. Claude Code.
    pub product: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<&'static str>,
    pub efforts: Vec<&'static str>,
    /// The roster the route's account is from.
    pub source: SourceView,
    #[serde(flatten)]
    pub state: RouteStateView,
    pub running: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    /// The account's quotas covering the route's model, as last read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quotas: Vec<QuotaView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quotas_read_at: Option<u64>,
    /// The models the account's server said it had loaded, when last asked.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub serving: Vec<String>,
}

impl RouteView {
    fn new(listed: ListedRoute) -> RouteView {
        let ListedRoute {
            route,
            account,
            model,
            state,
            running,
            quotas,
            quotas_read_at,
            serving,
        } = listed;
        let Route {
            agent: _,
            account: _,
            harness,
            model: _,
            effort,
            efforts,
            env: _,
            args: _,
        } = route;
        RouteView {
            account: account.name.to_string(),
            harness: harness.name().to_string(),
            product: harness.product().to_string(),
            model,
            effort: effort.map(Effort::as_str),
            efforts: efforts.iter().copied().map(Effort::as_str).collect(),
            source: SourceView::of(account.source),
            state: RouteStateView::of(state),
            running,
            max_runs: account.max_runs,
            quotas: quotas.into_iter().map(QuotaView::new).collect(),
            quotas_read_at,
            serving,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceView {
    BuiltIn,
    User,
}

impl SourceView {
    fn of(source: Source) -> SourceView {
        match source {
            Source::BuiltIn => SourceView::BuiltIn,
            Source::User => SourceView::User,
        }
    }
}

/// A refresh failure, with the `message` the command line prints.
#[derive(Debug, Serialize)]
pub struct RefreshFailureView {
    pub account: String,
    /// What the refresh was reading: `usage` or `served_models`.
    pub what: &'static str,
    pub kind: &'static str,
    pub message: String,
}

impl RefreshFailureView {
    fn new(failure: RefreshFailure, reader: Reader<'_>) -> RefreshFailureView {
        RefreshFailureView {
            kind: failure.kind(),
            message: failure.message(reader),
            account: failure.account.to_string(),
            what: match failure.what {
                Refreshed::Usage => "usage",
                Refreshed::ServedModels => "served_models",
            },
        }
    }
}

/// A roster warning, with the `message` the command line prints.
#[derive(Debug, Serialize)]
pub struct RosterWarningView {
    pub kind: &'static str,
    pub message: String,
}

fn roster_warnings(roster: &Roster, reader: Reader<'_>) -> Vec<RosterWarningView> {
    roster
        .warnings()
        .iter()
        .map(|warning| RosterWarningView {
            kind: warning.kind(),
            message: warning.message(reader),
        })
        .collect()
}

/// One companion field of a report (`refresh_failures`, `roster_warnings`),
/// beside its primary listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReportField {
    pub name: &'static str,
    /// What the field lists, completing `` `<name>` lists ... ``.
    pub described: &'static str,
}

/// Every top-level field of a report: its primary listing (`agents` or
/// `accounts`), then the companion fields beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReportFields {
    pub primary: &'static str,
    pub rest: &'static [ReportField],
}

const REPORT_COMPANIONS: &[ReportField] = &[
    ReportField {
        name: "refresh_failures",
        described: "what a refresh couldn't read, each with its `account`, `what` (usage or served_models), `kind` \
                    and `message`; the rest is then as it was last read",
    },
    ReportField {
        name: "roster_warnings",
        described: "what in the user's roster loads but does nothing, each with a `kind` and a `message` to pass on \
                    to the user",
    },
];

/// What `brigade agents` reports, as `--json` and the MCP tool print it.
#[derive(Debug, Serialize)]
pub struct AgentsReport {
    pub agents: Vec<AgentView>,
    /// What a refresh couldn't read or record; none unless one was asked for.
    pub refresh_failures: Vec<RefreshFailureView>,
    pub roster_warnings: Vec<RosterWarningView>,
}

impl AgentsReport {
    pub const FIELDS: ReportFields = ReportFields {
        primary: "agents",
        rest: REPORT_COMPANIONS,
    };
}

/// What `brigade capacity` reports, as `--json` and the MCP tool print it.
#[derive(Debug, Serialize)]
pub struct CapacityReport {
    pub accounts: Vec<AccountView>,
    /// What a refresh couldn't read or record; none unless one was asked for.
    pub refresh_failures: Vec<RefreshFailureView>,
    pub roster_warnings: Vec<RosterWarningView>,
}

impl CapacityReport {
    pub const FIELDS: ReportFields = ReportFields {
        primary: "accounts",
        rest: REPORT_COMPANIONS,
    };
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
    pub outcome: ClearOutcomeView,
}

impl ClearedView {
    fn new(account: String, cleared: Cleared) -> ClearedView {
        ClearedView {
            account,
            outcome: match cleared {
                Cleared::Forgot(Forgot {
                    limits,
                    quotas,
                    used_up_window,
                }) => ClearOutcomeView::Forgot {
                    limits,
                    quotas,
                    used_up_window,
                },
                Cleared::Replaced(Unreadable {
                    account: _,
                    file,
                    error,
                }) => ClearOutcomeView::Replaced { file, error },
            },
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ClearOutcomeView {
    /// How many limits and used-up quotas it forgot.
    Forgot {
        limits: usize,
        quotas: usize,
        /// The harness's usage report said its window was used up.
        used_up_window: bool,
    },
    /// The state in `file` couldn't be read, so a fresh one took its place.
    Replaced { file: PathBuf, error: String },
}

/// Every agent as it stands now, with what the refresh before it, if there was
/// one, couldn't read.
pub fn agents_report(
    settings: &Settings,
    roster: &Roster,
    failures: Vec<RefreshFailure>,
    reader: Reader<'_>,
) -> Result<AgentsReport, Unreadable> {
    let agents = capacity::agents(settings, roster, settings.now())?;
    Ok(AgentsReport {
        agents: agents.into_iter().map(AgentView::new).collect(),
        refresh_failures: refresh_failures(failures, reader),
        roster_warnings: roster_warnings(roster, reader),
    })
}

/// Every account as it stands now, with what the refresh before it, if there
/// was one, couldn't read.
pub fn capacity_report(
    settings: &Settings,
    roster: &Roster,
    failures: Vec<RefreshFailure>,
    reader: Reader<'_>,
) -> Result<CapacityReport, Unreadable> {
    let accounts = capacity::capacity(settings, roster, settings.now())?;
    Ok(CapacityReport {
        accounts: accounts.into_iter().map(AccountView::new).collect(),
        refresh_failures: refresh_failures(failures, reader),
        roster_warnings: roster_warnings(roster, reader),
    })
}

/// What clearing `account` did, then every account as it stands after it.
pub fn cleared_report(
    settings: &Settings,
    roster: &Roster,
    account: String,
    cleared: Cleared,
    reader: Reader<'_>,
) -> Result<ClearedReport, Unreadable> {
    Ok(ClearedReport {
        report: capacity_report(settings, roster, Vec::new(), reader)?,
        cleared: ClearedView::new(account, cleared),
    })
}

fn refresh_failures(failures: Vec<RefreshFailure>, reader: Reader<'_>) -> Vec<RefreshFailureView> {
    failures
        .into_iter()
        .map(|failure| RefreshFailureView::new(failure, reader))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{field_names, named, settings};
    use brigade_backend::accounts;
    use brigade_backend::json;
    use brigade_backend::roster_file;
    use brigade_domain::roster::Origin;
    use brigade_domain::run_id::RunId;
    use brigade_domain::vars::VarGap;
    use serde_json::{json, to_value};

    /// One account, `lab`, with one agent, `reader`.
    fn lab_roster() -> Roster {
        roster_file::from_toml(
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
        .unwrap()
    }

    fn limit_on(scope: Scope, lifts: Lifts) -> LimitInEffect {
        LimitInEffect {
            scope,
            since: 1_000,
            cause: Cause::Message("credits too low".into()),
            lifts,
        }
    }

    #[test]
    fn a_route_that_needs_an_unset_variable_names_it_in_its_state() {
        let state = RouteStateView::of(RouteState::UnsetVar {
            var: "WORK_PROFILE".into(),
            gap: VarGap::Unset,
        });
        assert_eq!(
            to_value(state).unwrap(),
            json!({"state": "unset_var", "var": "WORK_PROFILE"})
        );
    }

    #[test]
    fn a_listing_shows_a_quotas_use_to_four_places_and_never_as_used_up_with_room_left() {
        let roster = lab_roster();
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let quota = |name: &str, remaining: f64| Quota {
            name: name.into(),
            window: Window::Unnamed,
            used: 1.0 - remaining,
            resets_at: Some(9_000),
            covers: Covers::All,
        };
        accounts::update(&settings, &named("lab"), |state| {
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
        let used = |quotas: &[QuotaView]| -> Vec<f64> { quotas.iter().map(|quota| quota.used).collect() };

        let lab = &capacity_report(&settings, &roster, Vec::new(), Reader::CommandLine)
            .unwrap()
            .accounts[0];
        assert_eq!(used(&lab.quotas), [0.07, 0.9999, 1.0]);
        let reader = &agents_report(&settings, &roster, Vec::new(), Reader::CommandLine)
            .unwrap()
            .agents[0];
        assert_eq!(used(&reader.routes[0].quotas), [0.07, 0.9999, 1.0]);
    }

    #[test]
    fn a_limit_on_a_model_no_route_uses_is_listed_apart_from_the_accounts_own_state() {
        let roster = lab_roster();
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        accounts::update(&settings, &named("lab"), |state| {
            state.record_limit(
                &Scope::Model("example-model-70b".into()),
                "out of usage",
                Some(9_000),
                1_000,
            );
        })
        .saved()
        .unwrap();
        let lab = &capacity_report(&settings, &roster, Vec::new(), Reader::CommandLine)
            .unwrap()
            .accounts[0];
        assert_eq!(
            to_value(lab).unwrap(),
            json!({
                "account": "lab",
                "agents": [{"name": "reader", "model": "example-model-30b", "state": "free"}],
                "running": 0,
                "waiting": 0,
                "state": "free",
                "other_limits": [{"state": "limited",
                    "limit": {"model": "example-model-70b", "since": 1_000, "message": "out of usage", "until": 9_000}}],
            })
        );
    }

    #[test]
    fn a_limit_shows_when_it_lifts_and_nothing_of_its_backoff() {
        let json = |limit: LimitInEffect| to_value(RouteStateView::of(RouteState::Limited(limit))).unwrap();
        assert_eq!(
            json(limit_on(Scope::Account, Lifts::Until(9_000))),
            json!({"state": "limited",
                "limit": {"since": 1_000, "message": "credits too low", "until": 9_000}})
        );
        assert_eq!(
            json(limit_on(Scope::Model("example-neon".into()), Lifts::RetryAt(2_800))),
            json!({"state": "limited",
                "limit": {"model": "example-neon", "since": 1_000, "message": "credits too low", "retry_at": 2_800}})
        );
        let probe = RunId::parse("neon-000001").unwrap();
        assert_eq!(
            json(limit_on(Scope::Account, Lifts::Probe(probe))),
            json!({"state": "probing",
                "limit": {"since": 1_000, "message": "credits too low", "probe": "neon-000001"}})
        );
        assert_eq!(
            to_value(RouteStateView::of(RouteState::Full)).unwrap(),
            json!({"state": "full"})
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
            to_value(RouteStateView::of(RouteState::Limited(limit))).unwrap(),
            json!({"state": "limited",
                "limit": {"since": 1_000, "quota": {"name": "codex", "window": {"minutes": 300}}, "until": 9_000}})
        );
    }
    #[test]
    fn an_account_shows_its_usage_and_each_quota() {
        let quota = |name: &str, window, resets_at, covers| Quota {
            name: name.into(),
            window,
            used: 0.5,
            resets_at,
            covers,
        };
        let account = AccountCapacity {
            account: named("lab"),
            agents: Vec::new(),
            max_runs: Some(2),
            running: 1,
            waiting: 0,
            state: AccountAvailability::NoAgents,
            other_limits: Vec::new(),
            usage: Some(Usage {
                at: 1_000,
                status: UsageStatus::AllowedWarning,
                window: Window::Named("seven_day".into()),
                utilization: Some(0.82),
                resets_at: Some(9_000),
            }),
            quotas: vec![
                quota("session", Window::Unnamed, None, Covers::All),
                quota("codex", Window::Minutes(300), Some(9_000), Covers::All),
                quota(
                    "Example models",
                    Window::Named("weekly".into()),
                    None,
                    Covers::Models(vec!["example-model-30b".into()]),
                ),
            ],
            quotas_read_at: Some(1_000),
            serving: vec!["example-model-30b".into()],
        };
        assert_eq!(
            json::compact(&AccountView::new(account)),
            concat!(
                r#"{"account":"lab","agents":[],"max_runs":2,"running":1,"waiting":0,"state":"no_agents","#,
                r#""usage":{"at":1000,"status":"allowed_warning","window":{"named":"seven_day"},"utilization":0.82,"resets_at":9000},"#,
                r#""quotas":[{"name":"session","used":0.5},"#,
                r#"{"name":"codex","window":{"minutes":300},"used":0.5,"resets_at":9000},"#,
                r#"{"name":"Example models","window":{"named":"weekly"},"used":0.5,"models":["example-model-30b"]}],"#,
                r#""quotas_read_at":1000,"serving":["example-model-30b"]}"#,
            )
        );
    }

    #[test]
    fn a_usage_status_brigade_doesnt_know_keeps_the_harnesss_name_for_it() {
        for (status, shown) in [
            (UsageStatus::Allowed, r#""allowed""#),
            (UsageStatus::AllowedWarning, r#""allowed_warning""#),
            (UsageStatus::Rejected, r#""rejected""#),
            (
                UsageStatus::Other("allowed_overage".into()),
                r#"{"other":"allowed_overage"}"#,
            ),
        ] {
            let usage = Usage {
                at: 1_000,
                status,
                window: Window::Unnamed,
                utilization: None,
                resets_at: None,
            };
            assert_eq!(
                json::compact(&UsageView::new(usage)),
                format!(r#"{{"at":1000,"status":{shown}}}"#)
            );
        }
    }

    #[test]
    fn a_turned_off_account_names_the_file_that_turned_it_off() {
        let shown = |origin| json::compact(&AccountStateView::of(AccountAvailability::TurnedOff { origin }));
        assert_eq!(
            shown(Origin::User("/roster.toml".into())),
            r#"{"state":"turned_off","file":"/roster.toml"}"#
        );
        assert_eq!(shown(Origin::BuiltIn), r#"{"state":"turned_off","file":null}"#);
    }

    #[test]
    fn a_benchmark_shows_its_figures_and_where_they_come_from() {
        let benchmark = |cost_per_task, minutes_per_task, effort| Benchmark {
            source: BenchmarkSource {
                key: "example".into(),
                name: "Example Index v1".into(),
                url: "https://example.com/index".into(),
                read: "2026-01-02".into(),
            },
            intelligence: 54.5,
            cost_per_task,
            minutes_per_task,
            effort,
        };
        let source = r#""source":{"key":"example","name":"Example Index v1","url":"https://example.com/index","read":"2026-01-02"}"#;
        assert_eq!(
            json::compact(&BenchmarkView::new(&benchmark(
                Some(3.5),
                Some(20.4),
                Some(Effort::Max)
            ))),
            format!(r#"{{{source},"intelligence":54.5,"cost_per_task":3.5,"minutes_per_task":20.4,"effort":"max"}}"#)
        );
        assert_eq!(
            json::compact(&BenchmarkView::new(&benchmark(None, None, None))),
            format!(r#"{{{source},"intelligence":54.5}}"#)
        );
    }

    #[test]
    fn a_route_says_which_roster_its_account_is_from() {
        assert_eq!(json::compact(&SourceView::of(Source::BuiltIn)), r#""built-in""#);
        assert_eq!(json::compact(&SourceView::of(Source::User)), r#""user""#);
    }

    #[test]
    fn a_clear_shows_what_it_forgot_or_replaced() {
        let shown = |cleared| json::compact(&ClearedView::new("lab".into(), cleared));
        assert_eq!(
            shown(Cleared::Forgot(Forgot {
                limits: 2,
                quotas: 1,
                used_up_window: true,
            })),
            r#"{"account":"lab","outcome":"forgot","limits":2,"quotas":1,"used_up_window":true}"#
        );
        assert_eq!(
            shown(Cleared::Replaced(Unreadable {
                account: named("lab"),
                file: "/state/accounts/lab.json".into(),
                error: "expected ident".into(),
            })),
            r#"{"account":"lab","outcome":"replaced","file":"/state/accounts/lab.json","error":"expected ident"}"#
        );
    }

    fn sample_limit_hold(state: LimitState) -> LimitHold {
        let lifts = match state {
            LimitState::Limited => Lifts::Until(9_000),
            LimitState::Probing => Lifts::Probe(RunId::parse("neon-000001").unwrap()),
        };
        LimitHold::of(limit_on(Scope::Account, lifts))
    }

    fn assert_serde_lists_every_variant<T: serde::de::DeserializeOwned + std::fmt::Debug>(names: &[&str]) {
        let quoted: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
        let expected = match quoted.as_slice() {
            [only] => format!("expected {only} at "),
            [first, second] => format!("expected {first} or {second} at "),
            many => format!("expected one of {} at ", many.join(", ")),
        };
        let refused = serde_json::from_str::<T>("\"\"").unwrap_err().to_string();
        assert!(refused.contains(&expected), "serde lists every variant: {refused}");
    }

    #[test]
    fn every_limit_hold_state_has_one_name_everywhere() {
        assert_serde_lists_every_variant::<LimitState>(&LimitState::ALL.map(LimitState::as_str));
        for state in LimitState::ALL {
            let view = sample_limit_hold(state);
            assert_eq!(view.state_name(), state);
            assert_eq!(to_value(&view).unwrap()["state"], state.as_str());
        }
    }

    #[test]
    fn every_route_state_is_described_and_matches_its_json_name() {
        assert_serde_lists_every_variant::<RouteStateName>(&RouteStateName::ALL.map(RouteStateName::as_str));
        for state in RouteStateName::ALL {
            let view = match state {
                RouteStateName::Free => RouteStateView::Free,
                RouteStateName::Full => RouteStateView::Full,
                RouteStateName::Limited => RouteStateView::Held(sample_limit_hold(LimitState::Limited)),
                RouteStateName::Probing => RouteStateView::Held(sample_limit_hold(LimitState::Probing)),
                RouteStateName::UnsetVar => RouteStateView::UnsetVar {
                    var: "EXAMPLE".into(),
                    needs: "needs $EXAMPLE, which isn't set".into(),
                },
            };
            assert_eq!(view.state_name(), state);
            assert_eq!(to_value(&view).unwrap()["state"], state.as_str());
            assert!(!state.described().is_empty(), "`{}` has no description", state.as_str());
            assert!(
                !state.described().contains(['(', ')', ';']),
                "`{}` has punctuation that breaks inline lists: {}",
                state.as_str(),
                state.described()
            );
        }
    }

    #[test]
    fn every_account_state_is_described_and_matches_its_json_name() {
        assert_serde_lists_every_variant::<AccountStateName>(&AccountStateName::ALL.map(AccountStateName::as_str));
        for state in AccountStateName::ALL {
            let view = match state {
                AccountStateName::Free => AccountStateView::Free,
                AccountStateName::Full => AccountStateView::Full,
                AccountStateName::Limited => AccountStateView::Held(sample_limit_hold(LimitState::Limited)),
                AccountStateName::Probing => AccountStateView::Held(sample_limit_hold(LimitState::Probing)),
                AccountStateName::EveryModelLimited => AccountStateView::EveryModelLimited,
                AccountStateName::EveryAgentUnsetVar => AccountStateView::EveryAgentUnsetVar,
                AccountStateName::NoAgents => AccountStateView::NoAgents,
                AccountStateName::TurnedOff => AccountStateView::TurnedOff { file: None },
            };
            assert_eq!(view.state_name(), state);
            assert_eq!(to_value(&view).unwrap()["state"], state.as_str());
            assert!(!state.described().is_empty(), "`{}` has no description", state.as_str());
            assert!(
                !state.described().contains(['(', ')', ';']),
                "`{}` has punctuation that breaks inline lists: {}",
                state.as_str(),
                state.described()
            );
        }
    }

    #[test]
    fn every_report_field_is_described_and_matches_its_json_name() {
        let check = |value: serde_json::Value, fields: &ReportFields| {
            let actual: std::collections::BTreeSet<&str> =
                value.as_object().unwrap().keys().map(String::as_str).collect();
            let listed = field_names(fields);
            let unique: std::collections::BTreeSet<&str> = listed.iter().copied().collect();
            assert_eq!(unique.len(), listed.len(), "duplicate field name in {listed:?}");
            assert_eq!(actual, unique);
            for field in fields.rest {
                assert!(!field.described.is_empty(), "`{}` has no description", field.name);
            }
        };
        // Populate every field so serde emits its key.
        let agents = AgentsReport {
            agents: Vec::new(),
            refresh_failures: Vec::new(),
            roster_warnings: Vec::new(),
        };
        check(to_value(&agents).unwrap(), &AgentsReport::FIELDS);
        let capacity = CapacityReport {
            accounts: Vec::new(),
            refresh_failures: Vec::new(),
            roster_warnings: Vec::new(),
        };
        check(to_value(&capacity).unwrap(), &CapacityReport::FIELDS);
    }
}
