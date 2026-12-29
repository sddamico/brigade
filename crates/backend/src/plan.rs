//! Planning a run: from what a caller asks for to the run `runs::start`
//! starts. Every reason to refuse one before anything starts comes out of
//! here, the domain's among them, so the CLI and anything else that starts
//! runs share them.

use crate::runs::{NewRun, StoredRoute, Task};
use crate::settings::{MAX_DEPTH, Settings};
use crate::worktree::{self, CantBranch};
use brigade_domain::access::Access;
use brigade_domain::effort::Effort;
use brigade_domain::plan::{FallbackChoice, PlannedRoute, Refusal, Request, routes};
use brigade_domain::roster::Roster;
use std::path::PathBuf;

/// What a caller asks for when it starts a run, but for the task, which
/// `task` checks: a caller may only read it once it knows the run can start.
pub struct RunRequest {
    /// As the caller typed it, like `account` and the fallback.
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

impl RunRequest {
    fn options(&self) -> Request<'_> {
        Request {
            agent: &self.agent,
            model: self.model.as_deref(),
            effort: self.effort,
            access: self.access,
            worktree: self.worktree,
            resume: self.resume.as_deref(),
            account: self.account.as_deref(),
            fallback: &self.fallback,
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
    /// Over the options the call gives.
    Refused(Refusal),
    /// The run asked for a worktree where there is nothing to make one from.
    Worktree(CantBranch),
    EmptyTask,
    BadCwd {
        cwd: PathBuf,
        why: String,
    },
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
    let (agent, planned) = routes(roster, &settings.env, &request.options()).map_err(PlanError::Refused)?;
    let routes = planned.into_iter().map(|planned| stored(roster, planned)).collect();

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
    // run.json couldn't hold it.
    if cwd.to_str().is_none() {
        return Err(PlanError::BadCwd {
            cwd,
            why: "its path isn't valid UTF-8".into(),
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

/// The route as the run keeps it. Only its model's variables are expanded, so
/// a credential its env or args take from one is never written to run.json.
fn stored(roster: &Roster, PlannedRoute { route, resolved }: PlannedRoute<'_>) -> StoredRoute {
    StoredRoute {
        model: resolved.model,
        ..StoredRoute::from((route, roster.account_of(route)))
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "a test writes its fixtures straight to its own directory"
)]
mod tests {
    use super::*;
    use crate::fixtures::{git, named, settings};
    use crate::roster_file;
    use brigade_domain::harness::BuiltIn;
    use brigade_domain::plan::{Blank, NamedBy, RouteEfforts, RouteRole, bare};
    use brigade_domain::roster::{FallbackError, NoAccount, NoAgent, Origin, Switch, TurnOff};
    use brigade_domain::vars::Env;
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
            PlanError::Refused(Refusal::EffortNotTaken {
                agent: named("reader"),
                routes: vec![
                    RouteEfforts {
                        account: named("work"),
                        harness: BuiltIn::Claude.into(),
                        takes: vec![Low, Medium, High, Xhigh, Max],
                    },
                    RouteEfforts {
                        account: named("home"),
                        harness: BuiltIn::Agy.into(),
                        takes: vec![Low, Medium, High],
                    },
                ],
            })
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
            assert_eq!(
                refused.unwrap_err(),
                PlanError::Refused(Refusal::Blank(Blank::Model)),
                "{blank:?}"
            );
            let refused = plan(
                &roster,
                &settings,
                RunRequest {
                    resume: Some(blank.into()),
                    account: Some("work".into()),
                    ..request("reader", dir.path())
                },
            );
            assert_eq!(
                refused.unwrap_err(),
                PlanError::Refused(Refusal::Blank(Blank::Resume)),
                "{blank:?}"
            );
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
            PlanError::Refused(Refusal::ResumeNeedsAccount {
                agent: named("reader"),
                accounts: vec![named("work"), named("home")],
            })
        );
        assert_eq!(routes(&resuming(Some("home")).unwrap()), [("reader", "home")]);
        assert_eq!(
            resuming(Some("side")).unwrap_err(),
            PlanError::Refused(Refusal::AccountDoesntOffer {
                account: named("side"),
                agent: named("reader"),
                offered_by: vec![named("work"), named("home")],
                turned_off: None,
            })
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
            PlanError::Refused(Refusal::NoAccount(NoAccount::Unknown {
                name: "nope".into(),
                known: vec![named("work"), named("home"), named("side")],
            }))
        );
        assert_eq!(
            on("writer", "work"),
            PlanError::Refused(Refusal::AccountDoesntOffer {
                account: named("work"),
                agent: named("writer"),
                offered_by: vec![named("side")],
                turned_off: None,
            })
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
                Err(PlanError::Refused(Refusal::Fallback { agent, error })) => (agent, error),
                other => panic!("not a fallback error: {other:?}"),
            }
        };
        assert_eq!(
            falling_back_to("reader"),
            (named("reader"), roster.check_fallback("reader", "reader").unwrap_err())
        );
        assert_eq!(roster.check_fallback("reader", "reader"), Err(FallbackError::ItSelf));
        assert_eq!(
            falling_back_to("nope"),
            (named("reader"), roster.check_fallback("reader", "nope").unwrap_err())
        );
        assert_eq!(
            roster.check_fallback("reader", "nope"),
            Err(FallbackError::NoAgent(NoAgent::Unknown {
                name: "nope".into(),
                known: vec![named("reader"), named("checker"), named("writer")],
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
        assert_eq!(refused, PlanError::Refused(Refusal::NoAgent(not_offered.clone())));
        let request = RunRequest {
            fallback: FallbackChoice::Agent("spare".into()),
            ..request("reader", dir.path())
        };
        let refused = plan(&roster, &settings, request).unwrap_err();
        assert_eq!(
            refused,
            PlanError::Refused(Refusal::Fallback {
                agent: named("reader"),
                error: FallbackError::NoAgent(not_offered),
            })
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
            PlanError::Refused(Refusal::NoAgent(NoAgent::TurnedOff {
                name: "checker".into(),
                by: vec![on("home", Switch::Enabled)],
            }))
        );
        assert_eq!(
            refused(RunRequest {
                fallback: FallbackChoice::Agent("writer".into()),
                ..request("reader", dir.path())
            }),
            PlanError::Refused(Refusal::Fallback {
                agent: named("reader"),
                error: FallbackError::NoAgent(NoAgent::TurnedOff {
                    name: "writer".into(),
                    by: vec![on("side", Switch::DisabledAgents)],
                }),
            })
        );
        assert_eq!(
            refused(RunRequest {
                account: Some("home".into()),
                ..request("reader", dir.path())
            }),
            PlanError::Refused(Refusal::NoAccount(NoAccount::TurnedOff {
                name: "home".into(),
                origin: Origin::BuiltIn,
            }))
        );
        assert_eq!(
            refused(RunRequest {
                account: Some("lab".into()),
                ..request("reader", dir.path())
            }),
            PlanError::Refused(Refusal::AccountDoesntOffer {
                account: named("lab"),
                agent: named("reader"),
                offered_by: vec![named("work")],
                turned_off: Some(Box::new(on("lab", Switch::DisabledAgents))),
            })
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
            PlanError::Refused(Refusal::FallbackWithResume)
        );
        let two_accounts = RunRequest {
            resume: Some("session-1".into()),
            fallback: FallbackChoice::Agent("writer".into()),
            ..request("reader", dir.path())
        };
        assert_eq!(
            plan(&roster, &settings, two_accounts).unwrap_err(),
            PlanError::Refused(Refusal::FallbackWithResume),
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
        assert_eq!(
            in_a_worktree(Access::ReadOnly, None),
            PlanError::Refused(Refusal::WorktreeNeedsWrite)
        );
        assert_eq!(
            in_a_worktree(Access::Write, Some("session-1")),
            PlanError::Refused(Refusal::WorktreeWithResume),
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
            Err(PlanError::Refused(Refusal::UnsetVar(unset))) => (unset.var.name, unset.role),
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
                    first_account: named("first"),
                }
            )
        );
        let own = ["FIRST_MODEL", "SECOND_MODEL"];
        let labs_fallback = |named_by| RouteRole::Fallback {
            of: named("lab"),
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
                let called = plan(&roster, &settings, request(agent.name.as_str(), dir.path()));
                assert_eq!(
                    bare(&roster, agent, &settings.env)
                        .map(|routes| routes.into_iter().map(|planned| stored(&roster, planned)).collect())
                        .map_err(|unset| PlanError::Refused(Refusal::UnsetVar(unset))),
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

    /// `lab` runs on first, whose harness can't continue a session, and on
    /// second, and falls back to `spare`. Each route needs a variable of its
    /// own, and none takes the ultra effort.
    const REFUSES: &str = r#"
        [[harness]]
        name = "plain"
        program = "plain-cli"
        args = ["--model", "{model}"]
        read_only_args = ["--read-only"]
        write_args = ["--write"]
        [harness.output]
        format = "text"

        [[account]]
        name = "first"
        harness = "plain"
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
        efforts = ["low"]
        description = "A test agent"

        [[account]]
        name = "third"
        harness = "codex"
        [[account.agent]]
        name = "spare"
        model = "$SPARE_MODEL"
        efforts = ["low"]
        description = "A test agent"

        [fallbacks]
        lab = "spare"
    "#;

    /// A call, and what brigade was started with.
    struct Call {
        request: RunRequest,
        in_codex_sandbox: bool,
        depth: u32,
        unset: Vec<&'static str>,
    }

    impl Call {
        /// One that starts a run of `lab` in `dir`.
        fn that_starts(dir: &Path) -> Call {
            Call {
                request: RunRequest {
                    access: Access::Write,
                    ..request("lab", dir)
                },
                in_codex_sandbox: false,
                depth: 0,
                unset: Vec::new(),
            }
        }

        fn plan(self, roster: &Roster, dir: &Path) -> Result<NewRun, PlanError> {
            let set = ["FIRST_MODEL", "SECOND_MODEL", "SPARE_MODEL"]
                .into_iter()
                .filter(|name| !self.unset.contains(name));
            let (mut settings, _) = settings(dir);
            settings.env = Env::from_pairs(set.map(|name| (name, "example-model-30b")));
            settings.in_codex_sandbox = self.in_codex_sandbox;
            settings.depth = self.depth;
            plan(roster, &settings, self.request)
        }
    }

    /// Something wrong with a call, and the refusal of a call with nothing
    /// else wrong.
    struct Wrong {
        what: &'static str,
        put: fn(&mut Call),
        refused: fn(&PlanError) -> bool,
    }

    /// Everything a call can be refused for, in the order `plan` looks.
    const WRONGS: [Wrong; 19] = [
        Wrong {
            what: "Codex's sandbox",
            put: |call| call.in_codex_sandbox = true,
            refused: |error| *error == PlanError::InCodexSandbox,
        },
        Wrong {
            what: "the depth",
            put: |call| call.depth = MAX_DEPTH,
            refused: |error| matches!(error, PlanError::TooDeep { .. }),
        },
        Wrong {
            what: "a blank model",
            put: |call| call.request.model = Some(" ".into()),
            refused: |error| *error == PlanError::Refused(Refusal::Blank(Blank::Model)),
        },
        Wrong {
            what: "a blank session",
            put: |call| call.request.resume = Some(" ".into()),
            refused: |error| *error == PlanError::Refused(Refusal::Blank(Blank::Resume)),
        },
        Wrong {
            what: "a read-only worktree",
            put: |call| {
                call.request.worktree = true;
                call.request.access = Access::ReadOnly;
            },
            refused: |error| *error == PlanError::Refused(Refusal::WorktreeNeedsWrite),
        },
        Wrong {
            what: "a worktree for a session",
            put: |call| {
                call.request.worktree = true;
                call.request.resume = Some("session-1".into());
            },
            refused: |error| *error == PlanError::Refused(Refusal::WorktreeWithResume),
        },
        Wrong {
            what: "a fallback for a session",
            put: |call| {
                call.request.resume = Some("session-1".into());
                if call.request.fallback == FallbackChoice::Roster {
                    call.request.fallback = FallbackChoice::Agent("spare".into());
                }
            },
            refused: |error| *error == PlanError::Refused(Refusal::FallbackWithResume),
        },
        Wrong {
            what: "the agent",
            put: |call| call.request.agent = "nope".into(),
            refused: |error| matches!(error, PlanError::Refused(Refusal::NoAgent(_))),
        },
        Wrong {
            what: "the account",
            put: |call| call.request.account = Some("nope".into()),
            refused: |error| matches!(error, PlanError::Refused(Refusal::NoAccount(_))),
        },
        Wrong {
            what: "an account without the agent",
            put: |call| call.request.account = Some("third".into()),
            refused: |error| matches!(error, PlanError::Refused(Refusal::AccountDoesntOffer { .. })),
        },
        Wrong {
            what: "a session on either account",
            put: |call| {
                call.request.resume = Some("session-1".into());
                call.request.account = None;
            },
            refused: |error| matches!(error, PlanError::Refused(Refusal::ResumeNeedsAccount { .. })),
        },
        Wrong {
            what: "the effort",
            put: |call| call.request.effort = Some(Effort::Ultra),
            refused: |error| matches!(error, PlanError::Refused(Refusal::EffortNotTaken { .. })),
        },
        Wrong {
            what: "the first route's variable",
            put: |call| call.unset.push("FIRST_MODEL"),
            refused: |error| matches!(error, PlanError::Refused(Refusal::UnsetVar(unset)) if unset.role == RouteRole::First),
        },
        Wrong {
            what: "a later route's variable",
            put: |call| call.unset.push("SECOND_MODEL"),
            refused: |error| matches!(error, PlanError::Refused(Refusal::UnsetVar(unset)) if matches!(unset.role, RouteRole::Later { .. })),
        },
        Wrong {
            what: "a harness that can't continue a session",
            put: |call| {
                call.request.resume = Some("session-1".into());
                call.request.account = Some("first".into());
            },
            refused: |error| matches!(error, PlanError::Refused(Refusal::CantResume { .. })),
        },
        Wrong {
            what: "the fallback",
            put: |call| call.request.fallback = FallbackChoice::Agent("nope".into()),
            refused: |error| matches!(error, PlanError::Refused(Refusal::Fallback { .. })),
        },
        Wrong {
            what: "the fallback's variable",
            put: |call| call.unset.push("SPARE_MODEL"),
            refused: |error| matches!(error, PlanError::Refused(Refusal::UnsetVar(unset)) if matches!(unset.role, RouteRole::Fallback { .. })),
        },
        Wrong {
            what: "the directory",
            put: |call| call.request.cwd.push("gone"),
            refused: |error| matches!(error, PlanError::BadCwd { .. }),
        },
        Wrong {
            what: "a directory with no repo",
            put: |call| call.request.worktree = true,
            refused: |error| matches!(error, PlanError::Worktree(_)),
        },
    ];

    #[test]
    fn a_call_with_several_things_wrong_is_refused_for_the_first_of_them() {
        let dir = tempfile::tempdir().unwrap();
        let roster = roster_file::from_toml(REFUSES, None).unwrap();
        let started = Call::that_starts(dir.path()).plan(&roster, dir.path());
        assert!(started.is_ok(), "{started:?}");

        // A call that continues a session has one route, and is refused for a
        // fallback or a worktree of any kind, so it can't have the wrong one.
        let never_together = [
            ("a fallback for a session", "a directory with no repo"),
            ("a session on either account", "the fallback"),
            ("a session on either account", "a directory with no repo"),
            ("a later route's variable", "a harness that can't continue a session"),
            ("a harness that can't continue a session", "the fallback"),
            ("a harness that can't continue a session", "a directory with no repo"),
        ];
        for (at, first) in WRONGS.iter().enumerate() {
            let mut call = Call::that_starts(dir.path());
            (first.put)(&mut call);
            let refusal = call.plan(&roster, dir.path()).unwrap_err();
            assert!((first.refused)(&refusal), "{} alone: {refusal:?}", first.what);

            for second in &WRONGS[at + 1..] {
                if never_together.contains(&(first.what, second.what)) {
                    continue;
                }
                let mut call = Call::that_starts(dir.path());
                // The first goes in last, so it stands where both set an option.
                (second.put)(&mut call);
                (first.put)(&mut call);
                let refusal = call.plan(&roster, dir.path()).unwrap_err();
                assert!(
                    (first.refused)(&refusal),
                    "{} before {}: {refusal:?}",
                    first.what,
                    second.what
                );
            }
        }
    }

    #[test]
    fn a_session_needs_its_account_even_where_another_option_leaves_one_route() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::from_toml(ROSTER, None).unwrap();
        let resumed = || RunRequest {
            resume: Some("session-1".into()),
            ..request("reader", dir.path())
        };
        let only_work_takes_it = RunRequest {
            effort: Some(Effort::Max),
            ..resumed()
        };
        let one_routes_model = RunRequest {
            model: Some("example-model-90b".into()),
            ..resumed()
        };
        for request in [only_work_takes_it, one_routes_model] {
            assert_eq!(
                plan(&roster, &settings, request).unwrap_err(),
                PlanError::Refused(Refusal::ResumeNeedsAccount {
                    agent: named("reader"),
                    accounts: vec![named("work"), named("home")],
                }),
                "the session may be on either account"
            );
        }
    }
}
