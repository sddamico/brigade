//! Planning a run: from what a caller asks for to the run `runs::start`
//! starts. The rules for which routes a run may take, and every reason to
//! refuse one before anything starts, are here, so the CLI and anything else
//! that starts runs share them.

use crate::access::Access;
use crate::effort::{Effort, Efforts};
use crate::harness::Harness;
use crate::kinded::{Kinded, RunOption};
use crate::roster::{Agent, FallbackError, NoAccount, NoAgent, Roster, Route, TurnOff, turned_off_by};
use crate::runs::{NewRun, StoredRoute, Task};
use crate::settings::{MAX_DEPTH, Settings};
use crate::vars::{Env, UnsetVar, is_blank};
use crate::words::listing;
use crate::worktree::{self, CantBranch};
use std::fmt;
use std::path::PathBuf;

/// What a caller asks for when it starts a run, but for the task, which
/// `task` checks: a caller may only read it once it knows the run can start.
pub struct RunRequest {
    pub agent: String,
    pub cwd: PathBuf,
    /// A model to use instead of the agent's own, taken as the caller wrote
    /// it: a shell has already expanded what its user meant to, and an MCP
    /// caller has no business reading brigade's environment.
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub access: Access,
    /// Run in a new git worktree made from the HEAD of `cwd`'s repo.
    pub worktree: bool,
    /// A session an earlier run gave, to continue.
    pub resume: Option<String>,
    /// Run on this account's route alone.
    pub account: Option<String>,
    pub fallback: FallbackChoice,
    /// Wait until one of its routes has capacity instead of ending as limited.
    pub wait: bool,
}

/// Which agent takes the run over when none of its agent's routes can.
#[derive(Clone, Debug, PartialEq)]
pub enum FallbackChoice {
    /// The one the roster gives the agent, if any.
    Roster,
    Agent(String),
    None,
}

impl FallbackChoice {
    /// The choice a call makes with its two options: an agent to fall back
    /// to, and not falling back at all.
    pub fn from_options(fallback: Option<String>, no_fallback: bool) -> Result<FallbackChoice, PlanError> {
        match (fallback, no_fallback) {
            (Some(_), true) => Err(PlanError::FallbackAndNoFallback),
            (Some(agent), false) => Ok(FallbackChoice::Agent(agent)),
            (None, true) => Ok(FallbackChoice::None),
            (None, false) => Ok(FallbackChoice::Roster),
        }
    }
}

/// Why a run can't start as asked.
#[derive(Debug, PartialEq)]
pub enum PlanError {
    InCodexSandbox,
    /// The caller is itself a brigade worker at the deepest level, `depth`.
    TooDeep {
        depth: u32,
    },
    NoAgent(NoAgent),
    NoAccount(NoAccount),
    AccountDoesntOffer {
        account: String,
        agent: String,
        /// The accounts that do, in account order.
        offered_by: Vec<String>,
        /// Set when the account offers it but turned it off.
        turned_off: Option<Box<TurnOff>>,
    },
    /// A session is on one account, and the agent has routes through several.
    ResumeNeedsAccount {
        agent: String,
        accounts: Vec<String>,
    },
    /// None of the routes the run could take takes the effort asked for.
    EffortNotTaken {
        agent: String,
        routes: Vec<RouteEfforts>,
    },
    CantResume {
        agent: String,
        harness: Harness,
    },
    Fallback {
        agent: String,
        error: FallbackError,
    },
    UnsetVar(Box<Unset>),
    /// The call gives an option whose value says nothing.
    Blank(Blank),
    WorktreeNeedsWrite,
    WorktreeWithResume,
    /// The run asked for a worktree where there is nothing to make one from.
    Worktree(CantBranch),
    FallbackWithResume,
    FallbackAndNoFallback,
    EmptyTask,
    BadCwd {
        cwd: PathBuf,
        why: String,
    },
}

/// An option of a run whose value names something, so can't be blank.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Blank {
    Model,
    Resume,
}

impl Blank {
    fn option(self) -> RunOption {
        match self {
            Blank::Model => RunOption::Model,
            Blank::Resume => RunOption::Resume,
        }
    }

    /// What leaving the option out does.
    fn without(self) -> &'static str {
        match self {
            Blank::Model => "run the agent's own model",
            Blank::Resume => "start a new session",
        }
    }
}

/// A variable a route of the run needs that isn't set.
#[derive(Debug, PartialEq)]
pub struct Unset {
    pub var: UnsetVar,
    pub role: RouteRole,
}

/// The efforts one route takes.
#[derive(Debug, PartialEq)]
pub struct RouteEfforts {
    pub account: String,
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
    Later { first_account: String },
    /// A route of the fallback of agent `of`.
    Fallback { of: String, named_by: NamedBy },
}

/// Where a run's fallback was named, which decides what runs without it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NamedBy {
    /// The call alone: without it, the run takes the roster's fallback, if any.
    Call,
    /// The roster, whether or not the call names the same agent.
    Roster,
}

