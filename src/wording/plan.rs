use super::{Kinded, Reader, RunOption};
use brigade_backend::plan::PlanError;
use brigade_backend::settings::MAX_DEPTH;
use brigade_domain::effort;
use brigade_domain::names::AccountName;
use brigade_domain::plan::{Blank, NamedBy, Refusal, RouteEfforts, RouteRole, Unset};
use brigade_domain::roster::{FallbackError, NoAgent, turned_off_by};
use brigade_domain::words::listing;

impl Kinded for PlanError {
    fn kind(&self) -> &'static str {
        match self {
            PlanError::InCodexSandbox => "in_codex_sandbox",
            PlanError::TooDeep { .. } => "too_deep",
            PlanError::Refused(refusal) => refusal.kind(),
            PlanError::Worktree(cant) => cant.kind(),
            PlanError::EmptyTask => "empty_task",
            PlanError::BadCwd { .. } => "bad_cwd",
        }
    }

    fn message(&self, reader: Reader<'_>) -> String {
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
            PlanError::Refused(refusal) => refusal.message(reader),
            PlanError::Worktree(cant) => cant.message(reader),
            PlanError::EmptyTask => "the task is empty".into(),
            PlanError::BadCwd { cwd, why } => format!("can't use {} as the cwd: {why}", cwd.display()),
        }
    }
}

