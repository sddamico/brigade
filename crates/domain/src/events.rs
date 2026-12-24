//! What brigade logs of runs and usage limits, for an orchestrator to act on:
//! the events, reading on through them from a cursor, and which of them a
//! change to the limits in effect calls for.

use crate::limits::{Cause, Lifts, LimitInEffect, Scope};
use crate::names::{AccountName, AgentName};
use crate::prelude::*;
use crate::run_id::RunId;
use crate::run_status::RunStatus;
use alloc::collections::BTreeMap;
use core::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// Increases by one with each event, and is never reused.
    pub id: u64,
    pub at: u64,
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// A run recorded its outcome: done, failed, limited or cancelled.
    RunFinished {
        run: RunId,
        agent: AgentName,
        account: AccountName,
        state: RunStatus,
    },
    /// A usage limit took effect, on one model or with no model on the whole
    /// account, or changed while in effect.
    LimitHit {
        account: AccountName,
        scope: Scope,
        lifts: Lifts,
        cause: Cause,
    },
    /// A limit reset, was cleared, or ended with a run that got through.
    LimitLifted { account: AccountName, scope: Scope },
}

/// What each kind of event is called, in the log and over MCP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventName {
    RunFinished,
    LimitHit,
    LimitLifted,
}

impl EventName {
    pub const ALL: [EventName; 3] = [EventName::RunFinished, EventName::LimitHit, EventName::LimitLifted];

    /// The event called `name`, as an MCP client names it.
    pub fn parse(name: &str) -> Option<EventName> {
        EventName::ALL.into_iter().find(|event| event.as_str() == name)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            EventName::RunFinished => "run_finished",
            EventName::LimitHit => "limit_hit",
            EventName::LimitLifted => "limit_lifted",
        }
    }
}

impl Kind {
    pub fn name(&self) -> EventName {
        match self {
            Kind::RunFinished { .. } => EventName::RunFinished,
            Kind::LimitHit { .. } => EventName::LimitHit,
            Kind::LimitLifted { .. } => EventName::LimitLifted,
        }
    }
}

/// The limit an event is about: its account, and what on it the limit covers.
pub type LimitKey = (AccountName, Scope);

/// The event log as this brigade reads it.
#[derive(Debug, Default)]
pub struct Log {
    /// The events it can read, oldest first.
    pub events: Vec<Event>,
    /// The highest id in it, whether or not this brigade can read the event
    /// that has it, or 0 before the first.
    pub newest: u64,
}

/// Some of the events after a cursor, and the cursor to ask again with.
#[derive(Debug, PartialEq)]
pub struct Page {
    pub events: Vec<Event>,
    /// The last event here when there are more to come, otherwise the log's
    /// end, so asking again never rereads events the filter left out.
    pub next: u64,
    /// Some events after the cursor are gone: pruned from the log, or older
    /// than the caller wanted.
    pub truncated: bool,
    pub has_more: bool,
}

/// The events of `log` after `cursor`, oldest first: at most `max` of them,
/// only those named `filter` when one is given, and none older than `max_age`
/// at `now`.
pub fn page(
    log: &Log,
    cursor: u64,
    filter: Option<EventName>,
    max: usize,
    max_age: Option<Duration>,
    now: u64,
) -> Page {
    let pruned = log
        .events
        .first()
        .is_some_and(|first| first.id > cursor.saturating_add(1));
    let oldest = max_age.map(|age| now.saturating_sub(age.as_secs()));
    let wanted = |event: &&Event| event.id > cursor && filter.is_none_or(|name| event.kind.name() == name);
    let (fresh, too_old): (Vec<&Event>, Vec<&Event>) = log
        .events
        .iter()
        .filter(wanted)
        .partition(|event| oldest.is_none_or(|oldest| event.at >= oldest));
    let has_more = fresh.len() > max;
    let events: Vec<Event> = fresh.into_iter().take(max).cloned().collect();
    let end = log.newest.max(cursor);
    Page {
        next: match events.last() {
            Some(last) if has_more => last.id,
            _ => end,
        },
        events,
        truncated: pruned || !too_old.is_empty(),
        has_more,
    }
}

