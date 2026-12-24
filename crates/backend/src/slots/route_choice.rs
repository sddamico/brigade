//! Which route a run takes, whatever its routes' accounts stand at: checked
//! by letting runs look for a slot, one after another, against real state
//! files and a real roster.

use super::*;
use crate::fixtures::{named, neon, settings, waiting_run, waiting_run_on};
use crate::lock::write_atomic;
use crate::runs::State;
use brigade_domain::limits::Scope;
use proptest::prelude::*;
use std::fmt::Write as _;
use std::fs;

const ACCOUNTS: [&str; 3] = ["alpha", "beta", "gamma"];
const OWN: &str = "own";
const FALLBACK: &str = "fallback";

#[derive(Clone, Debug)]
struct Account {
    max_runs: Option<u32>,
    /// How many runs are going on it.
    going: u32,
    limit: Option<Hit>,
    off: Option<Off>,
}

/// A limit a run hit on the account.
#[derive(Clone, Debug)]
struct Hit {
    /// The agent whose model it's on, or None for the whole account.
    on: Option<&'static str>,
    /// Its backoff ran out, so one run may try it. Otherwise it still holds.
    may_try: bool,
}

#[derive(Clone, Debug)]
enum Off {
    Account,
    Agent(&'static str),
}

/// A run's routes, as indexes in `ACCOUNTS`: its own agent's, then its
/// fallback's.
#[derive(Clone, Debug)]
struct Plan {
    own: Vec<usize>,
    fallback: Vec<usize>,
    wait: bool,
}

/// What a route is to a run that looks at it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Standing {
    Open,
    Full,
    Limited,
    Off,
}

impl Account {
    fn standing(&self, agent: &str) -> Standing {
        let off = match self.off {
            Some(Off::Account) => true,
            Some(Off::Agent(off)) => off == agent,
            None => false,
        };
        if off {
            Standing::Off
        } else if self.hit_on(agent).is_some_and(|hit| !hit.may_try) {
            Standing::Limited
        } else if self.max_runs.is_some_and(|max| self.going >= max) {
            Standing::Full
        } else {
            Standing::Open
        }
    }

    fn hit_on(&self, agent: &str) -> Option<&Hit> {
        self.limit.as_ref().filter(|hit| hit.on.is_none_or(|on| on == agent))
    }

    /// A run of `agent` starts. It tries a limit whose backoff ran out, which
    /// holds the rest until it ends.
    fn start(&mut self, agent: &str) {
        self.going = self.going.saturating_add(1);
        if self.hit_on(agent).is_some()
            && let Some(hit) = &mut self.limit
        {
            hit.may_try = false;
        }
    }
}

fn agent() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![OWN, FALLBACK])
}

fn account() -> impl Strategy<Value = Account> {
    let hit = (prop::option::of(agent()), any::<bool>()).prop_map(|(on, may_try)| Hit { on, may_try });
    let off = prop_oneof![Just(Off::Account), agent().prop_map(Off::Agent)];
    (
        prop::option::weighted(0.7, 1..3_u32),
        0..3_u32,
        prop::option::of(hit),
        prop::option::weighted(0.2, off),
    )
        .prop_map(|(max_runs, going, limit, off)| Account {
            max_runs,
            going: max_runs.map_or(going, |max| going.min(max)),
            limit,
            off,
        })
}

fn plan() -> impl Strategy<Value = Plan> {
    let some = |at_least: usize| {
        let all: Vec<usize> = (0..ACCOUNTS.len()).collect();
        prop::sample::subsequence(all, at_least..=ACCOUNTS.len()).prop_shuffle()
    };
    (some(1), some(0), any::<bool>()).prop_map(|(own, fallback, wait)| Plan { own, fallback, wait })
}

fn route(agent: &str, account: usize, accounts: &[Account]) -> StoredRoute {
    StoredRoute {
        agent: named(agent),
        account: named(ACCOUNTS[account]),
        max_runs: accounts[account].max_runs,
        model: format!("{agent}-model"),
        ..neon()
    }
}

/// The user roster that offers both agents on every account, less what's off.
fn roster(accounts: &[Account]) -> String {
    let mut toml = String::new();
    for (name, account) in ACCOUNTS.iter().zip(accounts) {
        writeln!(toml, "[[account]]\nname = \"{name}\"\nharness = \"agy\"").unwrap();
        match account.off {
            Some(Off::Account) => writeln!(toml, "enabled = false").unwrap(),
            Some(Off::Agent(agent)) => writeln!(toml, "disabled_agents = [\"{agent}\"]").unwrap(),
            None => {}
        }
        for agent in [OWN, FALLBACK] {
            writeln!(
                toml,
                "[[account.agent]]\nname = \"{agent}\"\nmodel = \"{agent}-model\"\ndescription = \"An agent\""
            )
            .unwrap();
        }
    }
    toml
}

