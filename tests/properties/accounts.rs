//! Every history an account can go through: runs that start, get through, hit
//! limits, fail or die, in any order and at any time, with quotas read and
//! limits cleared between them. What brigade lets start is checked against
//! what the harness said, by the rules in GLOSSARY.md.

use brigade::accounts::{AccountState, At, Availability, Covers, Lifts, LimitInEffect, Quota, Scope, Window};
use brigade::run_id::RunId;
use proptest::prelude::*;
use proptest::sample::Index;
use std::collections::BTreeMap;

const HOUR: u64 = 60 * 60;
const FIRST_BACKOFF: u64 = HOUR / 2;
const LONGEST_BACKOFF: u64 = 8 * HOUR;

const MODELS: [&str; 2] = ["example-large", "example-small"];

/// A run, by the number in its id.
type Who = usize;

#[derive(Clone, Debug)]
enum Step {
    Pass(u64),
    /// A new run starts, or one whose last attempt ended goes `again`, as one
    /// that waited out a limit does.
    Start {
        again: bool,
        model: &'static str,
    },
    /// One of the runs going ends its attempt.
    End(Index, Ending),
    ReadQuotas(Vec<QuotaRead>),
    Clear,
}

#[derive(Clone, Debug)]
enum Ending {
    GotThrough,
    /// With how long the harness said the limit lasts, if it did.
    HitLimit {
        on_account: bool,
        resets_in: Option<u64>,
    },
    Failed,
    /// Its worker died, so nothing about the attempt was recorded, and the
    /// run never goes again.
    Lost,
}

#[derive(Clone, Debug)]
struct QuotaRead {
    used_up: bool,
    resets_in: Option<u64>,
    /// The one model it covers, or None for all of them.
    model: Option<&'static str>,
}

impl QuotaRead {
    fn covers(&self) -> Covers {
        self.model
            .map_or(Covers::All, |model| Covers::Models(vec![model.into()]))
    }
}

fn secs() -> impl Strategy<Value = u64> {
    prop_oneof![
        1..10_u64,
        prop::sample::select(vec![FIRST_BACKOFF - 1, FIRST_BACKOFF, HOUR, 5 * HOUR, LONGEST_BACKOFF]),
        1..2 * LONGEST_BACKOFF,
    ]
}

fn model() -> impl Strategy<Value = &'static str> {
    prop::sample::select(MODELS.to_vec())
}

fn step() -> impl Strategy<Value = Step> {
    let limit = (any::<bool>(), prop::option::weighted(0.3, secs()))
        .prop_map(|(on_account, resets_in)| Ending::HitLimit { on_account, resets_in });
    let ending = prop_oneof![
        2 => Just(Ending::GotThrough),
        4 => limit,
        1 => Just(Ending::Failed),
        1 => Just(Ending::Lost),
    ];
    let quota =
        (any::<bool>(), prop::option::of(secs()), prop::option::of(model())).prop_map(|(used_up, resets_in, model)| {
            QuotaRead {
                used_up,
                resets_in,
                model,
            }
        });
    prop_oneof![
        6 => secs().prop_map(Step::Pass),
        10 => (any::<bool>(), model()).prop_map(|(again, model)| Step::Start { again, model }),
        8 => (any::<Index>(), ending).prop_map(|(which, ending)| Step::End(which, ending)),
        1 => prop::collection::vec(quota, 0..3).prop_map(Step::ReadQuotas),
        1 => Just(Step::Clear),
    ]
}

struct Going {
    model: &'static str,
    started: u64,
}

/// What the harness last said of a scope: that runs on it are out of usage.
struct Said {
    last_hit: u64,
    /// No run may start on the scope before this.
    not_before: u64,
    /// How long runs are held at a time when it gave no reset time, and one
    /// run at a time finds out if it's over.
    backoff: Option<u64>,
}

struct Account {
    state: AccountState,
    now: u64,
    max_runs: Option<u32>,
    going: BTreeMap<Who, Going>,
    /// The runs whose last attempt ended, which may go again.
    ended: Vec<Who>,
    started: usize,
    said: BTreeMap<Scope, Said>,
    quotas: Vec<Quota>,
    quotas_read_at: u64,
}

fn id(who: Who) -> RunId {
    RunId::parse(&format!("example-{who:06x}")).unwrap()
}

/// The scopes a limit on would hold a run on `model` back.
fn scopes(model: &str) -> [Scope; 2] {
    [Scope::Account, Scope::Model(model.into())]
}

/// When a limit lifts; None, before any time, while a run tries it.
fn lifts_at(limit: &LimitInEffect) -> Option<u64> {
    match limit.lifts {
        Lifts::Until(at) | Lifts::RetryAt(at) => Some(at),
        Lifts::Probe(_) => None,
    }
}

impl Account {
    fn new(max_runs: Option<u32>) -> Account {
        Account {
            state: AccountState::default(),
            now: 1_800_000_000,
            max_runs,
            going: BTreeMap::new(),
            ended: Vec::new(),
            started: 0,
            said: BTreeMap::new(),
            quotas: Vec::new(),
            quotas_read_at: 0,
        }
    }