/// The events that bring a log holding `logged` up to date with `current`, the
/// limits in effect: a `limit_hit` for each that it doesn't have as it is now,
/// and a `limit_lifted` for each it has that's no longer in effect. On an
/// account that isn't `watched`, whether a limit lifted can't be told, so none
/// is said to have.
pub fn limit_changes(
    logged: &[Event],
    current: &BTreeMap<LimitKey, LimitInEffect>,
    watched: impl Fn(&AccountName) -> bool,
) -> Vec<Kind> {
    let mut latest: BTreeMap<LimitKey, &Kind> = BTreeMap::new();
    for event in logged {
        if let Kind::LimitHit { account, scope, .. } | Kind::LimitLifted { account, scope } = &event.kind {
            latest.insert((account.clone(), scope.clone()), &event.kind);
        }
    }
    let mut kinds = Vec::new();
    for (key, limit) in current {
        let hit = Kind::LimitHit {
            account: key.0.clone(),
            scope: limit.scope.clone(),
            lifts: limit.lifts.clone(),
            cause: limit.cause.clone(),
        };
        // An orchestrator schedules from the latest `limit_hit`, so a limit
        // that moves its reset, doubles its backoff, gets a probe or another
        // cause without lifting is logged again.
        if latest.get(key) != Some(&&hit) {
            kinds.push(hit);
        }
    }
    for (key, kind) in latest {
        if watched(&key.0) && matches!(kind, Kind::LimitHit { .. }) && !current.contains_key(&key) {
            let (account, scope) = key;
            kinds.push(Kind::LimitLifted { account, scope });
        }
    }
    kinds
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::{UsedUp, Window};
    use crate::names::named;
    use alloc::vec;

    fn logged(events: impl Into<Vec<Event>>) -> Log {
        let events = events.into();
        let newest = events.last().map_or(0, |e| e.id);
        Log { events, newest }
    }

    fn finish(id: u64, at: u64) -> Event {
        let kind = finished("sol-000001");
        Event { id, at, kind }
    }

    fn lift(id: u64, at: u64) -> Event {
        let kind = Kind::LimitLifted {
            account: named("agy"),
            scope: Scope::Account,
        };
        Event { id, at, kind }
    }

    fn finished(run: &str) -> Kind {
        Kind::RunFinished {
            run: RunId::parse(run).unwrap(),
            agent: named("sol"),
            account: named("codex"),
            state: RunStatus::Done,
        }
    }

    fn ids(page: &Page) -> Vec<u64> {
        page.events.iter().map(|event| event.id).collect()
    }

    #[test]
    fn a_page_stops_at_max_and_says_there_is_more() {
        let log = logged([
            finish(1, 0),
            lift(2, 0),
            finish(3, 0),
            lift(4, 0),
            finish(5, 0),
            lift(6, 0),
        ]);
        let first = page(&log, 0, Some(EventName::RunFinished), 2, None, 0);
        assert_eq!(ids(&first), [1, 3]);
        assert!(first.has_more);
        assert_eq!(first.next, 3, "the next page starts after the last event of this one");

        let rest = page(&log, first.next, Some(EventName::RunFinished), 2, None, 0);
        assert_eq!(ids(&rest), [5]);
        assert!(!rest.has_more);
        assert_eq!(
            rest.next, 6,
            "nothing is left, so the cursor passes the other events too"
        );

        assert_eq!(
            ids(&page(&log, 2, None, 3, None, 0)),
            [3, 4, 5],
            "every name, unfiltered"
        );
    }

    #[test]
    fn a_cursor_older_than_the_log_is_truncated() {
        let pruned = logged([finish(4, 0), finish(5, 0)]);
        assert!(page(&pruned, 1, None, 10, None, 0).truncated, "events 2 and 3 are gone");
        assert!(!page(&pruned, 3, None, 10, None, 0).truncated);
        assert!(
            !page(&Log::default(), 3, None, 10, None, 0).truncated,
            "an empty log lost nothing"
        );

        let log = logged([finish(1, 100), finish(2, 900)]);
        let recent = page(&log, 0, None, 10, Some(Duration::from_secs(200)), 1_000);
        assert_eq!(ids(&recent), [2]);
        assert!(recent.truncated, "event 1 is older than the caller asked for");
    }

    #[test]
    fn an_empty_page_moves_the_cursor_to_the_logs_end() {
        let log = logged([finish(1, 0), lift(2, 0), lift(3, 0)]);
        let none = page(&log, 1, Some(EventName::RunFinished), 10, None, 0);
        assert_eq!((ids(&none), none.next, none.has_more), (vec![], 3, false));
        assert_eq!(
            page(&Log::default(), 7, None, 10, None, 0).next,
            7,
            "a cursor never moves back"
        );
    }

    #[test]
    fn a_full_page_with_nothing_after_it_has_no_more() {
        let log = logged([finish(1, 0), finish(2, 0), lift(3, 0)]);
        let all_of_them = page(&log, 0, Some(EventName::RunFinished), 2, None, 0);
        assert_eq!((all_of_them.has_more, all_of_them.next), (false, 3));
    }

    fn neon() -> Scope {
        Scope::Model("gemini-4-neon".into())
    }

    fn message(said: &str) -> Cause {
        Cause::Message(said.into())
    }

    fn quota(window: Window) -> Cause {
        Cause::Quota(UsedUp {
            name: "weekly".into(),
            window,
        })
    }

    fn hit(account: &str, scope: Scope, lifts: Lifts, cause: Cause) -> Kind {
        Kind::LimitHit {
            account: named(account),
            scope,
            lifts,
            cause,
        }
    }

    fn lifted(account: &str, scope: Scope) -> Kind {
        Kind::LimitLifted {
            account: named(account),
            scope,
        }
    }

    /// The limits in effect that `hits` say.
    fn in_effect(hits: &[&Kind]) -> BTreeMap<LimitKey, LimitInEffect> {
        hits.iter()
            .map(|&kind| match kind {
                Kind::LimitHit {
                    account,
                    scope,
                    lifts,
                    cause,
                } => {
                    let limit = LimitInEffect {
                        scope: scope.clone(),
                        since: 1_000,
                        cause: cause.clone(),
                        lifts: lifts.clone(),
                    };
                    ((account.clone(), scope.clone()), limit)
                }
                Kind::RunFinished { .. } | Kind::LimitLifted { .. } => panic!("not a limit in effect: {kind:?}"),
            })
            .collect()
    }

    /// What a log of `kinds` is missing once the limits `hits` say are in
    /// effect, with every account watched.
    fn changes(kinds: &[&Kind], hits: &[&Kind]) -> Vec<Kind> {
        limit_changes(&events(kinds), &in_effect(hits), |_| true)
    }

    fn events(kinds: &[&Kind]) -> Vec<Event> {
        (1..)
            .zip(kinds)
            .map(|(id, &kind)| Event {
                id,
                at: 1_000,
                kind: kind.clone(),
            })
            .collect()
    }

    #[test]
    fn a_limit_is_logged_again_when_any_part_of_it_changes() {
        let probe = |run: &str| Lifts::Probe(RunId::parse(run).unwrap());
        let versions = [
            hit("agy", neon(), Lifts::Until(5_000), message("out of usage")),
            hit("agy", neon(), Lifts::Until(6_000), message("out of usage")),
            hit("agy", neon(), Lifts::RetryAt(5_000), message("out of usage")),
            hit("agy", neon(), probe("neon-000001"), message("out of usage")),
            hit("agy", neon(), probe("neon-000002"), message("out of usage")),
            hit("agy", neon(), Lifts::Until(5_000), message("credits too low")),
            hit("agy", neon(), Lifts::Until(5_000), quota(Window::Unnamed)),
            hit("agy", neon(), Lifts::Until(5_000), quota(Window::Minutes(300))),
        ];
        for logged in &versions {
            for current in &versions {
                let changed = if logged == current {
                    vec![]
                } else {
                    vec![current.clone()]
                };
                assert_eq!(changes(&[logged], &[current]), changed, "after {logged:?}");
            }
        }
    }

    #[test]
    fn only_the_last_event_of_a_limit_says_whether_the_log_has_it() {
        let until = |at| hit("agy", neon(), Lifts::Until(at), message("out of usage"));
        let over = || lifted("agy", neon());

        let relogged = [&until(4_000), &until(5_000), &finished("sol-000001")];
        assert_eq!(changes(&relogged, &[&until(5_000)]), []);
        assert_eq!(changes(&relogged, &[&until(4_000)]), [until(4_000)]);
        assert_eq!(changes(&relogged, &[]), [over()], "one limit lifts once");

        let ended = [&until(5_000), &over()];
        assert_eq!(changes(&ended, &[]), []);
        assert_eq!(changes(&ended, &[&until(5_000)]), [until(5_000)]);
    }

    #[test]
    fn each_scope_of_each_account_has_limits_of_its_own() {
        let on = |account: &str, scope| hit(account, scope, Lifts::Until(5_000), message("out of usage"));
        let logged = [
            on("agy", neon()),
            on("agy", Scope::Account),
            on("other-agy", neon()),
            on("codex", Scope::Account),
        ];
        let current = [
            on("claude", Scope::Account),
            on("agy", neon()),
            on("codex", Scope::Model("gpt-6".into())),
        ];
        assert_eq!(
            changes(&logged.each_ref(), &current.each_ref()),
            [
                on("claude", Scope::Account),
                on("codex", Scope::Model("gpt-6".into())),
                lifted("agy", Scope::Account),
                lifted("codex", Scope::Account),
                lifted("other-agy", neon()),
            ]
        );
    }

    #[test]
    fn a_limit_on_an_account_nobody_watches_isnt_known_to_have_lifted() {
        let on = |account: &str| hit(account, Scope::Account, Lifts::Until(5_000), message("out of usage"));
        let logged = events(&[&on("agy"), &on("codex")]);
        assert_eq!(
            limit_changes(&logged, &BTreeMap::new(), |account| account.as_str() != "agy"),
            [lifted("codex", Scope::Account)]
        );
    }
}