/// The route a run should take, by the glossary: the first open one of its
/// own agent's, and the fallback's only once every own one is limited or off.
fn should_take(own: &[Standing], fallback: &[Standing]) -> Option<usize> {
    let open = |standings: &[Standing]| standings.iter().position(|standing| *standing == Standing::Open);
    open(own).or_else(|| match own.contains(&Standing::Full) {
        true => None,
        false => open(fallback).and_then(|route| route.checked_add(own.len())),
    })
}

proptest! {
    // Each case writes and locks real files.
    #![proptest_config(ProptestConfig {
        cases: ProptestConfig::default().cases / 2,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_run_takes_its_first_open_route_and_leaves_its_agent_only_for_limits(
        accounts in prop::collection::vec(account(), ACCOUNTS.len()),
        plans in prop::collection::vec(plan(), 1..5),
    ) {
        let mut accounts = accounts;
        let home = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(home.path());
        fs::create_dir_all(settings.roster_file.parent().unwrap()).unwrap();
        write_atomic(&settings.roster_file, roster(&accounts).as_bytes()).unwrap();
        for (index, account) in accounts.iter().enumerate() {
            for _ in 0..account.going {
                let (_, run) = waiting_run(&settings, &route(OWN, index, &accounts));
                run.take_slot(&run.record().unwrap()).unwrap();
            }
            if let Some(hit) = &account.limit {
                let scope = hit.on.map_or(Scope::Account, |agent| Scope::Model(format!("{agent}-model")));
                let until = (!hit.may_try).then_some(1_000_000);
                accounts::update(&settings, &named(ACCOUNTS[index]), |state| {
                    state.record_limit(&scope, "out of usage", until, settings.now())
                })
                .saved()
                .unwrap();
            }
        }
        clock.set(100_000);

        for plan in plans {
            let on = |agent, indexes: &[usize]| -> Vec<StoredRoute> {
                indexes.iter().map(|index| route(agent, *index, &accounts)).collect()
            };
            let standings = |agent, indexes: &[usize]| -> Vec<Standing> {
                indexes.iter().map(|index| accounts[*index].standing(agent)).collect()
            };
            let routes = [on(OWN, &plan.own), on(FALLBACK, &plan.fallback)].concat();
            let (own, fallback) = (standings(OWN, &plan.own), standings(FALLBACK, &plan.fallback));
            let standings = [own.clone(), fallback.clone()].concat();
            let (_, dir) = waiting_run_on(&settings, routes.clone());
            let mut record = RunRecord { wait: plan.wait, ..dir.record().unwrap() };

            // What brigade tells the caller holds the run, before its worker looks.
            let waits_on = waiting_for(&settings, &record).unwrap().map(|hold| hold.route);
            let will_wait = will_wait_for(&settings, &record).unwrap().is_some();
            let looked = look(&settings, &mut record, None, &dir, None).unwrap();

            match (should_take(&own, &fallback), looked) {
                (Some(route), Look::Free(took)) => {
                    prop_assert_eq!(took, route, "of {:?}", standings);
                    prop_assert_eq!(record.current, route, "of {:?}", standings);
                    prop_assert_eq!(dir.state(), State::Running);
                    prop_assert_eq!(waits_on, None);
                    let left: Vec<_> = record.fell_back_from.iter().map(|left| (&left.agent, &left.account)).collect();
                    let passed: Vec<_> = routes[..route].iter().map(|passed| (&passed.agent, &passed.account)).collect();
                    prop_assert_eq!(left, passed, "the run says which routes it passed over");
                    let index = [plan.own, plan.fallback].concat()[route];
                    accounts[index].start(routes[route].agent.as_str());
                }
                (None, Look::Held(looked)) => {
                    prop_assert_eq!(dir.state(), State::Waiting);
                    // A slot frees up soonest, and a limit does in time.
                    let first = |held| standings.iter().position(|standing| *standing == held);
                    let on = first(Standing::Full).or(first(Standing::Limited)).unwrap_or(0);
                    // One that won't wait a limit out ends instead.
                    let held = standings[on] != Standing::Limited || plan.wait;
                    prop_assert_eq!(waits_on.as_ref(), held.then_some(&routes[on]), "of {:?}", standings);
                    let waits = match standings[on] {
                        Standing::Full => true,
                        Standing::Limited => plan.wait,
                        Standing::Open | Standing::Off => false,
                    };
                    prop_assert_eq!(holding(looked).waits(plan.wait), waits, "of {:?}", standings);
                    prop_assert_eq!(will_wait, waits, "brigade says what the worker does");
                }
                (route, _) => prop_assert!(false, "should take {route:?} of {standings:?}"),
            }

            let running = running(&settings);
            for (name, account) in ACCOUNTS.iter().zip(&accounts) {
                let count = u32::try_from(running.get(*name).copied().unwrap_or(0)).unwrap();
                prop_assert_eq!(count, account.going, "on {}", name);
                prop_assert!(account.max_runs.is_none_or(|max| count <= max), "{} takes too many", name);
            }
        }
    }
}