impl Kinded for PlanError {
    fn kind(&self) -> &'static str {
        match self {
            PlanError::InCodexSandbox => "in_codex_sandbox",
            PlanError::TooDeep { .. } => "too_deep",
            PlanError::NoAgent(NoAgent::Unknown { .. }) => "no_such_agent",
            PlanError::NoAgent(NoAgent::NotOffered { .. }) => "not_offered",
            PlanError::NoAgent(NoAgent::TurnedOff { .. }) => "turned_off",
            PlanError::NoAccount(no_account) => no_account.kind(),
            PlanError::AccountDoesntOffer { turned_off: None, .. } => "account_doesnt_offer",
            PlanError::AccountDoesntOffer {
                turned_off: Some(_), ..
            } => "turned_off_on_account",
            PlanError::ResumeNeedsAccount { .. } => "resume_needs_account",
            PlanError::EffortNotTaken { .. } => "effort_not_taken",
            PlanError::CantResume { .. } => "cant_resume",
            PlanError::Fallback {
                error: FallbackError::ItSelf,
                ..
            } => "fallback_to_itself",
            PlanError::Fallback {
                error: FallbackError::NoAgent(NoAgent::Unknown { .. }),
                ..
            } => "no_such_fallback",
            PlanError::Fallback {
                error: FallbackError::NoAgent(NoAgent::NotOffered { .. }),
                ..
            } => "fallback_not_offered",
            PlanError::Fallback {
                error: FallbackError::NoAgent(NoAgent::TurnedOff { .. }),
                ..
            } => "fallback_turned_off",
            PlanError::UnsetVar(_) => "unset_var",
            PlanError::Blank(Blank::Model) => "blank_model",
            PlanError::Blank(Blank::Resume) => "blank_resume",
            PlanError::WorktreeNeedsWrite => "worktree_needs_write",
            PlanError::WorktreeWithResume => "worktree_with_resume",
            PlanError::Worktree(cant) => cant.kind(),
            PlanError::FallbackWithResume => "fallback_with_resume",
            PlanError::FallbackAndNoFallback => "fallback_and_no_fallback",
            PlanError::EmptyTask => "empty_task",
            PlanError::BadCwd { .. } => "bad_cwd",
        }
    }

    /// Each option the refusal names is named as its reader passes it.
    fn message_for(&self, mcp_host: Option<&str>) -> String {
        let option = |option: RunOption| option.named_for(mcp_host);
        match self {
            PlanError::InCodexSandbox => String::from(
                "can't start a run inside Codex's sandbox, where a run ends with the shell call that started it and \
                 the agent's CLI may not reach its API. Run brigade with `sandbox_permissions: \
                 \"require_escalated\"`, or outside the sandbox",
            ),
            PlanError::TooDeep { depth } => format!(
                "this is already a depth-{depth} brigade worker, and runs nest at most {MAX_DEPTH} deep; do the task \
                 yourself"
            ),
            PlanError::NoAgent(no_agent) => no_agent.to_string(),
            PlanError::NoAccount(no_account) => no_account.to_string(),
            PlanError::AccountDoesntOffer {
                account,
                agent,
                offered_by,
                turned_off,
            } => {
                let one = offered_by.len() == 1;
                let (doesnt, they_do) = match turned_off {
                    Some(turn_off) => (
                        format!(
                            "{agent} is turned off by {}",
                            turned_off_by(std::slice::from_ref(&**turn_off), None)
                        ),
                        if one { "account offers it" } else { "accounts offer it" },
                    ),
                    None => (
                        format!("the {account} account doesn't offer {agent}"),
                        if one { "account does" } else { "accounts do" },
                    ),
                };
                format!("{doesnt}; the {} {they_do}", and_list(offered_by))
            }
            PlanError::ResumeNeedsAccount { agent, accounts } => format!(
                "{agent} is offered by the {} accounts; say which one the session is on with {}",
                and_list(accounts),
                option(RunOption::Account)
            ),
            PlanError::EffortNotTaken { agent, routes } => {
                let takes = match routes.as_slice() {
                    [only] => format!("{} in {}", Efforts(&only.takes), only.harness.product()),
                    routes => routes
                        .iter()
                        .map(|route| {
                            let RouteEfforts {
                                account,
                                harness,
                                takes,
                            } = route;
                            format!("{} in {} on the {account} account", Efforts(takes), harness.product())
                        })
                        .collect::<Vec<_>>()
                        .join(", and "),
                };
                format!("{agent} takes {takes}")
            }
            PlanError::CantResume { agent, harness } => {
                format!("{agent} runs in {harness}, which can't continue a session: its harness has no resume_args")
            }
            PlanError::Fallback { agent, error } => format!("{agent} {error}"),
            PlanError::UnsetVar(unset) => unset.message_for(mcp_host),
            PlanError::Blank(blank) => format!(
                "{} is blank; leave it out to {}",
                option(blank.option()),
                blank.without()
            ),
            PlanError::WorktreeNeedsWrite => format!(
                "{} needs {}: brigade commits the run's changes on the worktree's branch",
                option(RunOption::Worktree),
                option(RunOption::Write)
            ),
            PlanError::WorktreeWithResume => format!(
                "{} can't go with {}: a session continues in the directory it ran in",
                option(RunOption::Worktree),
                option(RunOption::Resume)
            ),
            PlanError::Worktree(cant) => cant.message_for(mcp_host),
            PlanError::FallbackWithResume => format!(
                "{} can't go with {}: only the session's own harness can continue it",
                option(RunOption::Fallback),
                option(RunOption::Resume)
            ),
            PlanError::FallbackAndNoFallback => format!(
                "{} and {} can't go together",
                option(RunOption::Fallback),
                option(RunOption::NoFallback)
            ),
            PlanError::EmptyTask => "the task is empty".into(),
            PlanError::BadCwd { cwd, why } => format!("can't use {} as the cwd: {why}", cwd.display()),
        }
    }
}