    fn is_going(&self, run: &RunId) -> bool {
        self.going.keys().any(|who| id(*who) == *run)
    }

    fn availability(&self, model: &str, asking: Option<&RunId>) -> Availability {
        let running = || self.going.len();
        let alive = |run: &RunId| self.is_going(run);
        self.state
            .availability(model, asking, &running, self.max_runs, At::new(self.now, &alive))
    }

    fn take(&mut self, step: Step) -> Result<(), TestCaseError> {
        match step {
            Step::Pass(secs) => self.now += secs,
            Step::Start { again, model } => {
                let who = match self.ended.pop().filter(|_| again) {
                    Some(who) => who,
                    None => {
                        self.started += 1;
                        self.started
                    }
                };
                if self.availability(model, Some(&id(who))) == Availability::Free {
                    self.may_start(model)?;
                    self.state.claim_probe(model, &id(who), self.now);
                    let started = self.now;
                    self.going.insert(who, Going { model, started });
                }
            }
            Step::End(which, ending) => {
                let going: Vec<Who> = self.going.keys().copied().collect();
                if !going.is_empty() {
                    let who = *which.get(&going);
                    let run = self.going.remove(&who).unwrap();
                    self.end(who, &run, ending);
                }
            }
            Step::ReadQuotas(read) => self.read_quotas(&read),
            Step::Clear => {
                let alive = |run: &RunId| self.going.keys().any(|who| id(*who) == *run);
                self.state.clear(At::new(self.now, &alive));
                self.said.clear();
                // One with room holds nothing back, so it's kept.
                let (now, read_at) = (self.now, self.quotas_read_at);
                self.quotas
                    .retain(|quota| quota.used < 1.0 || quota.resets_at.unwrap_or(read_at + FIRST_BACKOFF) <= now);
                for model in MODELS {
                    let after = self.availability(model, None);
                    prop_assert!(
                        !matches!(after, Availability::Limited(_)),
                        "still held once cleared: {after:?}"
                    );
                }
            }
        }
        self.holds_as_it_should()
    }

    /// Checks a start brigade allowed against everything the harness said.
    fn may_start(&self, model: &'static str) -> Result<(), TestCaseError> {
        if let Some(max) = self.max_runs {
            prop_assert!(self.going.len() < max as usize, "started past max_runs");
        }
        for scope in scopes(model) {
            let Some(said) = self.said.get(&scope) else { continue };
            prop_assert!(
                self.now >= said.not_before,
                "started {}s before the limit on {scope:?} lifts",
                said.not_before - self.now
            );
            let trying = self.is_trying(&scope, |_| true);
            prop_assert!(
                !(said.backoff.is_some() && trying),
                "a second run is trying the limit on {scope:?}"
            );
        }
        let held_by = self.quotas.iter().find(|quota| {
            quota.used >= 1.0 && quota.resets_at.is_some_and(|at| at > self.now) && quota.covers.includes(model)
        });
        prop_assert!(held_by.is_none(), "started on a used-up quota: {held_by:?}");
        Ok(())
    }

    /// Whether a run `who` picks out is going that started on the scope since
    /// it last hit its limit, and so shows whether the limit is over.
    fn is_trying(&self, scope: &Scope, who: impl Fn(Who) -> bool) -> bool {
        self.said.get(scope).is_some_and(|said| {
            self.going
                .iter()
                .any(|(run, going)| who(*run) && going.started > said.last_hit && scopes(going.model).contains(scope))
        })
    }

    /// Ends a run's attempt as the worker does.
    fn end(&mut self, who: Who, run: &Going, ending: Ending) {
        match ending {
            Ending::Lost => return,
            Ending::Failed => {}
            Ending::GotThrough => {
                self.state.record_success(run.model, run.started);
                for scope in scopes(run.model) {
                    if self.said.get(&scope).is_some_and(|said| said.last_hit < run.started) {
                        self.said.remove(&scope);
                    }
                }
            }
            Ending::HitLimit { on_account, resets_in } => {
                let scope = if on_account {
                    Scope::Account
                } else {
                    Scope::Model(run.model.into())
                };
                let until = resets_in.map(|secs| self.now + secs);
                self.state.record_limit(&scope, "out of usage", until, self.now);
                let previous = self.said.get(&scope);
                let (not_before, backoff) = match (until, previous) {
                    (Some(until), _) => (until, None),
                    (None, Some(said)) if self.now < said.not_before => {
                        (said.not_before, said.backoff.or(Some(FIRST_BACKOFF)))
                    }
                    (None, previous) => {
                        let secs = previous
                            .and_then(|said| said.backoff)
                            .map_or(FIRST_BACKOFF, |secs| LONGEST_BACKOFF.min(2 * secs));
                        (self.now + secs, Some(secs))
                    }
                };
                let said = Said {
                    last_hit: self.now,
                    not_before,
                    backoff,
                };
                self.said.insert(scope, said);
            }
        }
        self.state.release_probe(&id(who));
        self.ended.push(who);
    }

