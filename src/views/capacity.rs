//! What `--json` output and the MCP tools say about what each account and
//! agent can take, as `capacity.rs` finds it, and what a refresh or a clear
//! couldn't do. `report.rs` writes the same views as text.

use crate::accounts::{Cause, Cleared, Lifts, LimitInEffect, Quota, Scope, Unreadable, Usage};
use crate::capacity::{
    self, AccountAvailability, AccountCapacity, AgentCapacity, ClearError, ListedAgent, ListedRoute, RefreshError,
    RefreshFailure, Refreshed, RouteState,
};
use crate::effort::Effort;
use crate::roster::{Benchmark, Origin, Roster, Source};
use crate::settings::Settings;
use crate::usage::ReadError;
use crate::vars::VarGap;
use crate::wording::{Kinded, Reader};
use serde::Serialize;
use std::fmt;

/// A limit or used-up quota holding runs back.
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

/// `RouteState`, with the `limit` holding the route back when one does.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RouteStateView {
    Free,
    Full,
    UnsetVar {
        var: String,
        /// Says how in a listing; `run` refuses either alike.
        #[serde(skip)]
        gap: VarGap,
    },
    #[serde(untagged)]
    Held(LimitHold),
}

impl RouteStateView {
    fn of(state: RouteState) -> RouteStateView {
        match state {
            RouteState::Free => RouteStateView::Free,
            RouteState::Full => RouteStateView::Full,
            RouteState::UnsetVar { var, gap } => RouteStateView::UnsetVar { var, gap },
            RouteState::Limited(limit) => RouteStateView::Held(LimitHold::of(limit)),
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
        #[serde(rename = "file")]
        origin: Origin,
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
            AccountAvailability::TurnedOff { origin } => AccountStateView::TurnedOff { origin },
            AccountAvailability::Limited(limit) => AccountStateView::Held(LimitHold::of(limit)),
        }
    }
}