impl Unset {
    /// The variable, in whose environment, and how the run can go ahead
    /// without the route that needs it.
    fn message_for(&self, mcp_host: Option<&str>) -> String {
        let unset = self.var.message_for(mcp_host);
        match &self.role {
            RouteRole::First => unset,
            RouteRole::Later { first_account } => format!(
                "{unset}; {} runs without that route",
                RunOption::Account.given_for(first_account, mcp_host)
            ),
            RouteRole::Fallback {
                of,
                named_by: NamedBy::Call,
            } => format!(
                "{unset}; it's {of}'s fallback, so leave out {} to run without it",
                RunOption::Fallback.named_for(mcp_host)
            ),
            RouteRole::Fallback {
                of,
                named_by: NamedBy::Roster,
            } => format!(
                "{unset}; it's {of}'s fallback, so {} runs without it",
                RunOption::NoFallback.named_for(mcp_host)
            ),
        }
    }
}

/// The error as the command line says it.
impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message_for(None))
    }
}

/// "claude, codex and agy".
fn and_list(names: &[String]) -> String {
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    listing(&names, "and")
}

/// The task as a run takes it, or the refusal of an empty one.
pub fn task(text: &str) -> Result<Task, PlanError> {
    Task::new(text).ok_or(PlanError::EmptyTask)
}

/// The run `request` asks for, checked against the roster: the routes it may
/// take, in the order it tries them, each with its model's variables
/// expanded. Every refusal that doesn't depend on the task is here.
pub fn plan(roster: &Roster, settings: &Settings, request: RunRequest) -> Result<NewRun, PlanError> {
    if settings.in_codex_sandbox {
        return Err(PlanError::InCodexSandbox);
    }
    if settings.depth >= MAX_DEPTH {
        return Err(PlanError::TooDeep { depth: settings.depth });
    }
    for (blank, value) in [(Blank::Model, &request.model), (Blank::Resume, &request.resume)] {
        if value.as_deref().is_some_and(is_blank) {
            return Err(PlanError::Blank(blank));
        }
    }
    if request.worktree && request.access != Access::Write {
        return Err(PlanError::WorktreeNeedsWrite);
    }
    if request.worktree && request.resume.is_some() {
        return Err(PlanError::WorktreeWithResume);
    }
    // A resumed session lives in its own harness, where no other agent can
    // pick it up.
    if request.resume.is_some() && matches!(request.fallback, FallbackChoice::Agent(_)) {
        return Err(PlanError::FallbackWithResume);
    }
    let agent = roster.find_agent(&request.agent).map_err(PlanError::NoAgent)?;
    let unset = |role: RouteRole| move |var: UnsetVar| PlanError::UnsetVar(Box::new(Unset { var, role }));

    let own = own_routes(roster, agent, &request)?;
    #[expect(
        clippy::indexing_slicing,
        reason = "an agent of the roster has a route, and own_routes refuses a run left with none"
    )]
    let first = own[0];
    let mut routes = Vec::new();
    for (i, route) in own.into_iter().enumerate() {
        let role = match i {
            0 => RouteRole::First,
            _ => RouteRole::Later {
                first_account: first.account.clone(),
            },
        };
        routes.push(stored(roster, route, &settings.env).map_err(unset(role))?);
    }
    if request.resume.is_some() && !first.harness.can_resume() {
        return Err(PlanError::CantResume {
            agent: agent.name.clone(),
            harness: first.harness.clone(),
        });
    }

    let fallback = match &request.fallback {
        FallbackChoice::Agent(name) => {
            roster
                .check_fallback(&agent.name, name)
                .map_err(|error| PlanError::Fallback {
                    agent: agent.name.clone(),
                    error,
                })?;
            let named_by = match agent.fallback.as_deref() {
                Some(roster_fallback) if roster_fallback == name => NamedBy::Roster,
                _ => NamedBy::Call,
            };
            Some((name.as_str(), named_by))
        }
        // A resumed session leaves the roster's fallback out, too.
        FallbackChoice::Roster if request.resume.is_none() => {
            agent.fallback.as_deref().map(|name| (name, NamedBy::Roster))
        }
        FallbackChoice::Roster | FallbackChoice::None => None,
    };
    // The fallback's own fallback isn't followed: a run switches agent once.
    if let Some((name, named_by)) = fallback {
        for route in roster.routes(name) {
            let role = RouteRole::Fallback {
                of: agent.name.clone(),
                named_by,
            };
            routes.push(stored(roster, route, &settings.env).map_err(unset(role))?);
        }
    }

    let cwd = request.cwd.canonicalize().map_err(|e| PlanError::BadCwd {
        cwd: request.cwd.clone(),
        why: e.to_string(),
    })?;
    if !cwd.is_dir() {
        return Err(PlanError::BadCwd {
            cwd,
            why: "it isn't a directory".into(),
        });
    }
    if request.worktree {
        worktree::branchable(&cwd).map_err(PlanError::Worktree)?;
    }
    Ok(NewRun {
        agent: agent.name.clone(),
        routes,
        asked_model: request.model,
        asked_effort: request.effort,
        access: request.access,
        cwd,
        worktree: request.worktree,
        resume: request.resume,
        wait: request.wait,
    })
}