    /// Whether quotas read now, which cover `covered`, show the limit on
    /// `scope` to be over: the fullest quota on it when last read has reset
    /// since the limit was last hit.
    fn has_reset(&self, scope: &Scope, covered: &[Covers]) -> bool {
        let on = |covers: &Covers| match (scope, covers) {
            (_, Covers::All) => true,
            (Scope::Account, Covers::Models(_)) => false,
            (Scope::Model(model), Covers::Models(models)) => models.contains(model),
        };
        let before: Vec<&Quota> = self.quotas.iter().filter(|quota| on(&quota.covers)).collect();
        let any_used_up = before.iter().any(|quota| quota.used >= 1.0);
        let mut fullest = before
            .iter()
            .filter(|quota| !any_used_up || quota.used >= 1.0)
            .peekable();
        let said = &self.said[scope];
        said.backoff.is_some()
            && covered.iter().any(on)
            && fullest.peek().is_some()
            && fullest.all(|quota| quota.resets_at.is_some_and(|at| at > said.last_hit && at <= self.now))
    }

    fn read_quotas(&mut self, read: &[QuotaRead]) {
        let covered: Vec<Covers> = read.iter().map(QuotaRead::covers).collect();
        let over: Vec<Scope> = self
            .said
            .keys()
            .filter(|scope| self.has_reset(scope, &covered))
            .cloned()
            .collect();
        for scope in over {
            self.said.remove(&scope);
        }
        self.quotas = read
            .iter()
            .map(|quota| Quota {
                name: "weekly".into(),
                window: Window::Unnamed,
                used: if quota.used_up { 1.0 } else { 0.99 },
                resets_at: quota.resets_in.map(|secs| self.now + secs),
                covers: quota.covers(),
            })
            .collect();
        self.quotas_read_at = self.now;
        self.state.record_quotas(self.quotas.clone(), self.now);
    }

    /// A run that could start now may, a run held back is told of the limit
    /// that lifts last of those brigade lists, and the state reads back from
    /// its file as it was written.
    fn holds_as_it_should(&self) -> Result<(), TestCaseError> {
        let alive = |run: &RunId| self.is_going(run);
        let at = At::new(self.now, &alive);
        let off_routes = self.state.in_effect(&[], at);
        for model in MODELS {
            if self.availability(model, None) == Availability::Free {
                self.may_start(model)?;
            }
            for scope in scopes(model) {
                let remembered = match &scope {
                    Scope::Account => self.state.limit.is_some(),
                    Scope::Model(model) => self.state.models.contains_key(model),
                };
                prop_assert_eq!(remembered, self.said.contains_key(&scope), "the limit on {:?}", scope);
            }
            let held = self.state.holding(model, None, at);
            let listed = self.state.in_effect(&[model], at);
            for listing in [&listed, &off_routes] {
                let on_it: Vec<&LimitInEffect> = listing
                    .iter()
                    .filter(|limit| scopes(model).contains(&limit.scope))
                    .collect();
                let Some(held) = held.as_ref() else {
                    prop_assert!(on_it.is_empty(), "listed, but holds nothing back: {on_it:?}");
                    continue;
                };
                prop_assert!(on_it.contains(&held), "{held:?} isn't in {on_it:?}");
                let last = on_it.iter().map(|limit| lifts_at(limit)).max().flatten();
                prop_assert_eq!(lifts_at(held), last, "another limit lifts later");
            }
            if let Some(held) = held
                && let Lifts::Probe(probe) = &held.lifts
            {
                prop_assert!(
                    self.is_trying(&held.scope, |who| id(who) == *probe),
                    "{probe:?} isn't trying it"
                );
            }
        }
        let stored = serde_json::to_string(&self.state).unwrap();
        prop_assert_eq!(&serde_json::from_str::<AccountState>(&stored).unwrap(), &self.state);
        Ok(())
    }

    /// The latest any of it can hold a run back once no run is going.
    fn over_by(&self) -> u64 {
        let limits = self.said.values().map(|said| said.not_before);
        let quotas = self
            .quotas
            .iter()
            .map(|quota| quota.resets_at.unwrap_or(self.quotas_read_at + FIRST_BACKOFF));
        limits.chain(quotas).fold(self.now, u64::max)
    }
}

proptest! {
    // Rules here take several runs in the right order to break.
    #![proptest_config(ProptestConfig {
        cases: ProptestConfig::default().cases * 8,
        ..ProptestConfig::default()
    })]

    #[test]
    fn limits_hold_runs_back_until_they_lift_and_no_longer(
        max_runs in prop::option::of(1..4_u32),
        steps in prop::collection::vec(step(), 1..60),
    ) {
        let mut account = Account::new(max_runs);
        for step in steps {
            account.take(step)?;
        }
        account.going.clear();
        account.now = account.over_by();
        for model in MODELS {
            prop_assert_eq!(account.availability(model, None), Availability::Free, "{} is stuck", model);
        }
    }
}
