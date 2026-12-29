//! What each account and agent can take right now, from the files brigade
//! keeps, and the two ways to bring that up to date: reading the accounts'
//! quotas and clearing an account's limits. The rules for what an account can
//! take are the domain's `capacity`.

use crate::accounts::{self, ChangeError, Cleared, Unreadable};
use crate::runs;
use crate::settings::Settings;
use crate::standing;
use crate::usage::{self, ReadError};
use brigade_domain::capacity::{self, AccountCapacity, ListedAgent};
use brigade_domain::limits::{AccountState, At};
use brigade_domain::names::AccountName;
use brigade_domain::roster::{NoAccount, Roster};
use brigade_domain::run_id::RunId;
use brigade_domain::run_status::RunStatus;
use std::collections::BTreeMap;

/// Every account of the roster, in the order runs try them, then those it
/// turned off that runs are still going or waiting on. State brigade holds
/// for an account the roster no longer has is left alone.
pub fn capacity(settings: &Settings, roster: &Roster, now: u64) -> Result<Vec<AccountCapacity>, Unreadable> {
    let (running, waiting) = (runs::running(settings), waiting(settings)?);
    let alive = |id: &RunId| runs::is_going(settings, id);
    capacity::accounts(roster, &running, &waiting)
        .map(|account| {
            let state = accounts::load(settings, account.name)?;
            Ok(account.capacity(roster, &settings.env, state, At::new(now, &alive)))
        })
        .collect()
}

/// The waiting runs on each account, each on the route holding it.
fn waiting(settings: &Settings) -> Result<BTreeMap<AccountName, usize>, Unreadable> {
    let mut waiting: BTreeMap<AccountName, usize> = BTreeMap::new();
    for run in standing::list_in(settings, Some(RunStatus::Waiting))? {
        let on_account = waiting.entry(run.route.account).or_default();
        *on_account = on_account.saturating_add(1);
    }
    Ok(waiting)
}

/// Every agent, in roster order, with its routes in account order.
pub fn agents<'a>(settings: &Settings, roster: &'a Roster, now: u64) -> Result<Vec<ListedAgent<'a>>, Unreadable> {
    let running = runs::running(settings);
    let alive = |id: &RunId| runs::is_going(settings, id);
    let at = At::new(now, &alive);
    let mut offers = Vec::new();
    for account in roster.accounts() {
        let state = accounts::load(settings, &account.name)?;
        let running = running.get(&account.name).copied().unwrap_or(0);
        offers.extend(capacity::offers(roster, &settings.env, account, &state, running, at));
    }
    Ok(capacity::agents(roster, &settings.env, offers))
}

/// Something a refresh couldn't read from an account, or read and couldn't
/// record.
#[derive(Debug)]
pub struct RefreshFailure {
    pub account: AccountName,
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
/// them. Returns what it couldn't read or record, or None when `stopped` said to
/// stop before it had read them all: whatever was reading is stopped then, and
/// nothing is recorded.
pub fn refresh(
    settings: &Settings,
    roster: &Roster,
    now: u64,
    stopped: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<RefreshFailure>> {
    let (served, quotas) = std::thread::scope(|scope| {
        let served: Vec<_> = roster
            .accounts()
            .iter()
            .map(|account| {
                scope.spawn(move || {
                    let url = account.models_url.as_deref()?;
                    Some((
                        account,
                        usage::served_models(&account.name, url, &settings.env, stopped),
                    ))
                })
            })
            .collect();
        let quotas: Vec<_> = roster
            .accounts()
            .iter()
            .map(|account| scope.spawn(move || Some((account, usage::read(settings, roster, account, now, stopped)?))))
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
    if stopped() {
        return None;
    }
    let record = |account: &AccountName, change: &dyn Fn(&mut AccountState)| {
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
    Some(failures)
}

/// Why `clear` changed nothing.
#[derive(Debug, PartialEq)]
pub enum ClearError {
    NoAccount(NoAccount),
    /// The account's state couldn't be locked or saved.
    State(String),
}

/// Forgets every limit and used-up quota on the account a caller names, one of
/// the roster's.
/// State that can't be read is replaced.
pub fn clear(settings: &Settings, roster: &Roster, account: &str) -> Result<Cleared, ClearError> {
    // The name becomes a file name, so it has to be an account's.
    let account = roster.find_account(account).map_err(ClearError::NoAccount)?;
    let alive = |id: &RunId| runs::is_going(settings, id);
    accounts::clear(settings, &account.name, At::new(settings.now(), &alive)).map_err(ClearError::State)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{named, settings};
    use crate::roster_file;
    use brigade_domain::capacity::{AccountAvailability, RouteState};
    use brigade_domain::limits::{Forgot, Scope};
    use brigade_domain::vars::{Env, VarGap};

    #[test]
    fn a_route_whose_model_variable_is_unset_is_listed_under_its_template() {
        let roster = roster_file::from_toml(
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
        let roster = roster_file::from_toml(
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
                (agent.name.as_str(), accounts.collect())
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
        assert_eq!(roster.names(), [&named("reader"), &named("writer"), &named("editor")]);

        let accounts = capacity(&settings, &roster, 0).unwrap();
        let on_work: Vec<&str> = accounts[1].agents.iter().map(|agent| agent.name.as_str()).collect();
        assert_eq!(on_work, ["editor", "writer", "reader"]);
    }

    #[test]
    fn a_route_that_needs_an_unset_variable_is_listed_as_unable_to_start() {
        let roster = roster_file::from_toml(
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
        roster_file::from_toml(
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
            accounts::update(&settings, &named(account), |state| {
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
    fn a_limit_on_a_model_no_route_uses_is_listed_under_its_account() {
        let roster = roster_file::from_toml(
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
        accounts::update(&settings, &named("lab"), |state| {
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
        roster_file::from_toml(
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
        accounts::update(settings, &named(account), |state| {
            state.serving = vec![model.to_string()]
        })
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
        let roster = roster_file::from_toml(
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

    #[test]
    fn clear_takes_only_an_account_of_the_roster() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::built_in();
        let no_such = |account: &str| {
            Err(ClearError::NoAccount(NoAccount::Unknown {
                name: account.into(),
                known: vec![named("claude"), named("codex"), named("agy")],
            }))
        };
        assert_eq!(clear(&settings, &roster, "../elsewhere"), no_such("../elsewhere"));
        assert!(
            !settings.state_dir.join("accounts").exists(),
            "a name that isn't an account's names no file"
        );

        // An account the roster no longer has, with state from when it did.
        accounts::update(&settings, &named("retired"), |state| {
            state.record_limit(&Scope::Account, "out of usage", Some(9_000), 1_000);
        })
        .saved()
        .unwrap();
        assert_eq!(clear(&settings, &roster, "retired"), no_such("retired"));

        accounts::update(&settings, &named("agy"), |state| {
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