/// The routes of `agent`, one of the roster's, that the run may take, in
/// account order: at least one.
fn own_routes<'a>(roster: &'a Roster, agent: &Agent, request: &RunRequest) -> Result<Vec<&'a Route>, PlanError> {
    let agent = &agent.name;
    let mut routes = roster.routes(agent);
    if let Some(account) = &request.account {
        roster.find_account(account).map_err(PlanError::NoAccount)?;
        let offered_by = routes.iter().map(|route| route.account.clone()).collect();
        routes.retain(|route| &route.account == account);
        if routes.is_empty() {
            return Err(PlanError::AccountDoesntOffer {
                account: account.clone(),
                agent: agent.clone(),
                offered_by,
                turned_off: roster.turned_off_on(account, agent).cloned().map(Box::new),
            });
        }
    }
    if request.resume.is_some() && routes.len() > 1 {
        return Err(PlanError::ResumeNeedsAccount {
            agent: agent.clone(),
            accounts: routes.iter().map(|route| route.account.clone()).collect(),
        });
    }
    // A chosen model belongs to one route's harness.
    if request.model.is_some() {
        routes.truncate(1);
    }
    if let Some(effort) = request.effort {
        let takers: Vec<&Route> = routes
            .iter()
            .copied()
            .filter(|route| route.efforts().supports(effort))
            .collect();
        if takers.is_empty() {
            return Err(PlanError::EffortNotTaken {
                agent: agent.clone(),
                routes: routes
                    .iter()
                    .map(|route| RouteEfforts {
                        account: route.account.clone(),
                        harness: route.harness.clone(),
                        takes: route.efforts.clone(),
                    })
                    .collect(),
            });
        }
        routes = takers;
    }
    Ok(routes)
}

/// The route as the run keeps it, with its model's variables expanded, so a
/// missing variable is reported before anything starts and the record names
/// the model the harness really gets.
fn stored(roster: &Roster, route: &Route, env: &Env) -> Result<StoredRoute, UnsetVar> {
    let resolved = route.resolve(env)?;
    Ok(StoredRoute {
        model: resolved.model,
        ..StoredRoute::from((route, roster.account_of(route)))
    })
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "a test writes its fixtures straight to its own directory"
)]
mod tests {
    use super::*;
    use crate::harness::BuiltIn;
    use crate::settings::test_settings;
    use crate::vars::{NeededBy, VarGap};
    use std::path::Path;

    /// reader runs on two accounts, and falls back to writer, which falls
    /// back to checker.
    const ROSTER: &str = r#"
        [[catalog]]
        name = "reader"
        description = "A test agent"
        models = { claude = "example-model-30b", agy = "example-model-30b-agy" }
        efforts = { agy = ["low", "medium", "high"] }

        [[catalog]]
        name = "writer"
        description = "A test agent"
        models = { codex = "example-model-70b" }

        [[catalog]]
        name = "checker"
        description = "A test agent"
        models = { agy = "example-model-9b" }

        [[account]]
        name = "work"
        harness = "claude"
        agents = ["reader"]

        [[account]]
        name = "home"
        harness = "agy"
        agents = ["reader", "checker"]

        [[account]]
        name = "side"
        harness = "codex"
        agents = ["writer"]

        [fallbacks]
        reader = "writer"
        writer = "checker"
    "#;

    fn request(agent: &str, cwd: &Path) -> RunRequest {
        RunRequest {
            agent: agent.into(),
            cwd: cwd.to_path_buf(),
            model: None,
            effort: None,
            access: Access::ReadOnly,
            worktree: false,
            resume: None,
            account: None,
            fallback: FallbackChoice::Roster,
            wait: false,
        }
    }

    /// The agent and account of each route the run may take, in order.
    fn routes(run: &NewRun) -> Vec<(&str, &str)> {
        run.routes
            .iter()
            .map(|route| (route.agent.as_str(), route.account.as_str()))
            .collect()
    }

    #[test]
    fn an_asked_effort_keeps_only_the_agents_routes_that_take_it_and_errors_when_none_does() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(ROSTER);
        let asking = |effort| {
            plan(
                &roster,
                &settings,
                RunRequest {
                    effort: Some(effort),
                    fallback: FallbackChoice::None,
                    ..request("reader", dir.path())
                },
            )
        };

        let high = asking(Effort::High).unwrap();
        assert_eq!(routes(&high), [("reader", "work"), ("reader", "home")]);
        assert_eq!(high.asked_effort, Some(Effort::High));
        assert_eq!(
            routes(&asking(Effort::Max).unwrap()),
            [("reader", "work")],
            "reader's model doesn't take max in agy"
        );

