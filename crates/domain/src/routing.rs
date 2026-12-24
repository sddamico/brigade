//! Which of a run's routes it takes, and what it waits for while none can take
//! it.

use crate::limits::{Availability, LimitInEffect};
use crate::prelude::*;
use crate::roster::TurnOff;

/// What keeps a route from taking a run now.
#[derive(Clone, Debug, PartialEq)]
pub enum Held {
    /// Its account is running as many runs as it takes.
    Full {
        max_runs: u32,
    },
    Limited(LimitInEffect),
    /// The roster turned the route's agent or account off since the run
    /// started.
    TurnedOff(TurnOff),
}

impl Held {
    /// What keeps a route with this availability from taking a run; None
    /// when nothing does.
    pub fn of(availability: Availability) -> Option<Held> {
        match availability {
            Availability::Free => None,
            Availability::Full { max_runs } => Some(Held::Full { max_runs }),
            Availability::Limited(limit) => Some(Held::Limited(limit)),
        }
    }
}

/// What holds a run none of whose routes can take it, given what held each
/// route it looked at.
#[derive(Debug, PartialEq)]
pub enum Holding {
    /// A slot on `routes[route]`, which is full. A slot frees up whenever a
    /// run there ends, so a full route holds the run before any limit does.
    Slot { route: usize, max_runs: u32 },
    /// Every route is limited or turned off: each limited route and its
    /// limit, in order.
    Limits(Vec<(usize, LimitInEffect)>),
    /// The roster turned off every route: each one and what turned it off.
    TurnedOff(Vec<(usize, TurnOff)>),
}

/// What keeps a route from taking a run, as `look_over` reads it, for `Held`
/// and for what a listing shows of a route.
pub trait Holds {
    /// Whether it's the account running as many runs as it takes, which a
    /// run waits out, rather than a limit.
    fn is_full(&self) -> bool;
}

impl Holds for Held {
    fn is_full(&self) -> bool {
        matches!(self, Held::Full { .. })
    }
}

/// How a look at a run's routes came out.
#[derive(Debug, PartialEq)]
pub enum Look<H> {
    /// The run takes this route, the first that nothing holds.
    Free(usize),
    /// What held each route looked at, in order.
    Held(Vec<H>),
}

/// Looks at a run's routes in order, the first `own` of which are its own
/// agent's and the rest its fallback's, until `look_at` finds one that nothing
/// holds. `look_at` gets the route and what held the ones before it.
///
/// The fallback's routes are looked at only once every own route is limited
/// or turned off. A full route frees a slot when a run on it ends, so the run
/// waits there rather than hand its task to another agent.
pub fn look_over<H: Holds, E>(
    own: usize,
    routes: usize,
    mut look_at: impl FnMut(usize, &[H]) -> Result<Option<H>, E>,
) -> Result<Look<H>, E> {
    let mut looked = Vec::new();
    for route in 0..routes {
        if route == own && looked.iter().any(Holds::is_full) {
            break;
        }
        match look_at(route, &looked)? {
            Some(held) => looked.push(held),
            None => return Ok(Look::Free(route)),
        }
    }
    Ok(Look::Held(looked))
}

impl Holding {
    /// Whether a run held this way waits rather than ends: a full route frees
    /// up as runs on it end, but only a run asked to wait outlasts its limits,
    /// and none outlasts the roster turning off all it could run on.
    pub fn waits(&self, wait: bool) -> bool {
        match self {
            Holding::Slot { .. } => true,
            Holding::Limits(_) => wait,
            Holding::TurnedOff(_) => false,
        }
    }

    /// The route a run held this way waits on, and what holds it there.
    pub fn waits_on(self) -> (usize, Held) {
        match self {
            Holding::Slot { route, max_runs } => (route, Held::Full { max_runs }),
            // A run that waits out its limits waits on its first limited route's.
            Holding::Limits(mut limits) => {
                let (route, limit) = limits.swap_remove(0);
                (route, Held::Limited(limit))
            }
            // Its worker cancels it on its next look.
            Holding::TurnedOff(mut turned_off) => {
                let (route, turn_off) = turned_off.swap_remove(0);
                (route, Held::TurnedOff(turn_off))
            }
        }
    }
}