/// Each quota's use to four places, so agy's 0.93 remaining reads as 0.07
/// used and not 0.06999999999999995. One with any room left stays under 1,
/// which is what holds runs back.
fn shown_quotas(mut quotas: Vec<Quota>) -> Vec<Quota> {
    for quota in &mut quotas {
        let rounded = (quota.used * 10_000.0).round() / 10_000.0;
        quota.used = if quota.used < 1.0 { rounded.min(0.9999) } else { rounded };
    }
    quotas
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

impl AccountView {
    fn new(account: AccountCapacity) -> AccountView {
        AccountView {
            account: account.account,
            agents: account.agents.into_iter().map(AccountAgentView::new).collect(),
            max_runs: account.max_runs,
            running: account.running,
            waiting: account.waiting,
            state: AccountStateView::of(account.state),
            other_limits: account.other_limits.into_iter().map(LimitHold::of).collect(),
            usage: account.usage,
            quotas: shown_quotas(account.quotas),
            quotas_read_at: account.quotas_read_at,
            serving: account.serving,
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
        AccountAgentView {
            name: agent.name,
            model: agent.model,
            state: RouteStateView::of(agent.state),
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub benchmark: Option<Benchmark>,
    /// The model its first route's server has loaded, when that is what
    /// describes the agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    /// Whether a run that names only the agent would start now.
    pub free: bool,
    pub routes: Vec<RouteView>,
}

impl AgentView {
    fn new(agent: ListedAgent) -> AgentView {
        AgentView {
            name: agent.name.to_string(),
            description: agent.description.to_string(),
            best_for: agent.best_for.map(String::from),
            benchmark: agent.benchmark.cloned(),
            served_model: agent.served_model.map(String::from),
            fallback: agent.fallback.map(String::from),
            free: agent.free,
            routes: agent.routes.into_iter().map(RouteView::new).collect(),
        }
    }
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
    #[serde(flatten)]
    pub state: RouteStateView,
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

impl RouteView {
    fn new(listed: ListedRoute) -> RouteView {
        let ListedRoute { route, account, .. } = listed;
        RouteView {
            account: account.name.clone(),
            harness: route.harness.name().to_string(),
            product: route.harness.product().to_string(),
            model: listed.model,
            effort: route.effort,
            efforts: route.efforts.clone(),
            source: account.source,
            state: RouteStateView::of(listed.state),
            running: listed.running,
            max_runs: account.max_runs,
            quotas: shown_quotas(listed.quotas),
            quotas_read_at: listed.quotas_read_at,
            serving: listed.serving,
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
            account: failure.account,
            what: match failure.what {
                Refreshed::Usage => "usage",
                Refreshed::ServedModels => "served_models",
            },
        }
    }
}

impl Kinded for RefreshFailure {
    fn kind(&self) -> &'static str {
        match self.error {
            RefreshError::Unread(ReadError::Unset(_)) => "unset_var",
            RefreshError::Unread(_) => "unread",
            RefreshError::Unrecorded(_) => "unrecorded",
        }
    }

    fn message(&self, reader: Reader<'_>) -> String {
        let account = &self.account;
        let what = match self.what {
            Refreshed::Usage => format!("the {account} account's usage"),
            Refreshed::ServedModels => format!("which models the {account} account serves"),
        };
        match &self.error {
            RefreshError::Unread(ReadError::Unset(unset)) => {
                format!("couldn't read {what}: {}", unset.message(reader))
            }
            RefreshError::Unread(error) => format!("couldn't read {what}: {error}"),
            RefreshError::Unrecorded(error) => format!("read {what} but couldn't record it: {error}"),
        }
    }
}

impl fmt::Display for RefreshFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message(Reader::CommandLine))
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

/// What `brigade agents` reports, as `--json` and the MCP tool print it.
#[derive(Debug, Serialize)]
pub struct AgentsReport {
    pub agents: Vec<AgentView>,
    /// What a refresh couldn't read or record; none unless one was asked for.
    pub refresh_failures: Vec<RefreshFailureView>,
    pub roster_warnings: Vec<RosterWarningView>,
}

/// What `brigade capacity` reports, as `--json` and the MCP tool print it.
#[derive(Debug, Serialize)]
pub struct CapacityReport {
    pub accounts: Vec<AccountView>,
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
/// `refresh` asks.
pub fn agents_report(
    settings: &Settings,
    roster: &Roster,
    refresh: bool,
    reader: Reader<'_>,
) -> Result<AgentsReport, Unreadable> {
    let refresh_failures = refreshed(settings, roster, refresh, reader);
    let agents = capacity::agents(settings, roster, settings.now())?;
    Ok(AgentsReport {
        agents: agents.into_iter().map(AgentView::new).collect(),
        refresh_failures,
        roster_warnings: roster_warnings(roster, reader),
    })
}

/// Every account as it stands now, after reading its quotas when `refresh`
/// asks.
pub fn capacity_report(
    settings: &Settings,
    roster: &Roster,
    refresh: bool,
    reader: Reader<'_>,
) -> Result<CapacityReport, Unreadable> {
    let refresh_failures = refreshed(settings, roster, refresh, reader);
    let accounts = capacity::capacity(settings, roster, settings.now())?;
    Ok(CapacityReport {
        accounts: accounts.into_iter().map(AccountView::new).collect(),
        refresh_failures,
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
        report: capacity_report(settings, roster, false, reader)?,
        cleared: ClearedView { account, cleared },
    })
}

fn refreshed(settings: &Settings, roster: &Roster, refresh: bool, reader: Reader<'_>) -> Vec<RefreshFailureView> {
    if !refresh {
        return Vec::new();
    }
    capacity::refresh(settings, roster, settings.now())
        .into_iter()
        .map(|failure| RefreshFailureView::new(failure, reader))
        .collect()
}

impl Kinded for ClearError {
    fn kind(&self) -> &'static str {
        match self {
            ClearError::NoAccount(no_account) => no_account.kind(),
            ClearError::State(_) => "state",
        }
    }

    fn message(&self, _: Reader<'_>) -> String {
        self.to_string()
    }
}

impl fmt::Display for ClearError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClearError::NoAccount(no_account) => write!(f, "{no_account}"),
            ClearError::State(error) => f.write_str(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{self, ChangeError, Covers, UsedUp, Window};
    use crate::run_id::RunId;
    use crate::testing::settings;
    use crate::vars::{NeededBy, UnsetVar};
    use serde_json::{json, to_value};

    /// One account, `lab`, with one agent, `reader`.
    fn lab_roster() -> Roster {
        Roster::from_toml(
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

        let lab = &capacity_report(&settings, &roster, false, Reader::CommandLine)
            .unwrap()
            .accounts[0];
        assert_eq!(used(&lab.quotas), [0.07, 0.9999, 1.0]);
        let reader = &agents_report(&settings, &roster, false, Reader::CommandLine)
            .unwrap()
            .agents[0];
        assert_eq!(used(&reader.routes[0].quotas), [0.07, 0.9999, 1.0]);
    }

    #[test]
    fn a_limit_on_a_model_no_route_uses_is_listed_apart_from_the_accounts_own_state() {
        let roster = lab_roster();
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        accounts::update(&settings, "lab", |state| {
            state.record_limit(
                &Scope::Model("example-model-70b".into()),
                "out of usage",
                Some(9_000),
                1_000,
            );
        })
        .saved()
        .unwrap();
        let lab = &capacity_report(&settings, &roster, false, Reader::CommandLine)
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
                RefreshError::Unrecorded(ChangeError::File("can't write the file".into()))
            ),
            "read the agy account's usage but couldn't record it: can't write the file"
        );
        assert_eq!(
            failure(
                Refreshed::ServedModels,
                RefreshError::Unread(ReadError::NoModels {
                    url: "http://models.invalid".into()
                })
            ),
            "couldn't read which models the agy account serves: http://models.invalid listed no models"
        );
    }

    #[test]
    fn a_refresh_an_unset_variable_stops_says_what_it_didnt_read() {
        let failure = RefreshFailure {
            account: "agy".into(),
            what: Refreshed::Usage,
            error: RefreshError::Unread(ReadError::Unset(UnsetVar {
                name: "AGY_HOME".into(),
                needed_by: NeededBy::Account("agy".into()),
                gap: VarGap::Unset,
            })),
        };
        assert_eq!(
            failure.to_string(),
            "couldn't read the agy account's usage: the agy account needs $AGY_HOME, which isn't set"
        );
        assert_eq!(
            failure.message(Reader::Session { host: "Codex" }),
            "couldn't read the agy account's usage: the agy account needs $AGY_HOME, which isn't set in the \
             environment Codex gave brigade's MCP server, so write the value into the roster"
        );
    }
}