        let none_takes_it = asking(Effort::Ultra).unwrap_err();
        use Effort::*;
        assert_eq!(
            none_takes_it,
            PlanError::EffortNotTaken {
                agent: "reader".into(),
                routes: vec![
                    RouteEfforts {
                        account: "work".into(),
                        harness: BuiltIn::Claude.into(),
                        takes: vec![Low, Medium, High, Xhigh, Max],
                    },
                    RouteEfforts {
                        account: "home".into(),
                        harness: BuiltIn::Agy.into(),
                        takes: vec![Low, Medium, High],
                    },
                ],
            }
        );
        assert_eq!(
            none_takes_it.to_string(),
            "reader takes effort low, medium, high, xhigh, max in Claude Code on the work account, and effort low, \
             medium, high in Antigravity on the home account"
        );
    }

    #[test]
    fn a_chosen_model_keeps_only_the_first_route() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(ROSTER);
        let run = plan(
            &roster,
            &settings,
            RunRequest {
                model: Some("example-model-90b".into()),
                fallback: FallbackChoice::None,
                ..request("reader", dir.path())
            },
        )
        .unwrap();
        assert_eq!(
            routes(&run),
            [("reader", "work")],
            "the model is one of claude's, which the agy route can't run"
        );
        assert_eq!(run.asked_model.as_deref(), Some("example-model-90b"));
    }

    #[test]
    fn a_blank_model_or_session_the_call_names_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(ROSTER);
        for blank in ["", " "] {
            let refused = plan(
                &roster,
                &settings,
                RunRequest {
                    model: Some(blank.into()),
                    ..request("reader", dir.path())
                },
            );
            assert_eq!(refused.unwrap_err(), PlanError::Blank(Blank::Model), "{blank:?}");
            let refused = plan(
                &roster,
                &settings,
                RunRequest {
                    resume: Some(blank.into()),
                    account: Some("work".into()),
                    ..request("reader", dir.path())
                },
            );
            assert_eq!(refused.unwrap_err(), PlanError::Blank(Blank::Resume), "{blank:?}");
        }
    }

    #[test]
    fn a_resumed_session_runs_on_the_account_the_call_names() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(ROSTER);
        let resuming = |account: Option<&str>| {
            plan(
                &roster,
                &settings,
                RunRequest {
                    resume: Some("session-1".into()),
                    account: account.map(String::from),
                    ..request("reader", dir.path())
                },
            )
        };
        assert_eq!(
            resuming(None).unwrap_err(),
            PlanError::ResumeNeedsAccount {
                agent: "reader".into(),
                accounts: vec!["work".into(), "home".into()],
            }
        );
        assert_eq!(routes(&resuming(Some("home")).unwrap()), [("reader", "home")]);
        assert_eq!(
            resuming(Some("side")).unwrap_err(),
            PlanError::AccountDoesntOffer {
                account: "side".into(),
                agent: "reader".into(),
                offered_by: vec!["work".into(), "home".into()],
                turned_off: None,
            }
        );
    }

    #[test]
    fn an_account_that_doesnt_exist_is_told_apart_from_one_that_doesnt_offer_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(ROSTER);
        let on = |agent: &str, account: &str| {
            let request = RunRequest {
                account: Some(account.into()),
                ..request(agent, dir.path())
            };
            let refused = plan(&roster, &settings, request).unwrap_err();
            (refused.kind(), refused.to_string())
        };
        assert_eq!(
            on("reader", "nope"),
            (
                "no_such_account",
                "there's no account `nope`; the accounts are work, home and side".into()
            )
        );
        assert_eq!(
            on("reader", "side"),
            (
                "account_doesnt_offer",
                "the side account doesn't offer reader; the work and home accounts do".into()
            )
        );
        assert_eq!(
            on("writer", "work"),
            (
                "account_doesnt_offer",
                "the work account doesn't offer writer; the side account does".into()
            )
        );
    }

    #[test]
    fn a_fallbacks_routes_come_after_the_agents_own_and_its_own_fallback_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(ROSTER);
        let run = plan(&roster, &settings, request("reader", dir.path())).unwrap();
        assert_eq!(
            routes(&run),
            [("reader", "work"), ("reader", "home"), ("writer", "side")],
            "writer's fallback, checker, isn't reader's"
        );

        let picked = RunRequest {
            fallback: FallbackChoice::Agent("checker".into()),
            ..request("reader", dir.path())
        };
        assert_eq!(
            routes(&plan(&roster, &settings, picked).unwrap()),
            [("reader", "work"), ("reader", "home"), ("checker", "home")],
            "the call's fallback replaces the roster's"
        );
    }

    #[test]
    fn an_agent_cant_fall_back_to_itself_from_the_roster_or_from_the_call() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(ROSTER);
        let falling_back_to = |name: &str| {
            let request = RunRequest {
                fallback: FallbackChoice::Agent(name.into()),
                ..request("reader", dir.path())
            };
            match plan(&roster, &settings, request) {
                Err(PlanError::Fallback { agent, error }) => (agent, error),
                other => panic!("not a fallback error: {other:?}"),
            }
        };
        assert_eq!(
            falling_back_to("reader"),
            ("reader".into(), roster.check_fallback("reader", "reader").unwrap_err())
        );
        assert_eq!(roster.check_fallback("reader", "reader"), Err(FallbackError::ItSelf));
        assert_eq!(
            falling_back_to("nope"),
            ("reader".into(), roster.check_fallback("reader", "nope").unwrap_err())
        );
        assert_eq!(
            roster.check_fallback("reader", "nope"),
            Err(FallbackError::NoAgent(NoAgent::Unknown {
                name: "nope".into(),
                known: vec!["reader".into(), "checker".into(), "writer".into()],
            }))
        );
    }

    #[test]
    fn an_agent_no_account_offers_is_refused_as_not_offered() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(&format!(
            "{ROSTER}\n[[catalog]]\nname = \"spare\"\ndescription = \"A test agent\"\nmodels = {{ agy = \"m\" }}\n"
        ));
        let not_offered = NoAgent::NotOffered {
            name: "spare".into(),
            harnesses: vec!["agy".into()],
        };
        let refused = plan(&roster, &settings, request("spare", dir.path())).unwrap_err();
        assert_eq!(refused, PlanError::NoAgent(not_offered.clone()));
        assert_eq!(refused.kind(), "not_offered");
        let request = RunRequest {
            fallback: FallbackChoice::Agent("spare".into()),
            ..request("reader", dir.path())
        };
        let refused = plan(&roster, &settings, request).unwrap_err();
        assert_eq!(
            refused,
            PlanError::Fallback {
                agent: "reader".into(),
                error: FallbackError::NoAgent(not_offered),
            }
        );
        assert_eq!(refused.kind(), "fallback_not_offered");
    }

    #[test]
    fn an_agent_or_account_the_roster_turned_off_is_refused_as_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(
            r#"
            [[catalog]]
            name = "reader"
            description = "A test agent"
            models = { claude = "example-model-30b", agy = "example-model-30b-agy" }

            [[catalog]]
            name = "writer"
            description = "A test agent"
            models = { codex = "example-model-70b" }

            [[catalog]]
            name = "checker"
            description = "A test agent"
            models = { agy = "example-model-9b" }

            [[account]]
            name = "work"
            harness = "claude"
            agents = ["reader"]

            [[account]]
            name = "home"
            enabled = false
            harness = "agy"
            agents = ["reader", "checker"]

            [[account]]
            name = "side"
            harness = "codex"
            agents = ["writer"]
            disabled_agents = ["writer"]

            [[account]]
            name = "lab"
            harness = "claude"
            agents = ["reader"]
            disabled_agents = ["reader"]
            "#,
        );
        let refused = |request| {
            let refused = plan(&roster, &settings, request).unwrap_err();
            (refused.kind(), refused.to_string())
        };
        assert_eq!(
            refused(request("checker", dir.path())),
            (
                "turned_off",
                "agent `checker` is turned off by `enabled = false` on account `home` in built-in roster".into()
            )
        );
        assert_eq!(
            refused(RunRequest {
                fallback: FallbackChoice::Agent("writer".into()),
                ..request("reader", dir.path())
            }),
            (
                "fallback_turned_off",
                "reader can't fall back to `writer`, which is turned off by `disabled_agents` on account `side` in \
                 built-in roster"
                    .into()
            )
        );
        assert_eq!(
            refused(RunRequest {
                account: Some("home".into()),
                ..request("reader", dir.path())
            }),
            (
                "account_turned_off",
                "account `home` is turned off by `enabled = false` in built-in roster".into()
            )
        );
        assert_eq!(
            refused(RunRequest {
                account: Some("lab".into()),
                ..request("reader", dir.path())
            }),
            (
                "turned_off_on_account",
                "reader is turned off by `disabled_agents` on account `lab` in built-in roster; the work account \
                 offers it"
                    .into()
            )
        );
    }

    #[test]
    fn a_resumed_session_never_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(ROSTER);
        let resumed = |fallback| RunRequest {
            resume: Some("session-1".into()),
            fallback,
            ..request("writer", dir.path())
        };
        let run = plan(&roster, &settings, resumed(FallbackChoice::Roster)).unwrap();
        assert_eq!(
            routes(&run),
            [("writer", "side")],
            "checker's harness couldn't continue the session"
        );
        assert_eq!(
            plan(&roster, &settings, resumed(FallbackChoice::Agent("checker".into()))).unwrap_err(),
            PlanError::FallbackWithResume
        );
        let two_accounts = RunRequest {
            resume: Some("session-1".into()),
            fallback: FallbackChoice::Agent("writer".into()),
            ..request("reader", dir.path())
        };
        assert_eq!(
            plan(&roster, &settings, two_accounts).unwrap_err(),
            PlanError::FallbackWithResume,
            "refused before the run is asked which account its session is on"
        );
    }

    #[test]
    fn a_call_cant_both_name_a_fallback_and_refuse_one() {
        assert_eq!(
            FallbackChoice::from_options(Some("writer".into()), true),
            Err(PlanError::FallbackAndNoFallback)
        );
        assert_eq!(
            FallbackChoice::from_options(None, false),
            Ok(FallbackChoice::Roster),
            "a call that says nothing gets the roster's fallback"
        );
    }

    #[test]
    fn a_worker_at_the_depth_limit_cant_start_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let roster = Roster::from_test_toml(ROSTER);
        let at_depth = |depth| {
            let settings = Settings {
                depth,
                ..test_settings(dir.path()).0
            };
            plan(&roster, &settings, request("writer", dir.path())).map(|_| ())
        };
        assert_eq!(at_depth(MAX_DEPTH - 1), Ok(()));
        assert_eq!(at_depth(MAX_DEPTH), Err(PlanError::TooDeep { depth: MAX_DEPTH }));
    }

    #[test]
    fn a_run_cant_start_inside_codexs_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let roster = Roster::from_test_toml(ROSTER);
        let settings = Settings {
            in_codex_sandbox: true,
            ..test_settings(dir.path()).0
        };
        assert_eq!(
            plan(&roster, &settings, request("writer", dir.path())).unwrap_err(),
            PlanError::InCodexSandbox
        );
    }

    #[test]
    fn a_worktree_needs_a_write_run() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(ROSTER);
        let in_a_worktree = |access, resume: Option<&str>| {
            let request = RunRequest {
                worktree: true,
                access,
                resume: resume.map(String::from),
                ..request("writer", dir.path())
            };
            plan(&roster, &settings, request).unwrap_err()
        };
        assert_eq!(in_a_worktree(Access::ReadOnly, None), PlanError::WorktreeNeedsWrite);
        assert_eq!(
            in_a_worktree(Access::Write, Some("session-1")),
            PlanError::WorktreeWithResume,
            "a session continues where it ran"
        );
    }

    #[test]
    fn a_route_that_needs_an_unset_variable_says_how_to_run_without_it() {
        let roster = Roster::from_test_toml(
            r#"
            [[account]]
            name = "first"
            harness = "claude"
            [[account.agent]]
            name = "lab"
            model = "$FIRST_MODEL"
            description = "A test agent"

            [[account]]
            name = "second"
            harness = "codex"
            [[account.agent]]
            name = "lab"
            model = "$SECOND_MODEL"
            description = "A test agent"
            [[account.agent]]
            name = "spare"
            model = "$SPARE_MODEL"
            description = "A test agent"
            [[account.agent]]
            name = "other"
            model = "$OTHER_MODEL"
            description = "A test agent"

            [fallbacks]
            lab = "spare"
        "#,
        );
        let dir = tempfile::tempdir().unwrap();
        let with = |set: &[&str], fallback: FallbackChoice| {
            let settings = Settings {
                env: Env::from_pairs(set.iter().map(|name| (*name, "example-model-30b"))),
                ..test_settings(dir.path()).0
            };
            let request = RunRequest {
                fallback,
                ..request("lab", dir.path())
            };
            plan(&roster, &settings, request)
        };
        let unset = |set: &[&str], fallback: FallbackChoice| match with(set, fallback) {
            Err(error @ PlanError::UnsetVar(_)) => error.to_string(),
            other => panic!("not an unset variable: {other:?}"),
        };

        assert_eq!(
            unset(&[], FallbackChoice::Roster),
            "`lab` on the first account needs $FIRST_MODEL, which isn't set"
        );
        assert_eq!(
            unset(&["FIRST_MODEL"], FallbackChoice::Roster),
            "`lab` on the second account needs $SECOND_MODEL, which isn't set; --account first runs without that \
             route"
        );
        let own = ["FIRST_MODEL", "SECOND_MODEL"];
        assert_eq!(
            unset(&own, FallbackChoice::Roster),
            "`spare` on the second account needs $SPARE_MODEL, which isn't set; it's lab's fallback, so \
             --no-fallback runs without it"
        );
        assert_eq!(
            unset(&own, FallbackChoice::Agent("spare".into())),
            "`spare` on the second account needs $SPARE_MODEL, which isn't set; it's lab's fallback, so \
             --no-fallback runs without it",
            "leaving out a call's fallback that the roster gives too would pick it again"
        );
        let with_spare = ["FIRST_MODEL", "SECOND_MODEL", "SPARE_MODEL"];
        assert_eq!(
            unset(&with_spare, FallbackChoice::Agent("other".into())),
            "`other` on the second account needs $OTHER_MODEL, which isn't set; it's lab's fallback, so leave out \
             --fallback to run without it"
        );
        assert!(with(&with_spare, FallbackChoice::Roster).is_ok());
        let run = with(&own, FallbackChoice::None).unwrap();
        assert_eq!(
            run.routes.iter().map(|r| r.model.as_str()).collect::<Vec<_>>(),
            ["example-model-30b", "example-model-30b"],
            "the run keeps the models its harnesses get"
        );
    }

    #[test]
    fn a_refusal_for_an_mcp_host_names_the_tools_arguments_not_the_commands_flags() {
        let unset = |role| {
            PlanError::UnsetVar(Box::new(Unset {
                var: UnsetVar {
                    name: "LAB_MODEL".into(),
                    needed_by: NeededBy::route("lab", "second"),
                    gap: VarGap::Unset,
                },
                role,
            }))
        };
        let fallback = |named_by| RouteRole::Fallback {
            of: "reader".into(),
            named_by,
        };
        let refusals = [
            PlanError::InCodexSandbox,
            PlanError::TooDeep { depth: MAX_DEPTH },
            PlanError::NoAgent(NoAgent::Unknown {
                name: "nope".into(),
                known: vec!["reader".into()],
            }),
            PlanError::NoAgent(NoAgent::NotOffered {
                name: "spare".into(),
                harnesses: vec!["agy".into()],
            }),
            PlanError::NoAccount(NoAccount::Unknown {
                name: "nope".into(),
                known: vec!["work".into()],
            }),
            PlanError::AccountDoesntOffer {
                account: "side".into(),
                agent: "reader".into(),
                offered_by: vec!["work".into()],
                turned_off: None,
            },
            PlanError::ResumeNeedsAccount {
                agent: "reader".into(),
                accounts: vec!["work".into(), "home".into()],
            },
            PlanError::EffortNotTaken {
                agent: "reader".into(),
                routes: vec![RouteEfforts {
                    account: "home".into(),
                    harness: BuiltIn::Agy.into(),
                    takes: vec![Effort::Low],
                }],
            },
            PlanError::CantResume {
                agent: "reader".into(),
                harness: BuiltIn::Agy.into(),
            },
            PlanError::Fallback {
                agent: "reader".into(),
                error: FallbackError::ItSelf,
            },
            unset(RouteRole::First),
            unset(RouteRole::Later {
                first_account: "first".into(),
            }),
            unset(fallback(NamedBy::Call)),
            unset(fallback(NamedBy::Roster)),
            PlanError::Blank(Blank::Model),
            PlanError::Blank(Blank::Resume),
            PlanError::WorktreeNeedsWrite,
            PlanError::WorktreeWithResume,
            PlanError::Worktree(CantBranch::NotInARepo { cwd: "/work".into() }),
            PlanError::Worktree(CantBranch::NoCommit { repo: "/work".into() }),
            PlanError::Worktree(CantBranch::Git("can't run git".into())),
            PlanError::FallbackWithResume,
            PlanError::FallbackAndNoFallback,
            PlanError::EmptyTask,
            PlanError::BadCwd {
                cwd: "/work".into(),
                why: "it isn't a directory".into(),
            },
        ];
        for refusal in &refusals {
            assert_eq!(refusal.message_for(None), refusal.to_string());
            let for_codex = refusal.message_for(Some("Codex"));
            assert!(!for_codex.contains("--"), "{for_codex}");
        }

        let both = |refusal: &PlanError| (refusal.to_string(), refusal.message_for(Some("Codex")));
        assert_eq!(
            both(&PlanError::WorktreeNeedsWrite),
            (
                "--worktree needs --write: brigade commits the run's changes on the worktree's branch".into(),
                "`worktree` needs `write`: brigade commits the run's changes on the worktree's branch".into()
            )
        );
        assert_eq!(
            both(&PlanError::Blank(Blank::Model)),
            (
                "--model is blank; leave it out to run the agent's own model".into(),
                "`model` is blank; leave it out to run the agent's own model".into()
            )
        );
        assert_eq!(
            both(&PlanError::Blank(Blank::Resume)),
            (
                "--resume is blank; leave it out to start a new session".into(),
                "`resume` is blank; leave it out to start a new session".into()
            )
        );
        assert_eq!(
            both(&PlanError::FallbackAndNoFallback),
            (
                "--fallback and --no-fallback can't go together".into(),
                "`fallback` and `no_fallback` can't go together".into()
            )
        );
        assert_eq!(
            both(&unset(RouteRole::Later {
                first_account: "first".into(),
            })),
            (
                "`lab` on the second account needs $LAB_MODEL, which isn't set; --account first runs without that \
                 route"
                    .into(),
                "`lab` on the second account needs $LAB_MODEL, which isn't set in the environment Codex gave \
                 brigade's MCP server, so write the value into the roster; `\"account\": \"first\"` runs without \
                 that route"
                    .into()
            )
        );
    }

    #[test]
    fn a_task_is_trimmed_and_an_empty_one_refused() {
        assert_eq!(task(" \n"), Err(PlanError::EmptyTask));
        assert_eq!(task("  find the bug\n").unwrap().as_str(), "find the bug");
    }

    #[test]
    fn a_run_needs_a_directory_to_run_in() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(ROSTER);
        let running_in = |cwd: &Path| plan(&roster, &settings, request("writer", cwd)).map(|run| run.cwd);
        let here = dir.path().canonicalize().unwrap();
        assert_eq!(running_in(&dir.path().join(".")), Ok(here.clone()));

        std::fs::write(dir.path().join("notes.txt"), "").unwrap();
        assert_eq!(
            running_in(&dir.path().join("./notes.txt")),
            Err(PlanError::BadCwd {
                cwd: here.join("notes.txt"),
                why: "it isn't a directory".into(),
            }),
            "named by the path it resolves to"
        );
        assert!(
            matches!(running_in(&dir.path().join("gone")), Err(PlanError::BadCwd { .. })),
            "a directory that isn't there"
        );
    }

    #[test]
    fn a_worktree_needs_a_repo_with_a_commit_that_has_the_directory_it_runs_in() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = test_settings(dir.path());
        let roster = Roster::from_test_toml(ROSTER);
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let repo = repo.canonicalize().unwrap();
        let in_a_worktree_from = |cwd: &Path| {
            let request = RunRequest {
                worktree: true,
                access: Access::Write,
                ..request("writer", cwd)
            };
            plan(&roster, &settings, request).map(|run| run.worktree)
        };
        let git = |args: &[&str]| {
            let done = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
        };

        assert_eq!(
            in_a_worktree_from(&repo),
            Err(PlanError::Worktree(CantBranch::NotInARepo { cwd: repo.clone() }))
        );
        git(&["init", "-q", "-b", "main"]);
        assert_eq!(
            in_a_worktree_from(&repo),
            Err(PlanError::Worktree(CantBranch::NoCommit { repo: repo.clone() }))
        );
        git(&["commit", "-q", "--allow-empty", "-m", "start"]);
        assert_eq!(in_a_worktree_from(&repo), Ok(true));

        let deep = repo.join("sub/deep");
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(
            in_a_worktree_from(&deep),
            Err(PlanError::Worktree(CantBranch::NotInHead { cwd: deep.clone() })),
            "a directory HEAD doesn't have, which the worktree wouldn't have either"
        );
        std::fs::write(deep.join("file.txt"), "x").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "add deep"]);
        assert_eq!(in_a_worktree_from(&deep), Ok(true));
    }
}