/// What holds a run, given what held each of the routes it looked at, of which
/// there is at least one.
pub fn holding(looked: Vec<Held>) -> Holding {
    let (mut limits, mut turned_off) = (Vec::new(), Vec::new());
    for (route, held) in looked.into_iter().enumerate() {
        match held {
            Held::Full { max_runs } => return Holding::Slot { route, max_runs },
            Held::Limited(limit) => limits.push((route, limit)),
            Held::TurnedOff(turn_off) => turned_off.push((route, turn_off)),
        }
    }
    if limits.is_empty() {
        Holding::TurnedOff(turned_off)
    } else {
        Holding::Limits(limits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::{Cause, Lifts, Scope};
    use crate::roster::{Origin, Switch};
    use crate::run_id::RunId;
    use core::convert::Infallible;

    fn full(max_runs: u32) -> Held {
        Held::Full { max_runs }
    }

    fn limit(lifts: Lifts) -> LimitInEffect {
        LimitInEffect {
            scope: Scope::Account,
            since: 0,
            cause: Cause::Message("out of usage".into()),
            lifts,
        }
    }

    fn until(at: u64) -> LimitInEffect {
        limit(Lifts::Until(at))
    }

    fn probed() -> LimitInEffect {
        limit(Lifts::Probe(RunId::parse("neon-000002").unwrap()))
    }

    fn turned_off(account: &str) -> TurnOff {
        TurnOff {
            account: account.into(),
            by: Switch::DisabledAgents,
            origin: Origin::User("roster.toml".into()),
        }
    }

    /// Where a look at `own` and then `fallback` comes out, given what holds
    /// each route, and the routes it looked at on the way.
    fn look(own: &[Option<Held>], fallback: &[Option<Held>]) -> (Look<Held>, Vec<usize>) {
        let routes = [own, fallback].concat();
        let mut looked_at = Vec::new();
        let Ok(look) = look_over::<_, Infallible>(own.len(), routes.len(), |route, before| {
            let held_before: Vec<Held> = routes[..route].iter().flatten().cloned().collect();
            assert_eq!(before, held_before, "what held the routes before {route}");
            looked_at.push(route);
            Ok(routes[route].clone())
        });
        (look, looked_at)
    }

    #[test]
    fn a_route_is_held_by_what_its_account_has_no_room_for() {
        assert_eq!(Held::of(Availability::Free), None);
        assert_eq!(Held::of(Availability::Full { max_runs: 2 }), Some(full(2)));
        assert_eq!(Held::of(Availability::Limited(probed())), Some(Held::Limited(probed())));
    }

    #[test]
    fn a_run_takes_its_first_free_route_and_looks_no_further() {
        assert_eq!(look(&[None, None], &[None]), (Look::Free(0), vec![0]));
        for held in [full(1), Held::Limited(until(60)), Held::TurnedOff(turned_off("agy"))] {
            assert_eq!(
                look(&[Some(held.clone()), None, None], &[None]),
                (Look::Free(1), vec![0, 1]),
                "past a route held as {held:?}"
            );
        }
    }

    #[test]
    fn a_run_looks_at_its_fallback_once_every_own_route_is_limited_or_turned_off() {
        let (limited, off) = (Held::Limited(until(60)), Held::TurnedOff(turned_off("agy")));
        for own in [
            vec![limited.clone()],
            vec![off.clone()],
            vec![off.clone(), Held::Limited(probed())],
        ] {
            let own: Vec<Option<Held>> = own.into_iter().map(Some).collect();
            assert_eq!(look(&own, &[None]).0, Look::Free(own.len()), "past {own:?}");
        }
        assert_eq!(
            look(&[Some(limited.clone())], &[Some(off.clone()), None]),
            (Look::Free(2), vec![0, 1, 2])
        );
        assert_eq!(
            look(&[Some(limited.clone())], &[Some(full(1)), None]).0,
            Look::Free(2),
            "a full route of the fallback's leaves its others to try"
        );
        assert_eq!(
            look(&[Some(limited.clone())], &[Some(off.clone())]).0,
            Look::Held(vec![limited, off])
        );
    }

    #[test]
    fn a_run_with_a_full_own_route_never_looks_at_its_fallback() {
        let limited = Held::Limited(until(60));
        for own in [
            vec![full(1)],
            vec![full(1), limited.clone()],
            vec![limited, Held::TurnedOff(turned_off("agy")), full(1)],
        ] {
            let routes: Vec<Option<Held>> = own.iter().cloned().map(Some).collect();
            let every_own = (0..own.len()).collect();
            assert_eq!(look(&routes, &[None]), (Look::Held(own), every_own));
        }
    }

    #[test]
    fn a_look_ends_at_a_route_that_cant_be_read() {
        let look = look_over(1, 2, |route, _| match route {
            0 => Ok(Some(Held::Limited(until(60)))),
            _ => Err("unreadable"),
        });
        assert_eq!(look, Err("unreadable"));
    }

    #[test]
    fn a_run_waits_on_the_first_full_route_before_any_limit() {
        let held = || {
            holding(vec![
                Held::TurnedOff(turned_off("agy")),
                Held::Limited(until(60)),
                full(1),
                full(2),
            ])
        };
        assert_eq!(
            held(),
            Holding::Slot { route: 2, max_runs: 1 },
            "a slot frees up when any run ends, and a limit may not for hours"
        );
        assert!(held().waits(false), "a slot needs no asking to wait for");
        assert_eq!(held().waits_on(), (2, full(1)));
    }

    #[test]
    fn a_run_asked_to_wait_out_its_limits_waits_on_the_first_even_if_another_lifts_sooner() {
        let held = || {
            holding(vec![
                Held::TurnedOff(turned_off("agy")),
                Held::Limited(until(90)),
                Held::Limited(probed()),
                Held::Limited(until(60)),
            ])
        };
        assert_eq!(
            held(),
            Holding::Limits(vec![(1, until(90)), (2, probed()), (3, until(60))]),
            "the routes left still hold the run, as limits it may wait out"
        );
        assert!(held().waits(true));
        assert!(!held().waits(false));
        assert_eq!(held().waits_on(), (1, Held::Limited(until(90))));
    }

    #[test]
    fn a_run_ends_as_turned_off_only_once_the_roster_turned_off_every_route() {
        let held = || {
            holding(vec![
                Held::TurnedOff(turned_off("agy")),
                Held::TurnedOff(turned_off("work")),
            ])
        };
        assert_eq!(
            held(),
            Holding::TurnedOff(vec![(0, turned_off("agy")), (1, turned_off("work"))])
        );
        assert!(!held().waits(true), "nothing it could wait for is left");
        assert_eq!(held().waits_on(), (0, Held::TurnedOff(turned_off("agy"))));
    }
}
