//! Planning a run: from what a caller asks for to the run `runs::start`
//! starts. The rules for which routes a run may take, and every reason to
//! refuse one before anything starts, are here, so the CLI and anything else
//! that starts runs share them.

use crate::access::Access;
use crate::effort::Effort;
use crate::harness::Harness;
use crate::roster::{Agent, FallbackError, NoAccount, NoAgent, Roster, Route, Routes, TurnOff};
use crate::runs::{NewRun, StoredRoute, Task};
use crate::settings::{MAX_DEPTH, Settings};
use crate::vars::{Env, UnsetVar, is_blank};
use crate::worktree::{self, CantBranch};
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
    EmptyTask,
    BadCwd {
        cwd: PathBuf,
        why: String,
    },
}

impl From<Box<Unset>> for PlanError {
    fn from(unset: Box<Unset>) -> PlanError {
        PlanError::UnsetVar(unset)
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
    pub agent: String,
    pub account: String,
    pub var: UnsetVar,
    /// What the route is to the run.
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
    let own = own_routes(roster, agent, &request)?;
    let harness = &own.first.harness;
    let routes = planned(roster, agent, &settings.env, own, || {
        if request.resume.is_some() && !harness.can_resume() {
            return Err(PlanError::CantResume {
                agent: agent.name.clone(),
                harness: harness.clone(),
            });
        }
        asked_fallback(roster, agent, &request)
    })?;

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

/// The routes a run of `agent`, one of the roster's, tries when the call gives
/// no options, or why it's refused. `plan` has the same answer for that call,
/// once the caller and the directory allow a run at all.
pub fn bare(roster: &Roster, agent: &Agent, env: &Env) -> Result<Vec<StoredRoute>, Box<Unset>> {
    planned(roster, agent, env, agent.routes.as_ref(), || {
        Ok(roster_fallback(roster, agent))
    })
}

/// The routes a run of `agent` tries, in order: its `own`, then its
/// fallback's. The run is refused when any of them needs a variable that isn't
/// set, and the first that does says why. `fallback` is asked for only once
/// every route of the agent's own has what it needs.
fn planned<'a, E: From<Box<Unset>>>(
    roster: &'a Roster,
    agent: &Agent,
    env: &Env,
    own: Routes<&Route>,
    fallback: impl FnOnce() -> Result<Option<(&'a Agent, NamedBy)>, E>,
) -> Result<Vec<StoredRoute>, E> {
    let first = own.first;
    let mut routes = vec![stored(roster, first, env, RouteRole::First)?];
    for route in own.rest {
        let role = RouteRole::Later {
            first_account: first.account.clone(),
        };
        routes.push(stored(roster, route, env, role)?);
    }
    // The fallback's own fallback isn't followed: a run switches agent once.
    if let Some((fallback, named_by)) = fallback()? {
        for route in fallback.routes.iter() {
            let role = RouteRole::Fallback {
                of: agent.name.clone(),
                named_by,
            };
            routes.push(stored(roster, route, env, role)?);
        }
    }
    Ok(routes)
}

fn roster_fallback<'a>(roster: &'a Roster, agent: &Agent) -> Option<(&'a Agent, NamedBy)> {
    let fallback = roster.agent(agent.fallback.as_deref()?)?;
    Some((fallback, NamedBy::Roster))
}

/// The fallback the run may switch to, and where it was named.
fn asked_fallback<'a>(
    roster: &'a Roster,
    agent: &Agent,
    request: &RunRequest,
) -> Result<Option<(&'a Agent, NamedBy)>, PlanError> {
    match &request.fallback {
        FallbackChoice::Agent(name) => {
            let fallback = roster
                .check_fallback(&agent.name, name)
                .map_err(|error| PlanError::Fallback {
                    agent: agent.name.clone(),
                    error,
                })?;
            let named_by = match agent.fallback.as_deref() {
                Some(roster_fallback) if roster_fallback == name => NamedBy::Roster,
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
fn own_routes<'a>(roster: &Roster, agent: &'a Agent, request: &RunRequest) -> Result<Routes<&'a Route>, PlanError> {
    let mut routes = agent.routes.as_ref();
    if let Some(account) = &request.account {
        roster.find_account(account).map_err(PlanError::NoAccount)?;
        routes = routes
            .filter(|route| &route.account == account)
            .ok_or_else(|| PlanError::AccountDoesntOffer {
                account: account.clone(),
                agent: agent.name.clone(),
                offered_by: agent.routes.iter().map(|route| route.account.clone()).collect(),
                turned_off: roster.turned_off_on(account, &agent.name).cloned().map(Box::new),
            })?;
    }
    if request.resume.is_some() && !routes.rest.is_empty() {
        return Err(PlanError::ResumeNeedsAccount {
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
        .ok_or_else(|| PlanError::EffortNotTaken {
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

/// The route as the run keeps it, with its model's variables expanded, so a
/// missing variable is reported before anything starts and the record names
/// the model the harness really gets.
fn stored(roster: &Roster, route: &Route, env: &Env, role: RouteRole) -> Result<StoredRoute, Box<Unset>> {
    let resolved = route.resolve(env).map_err(|var| Unset {
        agent: route.agent.clone(),
        account: route.account.clone(),
        var,
        role,
    })?;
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
    use crate::fixtures::{git, settings};
    use crate::harness::BuiltIn;
    use crate::roster::{Origin, Switch};
    use crate::roster_file;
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

    /// Every route needs a variable of its own: lab's on two accounts, and
    /// those of spare, which it falls back to, and of other.
    const NEEDS_VARIABLES: &str = r#"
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
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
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

        use Effort::*;
        assert_eq!(
            asking(Ultra).unwrap_err(),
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
    }

    #[test]
    fn a_chosen_model_keeps_only_the_first_route() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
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
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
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
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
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
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
        let on = |agent: &str, account: &str| {
            let request = RunRequest {
                account: Some(account.into()),
                ..request(agent, dir.path())
            };
            plan(&roster, &settings, request).unwrap_err()
        };
        assert_eq!(
            on("reader", "nope"),
            PlanError::NoAccount(NoAccount::Unknown {
                name: "nope".into(),
                known: vec!["work".into(), "home".into(), "side".into()],
            })
        );
        assert_eq!(
            on("writer", "work"),
            PlanError::AccountDoesntOffer {
                account: "work".into(),
                agent: "writer".into(),
                offered_by: vec!["side".into()],
                turned_off: None,
            }
        );
    }

    #[test]
    fn a_fallbacks_routes_come_after_the_agents_own_and_its_own_fallback_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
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
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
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
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(
            &format!(
                "{ROSTER}\n[[catalog]]\nname = \"spare\"\ndescription = \"A test agent\"\nmodels = {{ agy = \"m\" }}\n"
            ),
            None,
        )
        .unwrap();
        let not_offered = NoAgent::NotOffered {
            name: "spare".into(),
            harnesses: vec!["agy".into()],
        };
        let refused = plan(&roster, &settings, request("spare", dir.path())).unwrap_err();
        assert_eq!(refused, PlanError::NoAgent(not_offered.clone()));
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
    }

    #[test]
    fn an_agent_or_account_the_roster_turned_off_is_refused_as_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(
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
            None,
        )
        .unwrap();
        let refused = |request| plan(&roster, &settings, request).unwrap_err();
        let on = |account: &str, by| TurnOff {
            account: account.into(),
            by,
            origin: Origin::BuiltIn,
        };
        assert_eq!(
            refused(request("checker", dir.path())),
            PlanError::NoAgent(NoAgent::TurnedOff {
                name: "checker".into(),
                by: vec![on("home", Switch::Enabled)],
            })
        );
        assert_eq!(
            refused(RunRequest {
                fallback: FallbackChoice::Agent("writer".into()),
                ..request("reader", dir.path())
            }),
            PlanError::Fallback {
                agent: "reader".into(),
                error: FallbackError::NoAgent(NoAgent::TurnedOff {
                    name: "writer".into(),
                    by: vec![on("side", Switch::DisabledAgents)],
                }),
            }
        );
        assert_eq!(
            refused(RunRequest {
                account: Some("home".into()),
                ..request("reader", dir.path())
            }),
            PlanError::NoAccount(NoAccount::TurnedOff {
                name: "home".into(),
                origin: Origin::BuiltIn,
            })
        );
        assert_eq!(
            refused(RunRequest {
                account: Some("lab".into()),
                ..request("reader", dir.path())
            }),
            PlanError::AccountDoesntOffer {
                account: "lab".into(),
                agent: "reader".into(),
                offered_by: vec!["work".into()],
                turned_off: Some(Box::new(on("lab", Switch::DisabledAgents))),
            }
        );
    }

    #[test]
    fn a_resumed_session_never_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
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
    fn a_worker_at_the_depth_limit_cant_start_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
        let at_depth = |depth| {
            let (mut settings, _) = settings(dir.path());
            settings.depth = depth;
            plan(&roster, &settings, request("writer", dir.path())).map(|_| ())
        };
        assert_eq!(at_depth(MAX_DEPTH - 1), Ok(()));
        assert_eq!(at_depth(MAX_DEPTH), Err(PlanError::TooDeep { depth: MAX_DEPTH }));
    }

    #[test]
    fn a_run_cant_start_inside_codexs_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
        let (mut settings, _) = settings(dir.path());
        settings.in_codex_sandbox = true;
        assert_eq!(
            plan(&roster, &settings, request("writer", dir.path())).unwrap_err(),
            PlanError::InCodexSandbox
        );
    }

    #[test]
    fn a_worktree_needs_a_write_run() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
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
    fn a_route_that_needs_an_unset_variable_is_refused_with_what_it_is_to_the_run() {
        let roster = roster_file::from_toml(NEEDS_VARIABLES, None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let with = |set: &[&str], fallback: FallbackChoice| {
            let (mut settings, _) = settings(dir.path());
            settings.env = Env::from_pairs(set.iter().map(|name| (*name, "example-model-30b")));
            let request = RunRequest {
                fallback,
                ..request("lab", dir.path())
            };
            plan(&roster, &settings, request)
        };
        let unset = |set: &[&str], fallback: FallbackChoice| match with(set, fallback) {
            Err(PlanError::UnsetVar(unset)) => (unset.var.name, unset.role),
            other => panic!("not an unset variable: {other:?}"),
        };

        assert_eq!(
            unset(&[], FallbackChoice::Roster),
            ("FIRST_MODEL".into(), RouteRole::First)
        );
        assert_eq!(
            unset(&["FIRST_MODEL"], FallbackChoice::Roster),
            (
                "SECOND_MODEL".into(),
                RouteRole::Later {
                    first_account: "first".into(),
                }
            )
        );
        let own = ["FIRST_MODEL", "SECOND_MODEL"];
        let labs_fallback = |named_by| RouteRole::Fallback {
            of: "lab".into(),
            named_by,
        };
        assert_eq!(
            unset(&own, FallbackChoice::Roster),
            ("SPARE_MODEL".into(), labs_fallback(NamedBy::Roster))
        );
        assert_eq!(
            unset(&own, FallbackChoice::Agent("spare".into())),
            ("SPARE_MODEL".into(), labs_fallback(NamedBy::Roster)),
            "leaving out a call's fallback that the roster gives too would pick it again"
        );
        let with_spare = ["FIRST_MODEL", "SECOND_MODEL", "SPARE_MODEL"];
        assert_eq!(
            unset(&with_spare, FallbackChoice::Agent("other".into())),
            ("OTHER_MODEL".into(), labs_fallback(NamedBy::Call))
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
    fn a_bare_run_is_planned_or_refused_as_a_call_with_no_options_is() {
        let roster = roster_file::from_toml(NEEDS_VARIABLES, None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let variables = ["FIRST_MODEL", "SECOND_MODEL", "SPARE_MODEL", "OTHER_MODEL"];
        for lacking in [None].into_iter().chain(variables.map(Some)) {
            let set = variables.into_iter().filter(|name| Some(*name) != lacking);
            let (mut settings, _) = settings(dir.path());
            settings.env = Env::from_pairs(set.map(|name| (name, "example-model-30b")));
            for agent in roster.agents() {
                let called = plan(&roster, &settings, request(&agent.name, dir.path()));
                assert_eq!(
                    bare(&roster, agent, &settings.env).map_err(PlanError::from),
                    called.map(|run| run.routes),
                    "{} without {lacking:?}",
                    agent.name
                );
            }
        }
    }

    #[test]
    fn a_task_is_trimmed_and_an_empty_one_refused() {
        assert_eq!(task(" \n"), Err(PlanError::EmptyTask));
        assert_eq!(task("  find the bug\n").unwrap().as_str(), "find the bug");
    }

    #[test]
    fn a_run_needs_a_directory_to_run_in() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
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
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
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
        assert_eq!(
            in_a_worktree_from(&repo),
            Err(PlanError::Worktree(CantBranch::NotInARepo { cwd: repo.clone() }))
        );
        git(&repo, &["init", "-q", "-b", "main"]);
        assert_eq!(
            in_a_worktree_from(&repo),
            Err(PlanError::Worktree(CantBranch::NoCommit { repo: repo.clone() }))
        );
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "start"]);
        assert_eq!(in_a_worktree_from(&repo), Ok(true));

        let deep = repo.join("sub/deep");
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(
            in_a_worktree_from(&deep),
            Err(PlanError::Worktree(CantBranch::NotInHead { cwd: deep.clone() })),
            "a directory HEAD doesn't have, which the worktree wouldn't have either"
        );
        std::fs::write(deep.join("file.txt"), "x").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "add deep"]);
        assert_eq!(in_a_worktree_from(&deep), Ok(true));
    }
}