impl Kinded for Refusal {
    fn kind(&self) -> &'static str {
        match self {
            Refusal::NoAgent(NoAgent::Unknown { .. }) => "no_such_agent",
            Refusal::NoAgent(NoAgent::NotOffered { .. }) => "not_offered",
            Refusal::NoAgent(NoAgent::TurnedOff { .. }) => "turned_off",
            Refusal::NoAccount(no_account) => no_account.kind(),
            Refusal::AccountDoesntOffer { turned_off: None, .. } => "account_doesnt_offer",
            Refusal::AccountDoesntOffer {
                turned_off: Some(_), ..
            } => "turned_off_on_account",
            Refusal::ResumeNeedsAccount { .. } => "resume_needs_account",
            Refusal::EffortNotTaken { .. } => "effort_not_taken",
            Refusal::CantResume { .. } => "cant_resume",
            Refusal::CantOpen { .. } => "cant_open",
            Refusal::Fallback {
                error: FallbackError::ItSelf,
                ..
            } => "fallback_to_itself",
            Refusal::Fallback {
                error: FallbackError::NoAgent(NoAgent::Unknown { .. }),
                ..
            } => "no_such_fallback",
            Refusal::Fallback {
                error: FallbackError::NoAgent(NoAgent::NotOffered { .. }),
                ..
            } => "fallback_not_offered",
            Refusal::Fallback {
                error: FallbackError::NoAgent(NoAgent::TurnedOff { .. }),
                ..
            } => "fallback_turned_off",
            Refusal::UnsetVar(unset) => unset.var.kind(),
            Refusal::Blank(Blank::Model) => "blank_model",
            Refusal::Blank(Blank::Resume) => "blank_resume",
            Refusal::WorktreeNeedsWrite => "worktree_needs_write",
            Refusal::WorktreeWithResume => "worktree_with_resume",
            Refusal::FallbackWithResume => "fallback_with_resume",
        }
    }

    /// Each option the refusal names is named as its reader passes it.
    fn message(&self, reader: Reader<'_>) -> String {
        let option = |option: RunOption| option.named_for(reader);
        match self {
            Refusal::NoAgent(no_agent) => no_agent.to_string(),
            Refusal::NoAccount(no_account) => no_account.to_string(),
            Refusal::AccountDoesntOffer {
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
            Refusal::ResumeNeedsAccount { agent, accounts } => format!(
                "{agent} is offered by the {} accounts; say which one the session is on with {}",
                and_list(accounts),
                option(RunOption::Account)
            ),
            Refusal::EffortNotTaken { agent, routes } => {
                let takes = match routes.as_slice() {
                    [only] => format!("{} in {}", effort::phrase(&only.takes), only.harness.product()),
                    routes => routes
                        .iter()
                        .map(|route| {
                            let RouteEfforts {
                                account,
                                harness,
                                takes,
                            } = route;
                            format!(
                                "{} in {} on the {account} account",
                                effort::phrase(takes),
                                harness.product()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", and "),
                };
                format!("{agent} takes {takes}")
            }
            Refusal::CantResume { agent, harness } => {
                format!("{agent} runs in {harness}, which can't continue a session: its harness has no resume_args")
            }
            Refusal::CantOpen { agent, harness } => {
                format!("{agent} runs in {harness}, which can't be opened: the roster only says how it runs a task")
            }
            Refusal::Fallback { agent, error } => format!("{agent} {error}"),
            Refusal::UnsetVar(unset) => self::unset(unset, reader),
            Refusal::Blank(blank) => format!(
                "{} is blank; leave it out to {}",
                option(blank_option(*blank)),
                without(*blank)
            ),
            Refusal::WorktreeNeedsWrite => format!(
                "{} needs {}: brigade commits the run's changes on the worktree's branch",
                option(RunOption::Worktree),
                option(RunOption::Write)
            ),
            Refusal::WorktreeWithResume => format!(
                "{} can't go with {}: a session continues in the directory it ran in",
                option(RunOption::Worktree),
                option(RunOption::Resume)
            ),
            Refusal::FallbackWithResume => format!(
                "{} can't go with {}: only the session's own harness can continue it",
                option(RunOption::Fallback),
                option(RunOption::Resume)
            ),
        }
    }
}

fn blank_option(blank: Blank) -> RunOption {
    match blank {
        Blank::Model => RunOption::Model,
        Blank::Resume => RunOption::Resume,
    }
}

/// What leaving the option out does.
fn without(blank: Blank) -> &'static str {
    match blank {
        Blank::Model => "run the agent's own model",
        Blank::Resume => "start a new session",
    }
}

/// The variable, in whose environment, and how the run can go ahead
/// without the route that needs it.
fn unset(Unset { var, role, .. }: &Unset, reader: Reader<'_>) -> String {
    let unset = var.message(reader);
    match role {
        RouteRole::First => unset,
        RouteRole::Later { first_account } => format!(
            "{unset}; {} runs without that route",
            RunOption::Account.given_for(first_account.as_str(), reader)
        ),
        RouteRole::Fallback {
            of,
            named_by: NamedBy::Call,
        } => format!(
            "{unset}; it's {of}'s fallback, so leave out {} to run without it",
            RunOption::Fallback.named_for(reader)
        ),
        RouteRole::Fallback {
            of,
            named_by: NamedBy::Roster,
        } => format!(
            "{unset}; it's {of}'s fallback, so {} runs without it",
            RunOption::NoFallback.named_for(reader)
        ),
    }
}

/// "claude, codex and agy".
fn and_list(accounts: &[AccountName]) -> String {
    let names: Vec<&str> = accounts.iter().map(AccountName::as_str).collect();
    listing(&names, "and")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::named;
    use brigade_backend::worktree::CantBranch;
    use brigade_domain::effort::Effort;
    use brigade_domain::harness::BuiltIn;
    use brigade_domain::roster::{NoAccount, Origin, Switch, TurnOff};
    use brigade_domain::vars::{NeededBy, UnsetVar, VarGap};

    const CODEX: Reader<'static> = Reader::Session { host: "Codex" };

    fn unset(role: RouteRole) -> Refusal {
        Refusal::UnsetVar(Box::new(Unset {
            agent: named("lab"),
            account: named("second"),
            var: UnsetVar {
                name: "LAB_MODEL".into(),
                needed_by: NeededBy::route(&named("lab"), &named("second")),
                gap: VarGap::Unset,
            },
            role,
        }))
    }

    fn fallback(named_by: NamedBy) -> RouteRole {
        RouteRole::Fallback {
            of: named("reader"),
            named_by,
        }
    }

    fn turn_off(account: &str, by: Switch) -> TurnOff {
        TurnOff {
            account: account.into(),
            by,
            origin: Origin::BuiltIn,
        }
    }

    #[test]
    fn a_refusal_over_an_agent_or_account_says_what_the_roster_has() {
        let said = |refusal: Refusal| (refusal.kind(), refusal.message(Reader::CommandLine));
        let doesnt_offer = |offered_by: &[&str], turned_off: Option<TurnOff>| Refusal::AccountDoesntOffer {
            account: named("side"),
            agent: named("reader"),
            offered_by: offered_by.iter().map(|account| named(account)).collect(),
            turned_off: turned_off.map(Box::new),
        };
        assert_eq!(
            said(Refusal::NoAccount(NoAccount::Unknown {
                name: "nope".into(),
                known: vec![named("work"), named("home"), named("side")],
            })),
            (
                "no_such_account",
                "there's no account `nope`; the accounts are work, home and side".into()
            )
        );
        assert_eq!(
            said(doesnt_offer(&["work", "home"], None)),
            (
                "account_doesnt_offer",
                "the side account doesn't offer reader; the work and home accounts do".into()
            )
        );
        assert_eq!(
            said(doesnt_offer(&["work"], None)),
            (
                "account_doesnt_offer",
                "the side account doesn't offer reader; the work account does".into()
            )
        );
        assert_eq!(
            said(doesnt_offer(&["work"], Some(turn_off("side", Switch::DisabledAgents)))),
            (
                "turned_off_on_account",
                "reader is turned off by `disabled_agents` on account `side` in built-in roster; the work account \
                 offers it"
                    .into()
            )
        );
        assert_eq!(
            said(Refusal::NoAgent(NoAgent::TurnedOff {
                name: "checker".into(),
                by: vec![turn_off("home", Switch::Enabled)],
            })),
            (
                "turned_off",
                "agent `checker` is turned off by `enabled = false` on account `home` in built-in roster".into()
            )
        );
        assert_eq!(
            said(Refusal::Fallback {
                agent: named("reader"),
                error: FallbackError::NoAgent(NoAgent::TurnedOff {
                    name: "writer".into(),
                    by: vec![turn_off("side", Switch::DisabledAgents)],
                }),
            }),
            (
                "fallback_turned_off",
                "reader can't fall back to `writer`, which is turned off by `disabled_agents` on account `side` in \
                 built-in roster"
                    .into()
            )
        );
        assert_eq!(
            said(Refusal::NoAccount(NoAccount::TurnedOff {
                name: "home".into(),
                origin: Origin::BuiltIn,
            })),
            (
                "account_turned_off",
                "account `home` is turned off by `enabled = false` in built-in roster".into()
            )
        );
    }

    #[test]
    fn an_agent_no_account_offers_has_a_kind_of_its_own_as_agent_and_as_fallback() {
        let not_offered = NoAgent::NotOffered {
            name: "spare".into(),
            harnesses: vec!["agy".into()],
        };
        assert_eq!(Refusal::NoAgent(not_offered.clone()).kind(), "not_offered");
        let as_fallback = Refusal::Fallback {
            agent: named("reader"),
            error: FallbackError::NoAgent(not_offered),
        };
        assert_eq!(as_fallback.kind(), "fallback_not_offered");
    }

    #[test]
    fn an_effort_no_route_takes_is_answered_with_what_each_takes() {
        use Effort::*;
        let refusal = Refusal::EffortNotTaken {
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
        };
        assert_eq!(
            refusal.message(Reader::CommandLine),
            "reader takes effort low, medium, high, xhigh, max in Claude Code on the work account, and effort low, \
             medium, high in Antigravity on the home account"
        );
    }

    #[test]
    fn a_refusal_for_an_mcp_host_names_the_tools_arguments_not_the_commands_flags() {
        let refusals: [&dyn Kinded; 25] = [
            &PlanError::InCodexSandbox,
            &PlanError::TooDeep { depth: MAX_DEPTH },
            &Refusal::NoAgent(NoAgent::Unknown {
                name: "nope".into(),
                known: vec![named("reader")],
            }),
            &Refusal::NoAgent(NoAgent::NotOffered {
                name: "spare".into(),
                harnesses: vec!["agy".into()],
            }),
            &Refusal::NoAccount(NoAccount::Unknown {
                name: "nope".into(),
                known: vec![named("work")],
            }),
            &Refusal::AccountDoesntOffer {
                account: named("side"),
                agent: named("reader"),
                offered_by: vec![named("work")],
                turned_off: None,
            },
            &Refusal::ResumeNeedsAccount {
                agent: named("reader"),
                accounts: vec![named("work"), named("home")],
            },
            &Refusal::EffortNotTaken {
                agent: named("reader"),
                routes: vec![RouteEfforts {
                    account: named("home"),
                    harness: BuiltIn::Agy.into(),
                    takes: vec![Effort::Low],
                }],
            },
            &Refusal::CantResume {
                agent: named("reader"),
                harness: BuiltIn::Agy.into(),
            },
            &Refusal::CantOpen {
                agent: named("reader"),
                harness: BuiltIn::Agy.into(),
            },
            &Refusal::Fallback {
                agent: named("reader"),
                error: FallbackError::ItSelf,
            },
            &unset(RouteRole::First),
            &unset(RouteRole::Later {
                first_account: named("first"),
            }),
            &unset(fallback(NamedBy::Call)),
            &unset(fallback(NamedBy::Roster)),
            &Refusal::Blank(Blank::Model),
            &Refusal::Blank(Blank::Resume),
            &Refusal::WorktreeNeedsWrite,
            &Refusal::WorktreeWithResume,
            &PlanError::Worktree(CantBranch::NotInARepo { cwd: "/work".into() }),
            &PlanError::Worktree(CantBranch::NoCommit { repo: "/work".into() }),
            &PlanError::Worktree(CantBranch::Git("can't run git".into())),
            &Refusal::FallbackWithResume,
            &PlanError::EmptyTask,
            &PlanError::BadCwd {
                cwd: "/work".into(),
                why: "it isn't a directory".into(),
            },
        ];
        for refusal in refusals {
            let for_codex = refusal.message(CODEX);
            assert!(!for_codex.contains("--"), "{for_codex}");
        }

        let both = |refusal: &Refusal| (refusal.message(Reader::CommandLine), refusal.message(CODEX));
        assert_eq!(
            both(&Refusal::WorktreeNeedsWrite),
            (
                "--worktree needs --write: brigade commits the run's changes on the worktree's branch".into(),
                "`worktree` needs `write`: brigade commits the run's changes on the worktree's branch".into()
            )
        );
        assert_eq!(
            both(&Refusal::Blank(Blank::Model)),
            (
                "--model is blank; leave it out to run the agent's own model".into(),
                "`model` is blank; leave it out to run the agent's own model".into()
            )
        );
        assert_eq!(
            both(&Refusal::Blank(Blank::Resume)),
            (
                "--resume is blank; leave it out to start a new session".into(),
                "`resume` is blank; leave it out to start a new session".into()
            )
        );
    }

    #[test]
    fn an_unset_variable_says_how_to_run_without_the_route_that_needs_it() {
        let needs = "`lab` on the second account needs $LAB_MODEL, which isn't set";
        let codex_gave = " in the environment Codex gave brigade's MCP server, so write the value into the roster";
        for (role, cli, codex) in [
            (RouteRole::First, "", ""),
            (
                RouteRole::Later {
                    first_account: named("first"),
                },
                "; --account first runs without that route",
                "; `\"account\": \"first\"` runs without that route",
            ),
            (
                fallback(NamedBy::Roster),
                "; it's reader's fallback, so --no-fallback runs without it",
                "; it's reader's fallback, so `no_fallback` runs without it",
            ),
            (
                fallback(NamedBy::Call),
                "; it's reader's fallback, so leave out --fallback to run without it",
                "; it's reader's fallback, so leave out `fallback` to run without it",
            ),
        ] {
            let refusal = unset(role);
            assert_eq!(refusal.message(Reader::CommandLine), format!("{needs}{cli}"));
            assert_eq!(refusal.message(CODEX), format!("{needs}{codex_gave}{codex}"));
        }
    }
}
