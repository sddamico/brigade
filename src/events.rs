//! The event log: what happened to runs and usage limits, in order, so an
//! orchestrator can wait for the next thing instead of polling, and catch up on
//! what it missed after reconnecting. A run appends `run_finished` when it
//! records its outcome. Limits change in many places, and lift by themselves
//! when their reset time passes, so `reconcile` appends `limit_hit` and
//! `limit_lifted` by comparing the accounts' state with what the log last said.

use crate::accounts::{self, Unreadable};
use crate::json;
use crate::limits::{At, Cause, Lifts, LimitInEffect, Scope};
use crate::lock::write_atomic;
use crate::roster::Roster;
use crate::run_id::RunId;
use crate::run_status::RunStatus;
use crate::settings::Settings;
use crate::stored::limit::{StoredCause, StoredLifts, scope};
use crate::stored::text;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Increases by one with each event, and is never reused.
    pub id: u64,
    pub at: u64,
    #[serde(flatten)]
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "name", content = "data", rename_all = "snake_case")]
pub enum Kind {
    /// A run recorded its outcome: done, failed, limited or cancelled.
    RunFinished {
        #[serde(with = "text")]
        run: RunId,
        agent: String,
        account: String,
        #[serde(with = "text")]
        state: RunStatus,
    },
    /// A usage limit took effect, on one model or with no model on the whole
    /// account, or changed while in effect.
    LimitHit {
        account: String,
        #[serde(rename = "model", default, skip_serializing_if = "Scope::is_account", with = "scope")]
        scope: Scope,
        /// One of `until`, `retry_at` and `probe`.
        #[serde(flatten, with = "StoredLifts")]
        lifts: Lifts,
        /// The harness's `message` about it, or the `quota` that is used up.
        #[serde(flatten, with = "StoredCause")]
        cause: Cause,
    },
    /// A limit reset, was cleared, or ended with a run that got through.
    LimitLifted {
        account: String,
        #[serde(rename = "model", default, skip_serializing_if = "Scope::is_account", with = "scope")]
        scope: Scope,
    },
}

/// What each kind of event is called in the log and over MCP.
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
type LimitKey = (String, Scope);

fn log_file(state_dir: &Path) -> PathBuf {
    state_dir.join("events.jsonl")
}

/// Why the event log couldn't be read or brought up to date.
#[derive(Debug)]
pub enum LogError {
    /// The log is there and can't be read. Nothing is added to it then: its
    /// newest id isn't known, so the next event could reuse one.
    Unreadable { file: PathBuf, error: io::Error },
    /// The log couldn't be locked or written.
    Unwritten(String),
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LogError::Unreadable { file, error } => write!(f, "can't read the event log {}: {error}", file.display()),
            LogError::Unwritten(error) => f.write_str(error),
        }
    }
}

fn lock(state_dir: &Path) -> Result<crate::lock::FileLock, LogError> {
    crate::lock::lock(&state_dir.join("events.lock")).map_err(LogError::Unwritten)
}

/// The log as this brigade reads it.
#[derive(Debug, Default)]
struct Log {
    /// The events it can read, oldest first.
    events: Vec<Event>,
    /// The highest id of any line, read or not, or 0 before the first.
    newest: u64,
    /// The last line was cut short, as by a disk that filled up, so the next
    /// event has to start a line of its own.
    cut_short: bool,
}

/// What every line of the log has, whatever its event. Read apart from the
/// event, so a line this brigade can't read, such as an event an older one
/// wrote, still holds its id, and the next event doesn't reuse it.
#[derive(Deserialize)]
struct Stamp {
    id: u64,
    at: u64,
}

/// Each line of the log with its stamp, leaving out any that has none.
fn stamped(text: &str) -> impl Iterator<Item = (&str, Stamp)> {
    text.lines()
        .filter_map(|line| Some((line, serde_json::from_str(line).ok()?)))
}

/// The log's text, empty before the first event. A line cut short inside a
/// character isn't UTF-8, and mustn't cost the lines around it.
fn read_text(state_dir: &Path) -> Result<String, LogError> {
    let file = log_file(state_dir);
    match fs::read(&file) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(LogError::Unreadable { file, error }),
    }
}

fn read(state_dir: &Path) -> Result<Log, LogError> {
    let text = read_text(state_dir)?;
    let mut log = Log {
        cut_short: !text.is_empty() && !text.ends_with('\n'),
        ..Log::default()
    };
    for (line, stamp) in stamped(&text) {
        log.newest = log.newest.max(stamp.id);
        log.events.extend(serde_json::from_str(line).ok());
    }
    Ok(log)
}

/// The newest event's id, or 0 before the first.
pub fn latest(settings: &Settings) -> Result<u64, LogError> {
    Ok(read(&settings.state_dir)?.newest)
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

/// The events after `cursor`, oldest first: at most `max` of them, only those
/// named `filter` when one is given, and none older than `max_age` at `now`.
pub fn after(
    settings: &Settings,
    cursor: u64,
    filter: Option<EventName>,
    max: usize,
    max_age: Option<Duration>,
    now: u64,
) -> Result<Page, LogError> {
    Ok(page(&read(&settings.state_dir)?, cursor, filter, max, max_age, now))
}

fn page(log: &Log, cursor: u64, filter: Option<EventName>, max: usize, max_age: Option<Duration>, now: u64) -> Page {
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

/// Appends events for what happened, leaving out a run already reported.
fn append(state_dir: &Path, log: &Log, kinds: Vec<Kind>, now: u64) -> Result<(), LogError> {
    let reported: BTreeSet<&RunId> = log
        .events
        .iter()
        .filter_map(|e| match &e.kind {
            Kind::RunFinished { run, .. } => Some(run),
            Kind::LimitHit { .. } | Kind::LimitLifted { .. } => None,
        })
        .collect();
    let mut next = log.newest.saturating_add(1);
    let mut lines = String::new();
    for kind in kinds {
        if let Kind::RunFinished { run, .. } = &kind
            && reported.contains(run)
        {
            continue;
        }
        let event = Event {
            id: next,
            at: now,
            kind,
        };
        lines.push_str(&json::compact(&event));
        lines.push('\n');
        next = next.saturating_add(1);
    }
    if lines.is_empty() {
        return Ok(());
    }
    if log.cut_short {
        lines.insert(0, '\n');
    }
    let path = log_file(state_dir);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| LogError::Unwritten(format!("can't open {}: {e}", path.display())))?;
    file.write_all(lines.as_bytes())
        .map_err(|e| LogError::Unwritten(format!("can't write {}: {e}", path.display())))
}

/// Appends a `run_finished` for each of `runs` that the log doesn't have yet.
pub fn runs_finished(settings: &Settings, runs: Vec<Kind>) -> Result<(), LogError> {
    let state_dir = &settings.state_dir;
    let _lock = lock(state_dir)?;
    append(state_dir, &read(state_dir)?, runs, settings.now())
}

/// Appends a `limit_hit` for each limit in effect that the log doesn't have
/// as it is now, and a `limit_lifted` for each the log has that's no longer
/// in effect, on the roster's accounts. A limit a run is probing is in
/// effect. Returns the accounts whose state it can't read, which get no
/// events.
pub fn reconcile(settings: &Settings, roster: &Roster, at: At<'_>) -> Result<Vec<Unreadable>, LogError> {
    let _lock = lock(&settings.state_dir)?;
    let log = read(&settings.state_dir)?;
    let mut latest: BTreeMap<LimitKey, &Kind> = BTreeMap::new();
    for event in &log.events {
        if let Kind::LimitHit { account, scope, .. } | Kind::LimitLifted { account, scope } = &event.kind {
            latest.insert((account.clone(), scope.clone()), &event.kind);
        }
    }
    let (current, unreadable) = limits(settings, roster, at);
    let mut kinds = Vec::new();
    for (key, limit) in &current {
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
        // brigade no longer reads an account that left the roster, or one
        // whose state it couldn't read, so it can't tell whether its limit
        // lifted, and says nothing.
        let watched = roster.account(&key.0).is_some() && !unreadable.iter().any(|u| u.account == key.0);
        if watched && matches!(kind, Kind::LimitHit { .. }) && !current.contains_key(&key) {
            let (account, scope) = key;
            kinds.push(Kind::LimitLifted { account, scope });
        }
    }
    append(&settings.state_dir, &log, kinds, at.now)?;
    Ok(unreadable)
}

/// What holds runs back now on each scope of the roster's accounts, one limit
/// a scope, and the accounts whose state can't be read.
fn limits(settings: &Settings, roster: &Roster, at: At<'_>) -> (BTreeMap<LimitKey, LimitInEffect>, Vec<Unreadable>) {
    let mut limits = BTreeMap::new();
    let mut unreadable = Vec::new();
    for account in roster.accounts() {
        let state = match accounts::load(settings, &account.name) {
            Ok(state) => state,
            Err(error) => {
                unreadable.push(error);
                continue;
            }
        };
        let routes: Vec<String> = roster
            .routes_on(&account.name)
            .into_iter()
            .filter_map(|route| route.limit_model(&settings.env).ok())
            .collect();
        let routed: Vec<&str> = routes.iter().map(String::as_str).collect();
        for limit in state.in_effect(&routed, at) {
            limits.insert((account.name.clone(), limit.scope.clone()), limit);
        }
    }
    (limits, unreadable)
}

/// Drops lines older than `keep`, but never the newest, so ids keep counting
/// up from it.
pub(crate) fn prune(settings: &Settings, keep: Duration) -> Result<(), LogError> {
    let state_dir = &settings.state_dir;
    let _lock = lock(state_dir)?;
    let text = read_text(state_dir)?;
    let cutoff = settings.now().saturating_sub(keep.as_secs());
    let newest = stamped(&text).map(|(_, stamp)| stamp.id).max();
    let kept: Vec<&str> = stamped(&text)
        .filter(|(_, stamp)| stamp.at > cutoff || Some(stamp.id) == newest)
        .map(|(line, _)| line)
        .collect();
    if kept.len() == text.lines().count() {
        return Ok(());
    }
    let mut pruned = String::new();
    for line in kept {
        pruned.push_str(line);
        pruned.push('\n');
    }
    write_atomic(&log_file(state_dir), pruned.as_bytes()).map_err(LogError::Unwritten)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::settings;
    use crate::limits::{AccountState, Covers, Lifts, Quota, UsedUp, Window};
    use crate::roster_file;
    use std::os::unix::fs::PermissionsExt;

    fn going(_: &RunId) -> bool {
        true
    }

    fn ended(_: &RunId) -> bool {
        false
    }

    fn at_going(now: u64) -> At<'static> {
        At::new(now, &going)
    }

    fn at_ended(now: u64) -> At<'static> {
        At::new(now, &ended)
    }

    fn run(id: &str) -> RunId {
        RunId::parse(id).unwrap()
    }

    fn run_finished(
        settings: &Settings,
        run: &RunId,
        agent: &str,
        account: &str,
        state: RunStatus,
    ) -> Result<(), LogError> {
        let kind = Kind::RunFinished {
            run: run.clone(),
            agent: agent.into(),
            account: account.into(),
            state,
        };
        runs_finished(settings, vec![kind])
    }

    fn all(settings: &Settings) -> Vec<Event> {
        read(&settings.state_dir).unwrap().events
    }

    fn logged(events: impl Into<Vec<Event>>) -> Log {
        let events = events.into();
        let newest = events.last().map_or(0, |e| e.id);
        Log {
            events,
            newest,
            cut_short: false,
        }
    }

    /// Appends a `limit_hit` as brigade 0.13.0 logged a backoff limit, with
    /// none of `until`, `retry_at` and `probe`, which this brigade can't read.
    fn log_old_backoff_hit(settings: &Settings, id: u64, at: u64) {
        let line = format!(
            r#"{{"id":{id},"at":{at},"name":"limit_hit","data":{{"account":"agy","model":"gemini-4-neon","message":"credits too low"}}}}"#
        );
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(log_file(&settings.state_dir))
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }

    fn limit_events(settings: &Settings) -> Vec<EventName> {
        all(settings)
            .iter()
            .filter(|e| matches!(e.kind, Kind::LimitHit { .. } | Kind::LimitLifted { .. }))
            .map(|e| e.kind.name())
            .collect()
    }

    fn finish(id: u64, at: u64) -> Event {
        let kind = finished("sol-000001");
        Event { id, at, kind }
    }

    fn lift(id: u64, at: u64) -> Event {
        let kind = Kind::LimitLifted {
            account: "agy".into(),
            scope: Scope::Account,
        };
        Event { id, at, kind }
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

    const NEON: &str = "gemini-4-neon";

    fn change(settings: &Settings, f: impl FnOnce(&mut AccountState)) {
        accounts::update(settings, "agy", f).saved().unwrap();
    }

    /// A backoff limit on agy's gemini-4-neon recorded at 1000; returns when
    /// the backoff runs out.
    fn backoff(settings: &Settings) -> u64 {
        let mut ran_out = 0;
        change(settings, |state| {
            let limit = state.record_limit(&Scope::Model(NEON.into()), "credits too low", None, 1_000);
            ran_out = match limit.lifts {
                Lifts::RetryAt(at) => at,
                lifts @ (Lifts::Until(_) | Lifts::Probe(_)) => {
                    panic!("a limit with no reset time backs off: {lifts:?}")
                }
            };
        });
        ran_out
    }

    /// The same, which a run then probes.
    fn probed_limit(settings: &Settings) -> u64 {
        let ran_out = backoff(settings);
        change(settings, |state| state.claim_probe(NEON, &run("neon-000001"), ran_out));
        ran_out
    }

    #[test]
    fn a_limit_isnt_lifted_while_a_run_probes_it() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::built_in();
        let ran_out = backoff(&settings);
        reconcile(&settings, &roster, at_going(1_000)).unwrap();
        // Once the backoff runs out, one run may try the limit.
        reconcile(&settings, &roster, at_going(ran_out)).unwrap();
        assert_eq!(limit_events(&settings), [EventName::LimitHit, EventName::LimitLifted]);

        change(&settings, |state| state.claim_probe(NEON, &run("neon-000001"), ran_out));
        reconcile(&settings, &roster, at_going(ran_out + 60)).unwrap();
        reconcile(&settings, &roster, at_going(ran_out + 600)).unwrap();
        assert_eq!(
            limit_events(&settings),
            [EventName::LimitHit, EventName::LimitLifted, EventName::LimitHit],
            "the probe holds other runs, so the limit is in effect until it ends"
        );
    }

    /// The data of each `limit_hit` in the log, oldest first.
    fn hits(settings: &Settings) -> Vec<serde_json::Value> {
        all(settings)
            .iter()
            .filter(|e| e.kind.name() == EventName::LimitHit)
            .map(|e| json::at(&json::value(&e.kind), &["data"]).clone())
            .collect()
    }

    #[test]
    fn a_limit_that_changes_while_in_effect_is_logged_again() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::built_in();
        change(&settings, |state| {
            state.record_limit(&Scope::Account, "session limit", Some(5_000), 1_000);
        });
        reconcile(&settings, &roster, at_going(1_000)).unwrap();
        reconcile(&settings, &roster, at_going(1_100)).unwrap();
        // A run that started before the session limit hits the weekly one.
        change(&settings, |state| {
            state.record_limit(&Scope::Account, "weekly limit", Some(90_000), 1_200);
        });
        reconcile(&settings, &roster, at_going(1_300)).unwrap();
        reconcile(&settings, &roster, at_going(1_400)).unwrap();
        assert_eq!(
            hits(&settings),
            [
                serde_json::json!({"account": "agy", "until": 5_000, "message": "session limit"}),
                serde_json::json!({"account": "agy", "until": 90_000, "message": "weekly limit"}),
            ]
        );
        assert_eq!(limit_events(&settings), [EventName::LimitHit, EventName::LimitHit]);
    }

    #[test]
    fn an_account_under_two_used_up_quotas_is_logged_with_the_one_that_lifts_last() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::built_in();
        let used_up = |name: &str, resets_at: u64| Quota {
            name: name.into(),
            window: Window::Unnamed,
            used: 1.0,
            resets_at: Some(resets_at),
            covers: Covers::All,
        };
        let read = |weekly_resets: u64, at: u64| {
            change(&settings, |state| {
                state.record_quotas(vec![used_up("five-hour", 5_000), used_up("weekly", weekly_resets)], at)
            });
        };
        read(90_000, 1_000);
        reconcile(&settings, &roster, at_going(1_000)).unwrap();
        // A later read finds the weekly quota's reset has moved.
        read(95_000, 1_100);
        reconcile(&settings, &roster, at_going(1_100)).unwrap();
        assert_eq!(
            hits(&settings),
            [
                serde_json::json!({"account": "agy", "until": 90_000, "quota": {"name": "weekly"}}),
                serde_json::json!({"account": "agy", "until": 95_000, "quota": {"name": "weekly"}}),
            ],
            "the weekly quota holds the account longest, as `capacity` shows it"
        );
    }

    #[test]
    fn an_account_that_left_the_roster_logs_nothing_for_its_limits() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            file,
            "[[account]]\nname = \"a-second-agy\"\nharness = \"agy\"\nagents = [\"neon\"]"
        )
        .unwrap();
        let with_it = roster_file::load(file.path()).unwrap();
        accounts::update(&settings, "a-second-agy", |state| {
            state.record_limit(&Scope::Account, "credits too low", Some(90_000), 1_000);
        })
        .saved()
        .unwrap();
        reconcile(&settings, &with_it, at_going(1_000)).unwrap();
        assert_eq!(limit_events(&settings), [EventName::LimitHit]);

        reconcile(&settings, &roster_file::built_in(), at_going(1_100)).unwrap();
        assert_eq!(limit_events(&settings), [EventName::LimitHit], "its limit never lifted");
    }

    #[test]
    fn a_backoff_limits_event_says_when_one_run_may_try_it() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let ran_out = backoff(&settings);
        reconcile(&settings, &roster_file::built_in(), at_going(1_000)).unwrap();
        assert_eq!(
            hits(&settings),
            [serde_json::json!({"account": "agy", "model": NEON, "retry_at": ran_out, "message": "credits too low"})]
        );
    }

    #[test]
    fn a_probed_limits_event_names_the_probe() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::built_in();
        let ran_out = backoff(&settings);
        reconcile(&settings, &roster, at_going(1_000)).unwrap();
        change(&settings, |state| state.claim_probe(NEON, &run("neon-000001"), ran_out));
        reconcile(&settings, &roster, at_going(ran_out + 60)).unwrap();
        reconcile(&settings, &roster, at_going(ran_out + 600)).unwrap();
        let hits = hits(&settings);
        assert_eq!(hits.len(), 2, "one probe is one event: {hits:?}");
        assert_eq!(hits[1]["probe"], "neon-000001");
        assert!(hits[1].get("retry_at").is_none(), "{}", hits[1]);
    }

    #[test]
    fn a_probe_limited_again_logs_the_doubled_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::built_in();
        let ran_out = probed_limit(&settings);
        reconcile(&settings, &roster, at_going(ran_out + 60)).unwrap();
        let doubled = accounts::update(&settings, "agy", |state| {
            state
                .record_limit(&Scope::Model(NEON.into()), "credits too low", None, ran_out + 120)
                .lifts
        })
        .saved()
        .unwrap();
        reconcile(&settings, &roster, at_ended(ran_out + 180)).unwrap();
        let Lifts::RetryAt(retry_at) = doubled else {
            panic!("the probe's limit backs off again: {doubled:?}");
        };
        let hits = hits(&settings);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[1]["retry_at"], retry_at);
        assert_eq!(limit_events(&settings), [EventName::LimitHit, EventName::LimitHit]);
    }

    #[test]
    fn a_model_limit_isnt_lifted_when_an_account_limit_hits() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::built_in();
        let ran_out = probed_limit(&settings);
        reconcile(&settings, &roster, at_going(ran_out + 60)).unwrap();
        change(&settings, |state| {
            state.record_limit(&Scope::Account, "try again later", Some(ran_out + 5_000), ran_out + 100);
        });
        reconcile(&settings, &roster, at_going(ran_out + 120)).unwrap();
        let limits: Vec<(EventName, Scope)> = all(&settings)
            .into_iter()
            .filter_map(|e| match e.kind {
                Kind::LimitHit { scope, .. } => Some((EventName::LimitHit, scope)),
                Kind::LimitLifted { scope, .. } => Some((EventName::LimitLifted, scope)),
                Kind::RunFinished { .. } => None,
            })
            .collect();
        assert_eq!(
            limits,
            [
                (EventName::LimitHit, Scope::Model(NEON.into())),
                (EventName::LimitHit, Scope::Account)
            ],
            "the model's probe is still going"
        );
    }

    #[test]
    fn a_limit_event_names_its_model_or_none_for_the_account() {
        let hit = |scope: Scope| {
            serde_json::to_value(Kind::LimitHit {
                account: "agy".into(),
                scope,
                lifts: Lifts::RetryAt(2_800),
                cause: Cause::Message("credits too low".into()),
            })
            .unwrap()
        };
        let on_model = hit(Scope::Model(NEON.into()));
        assert_eq!(on_model["data"]["model"], NEON);
        let on_account = hit(Scope::Account);
        assert!(on_account["data"].get("model").is_none(), "{on_account}");
        for logged in [on_model, on_account] {
            let read: Kind = serde_json::from_value(logged.clone()).unwrap();
            assert_eq!(serde_json::to_value(read).unwrap(), logged);
        }
    }

    #[test]
    fn a_limit_event_carries_the_harnesss_message_or_the_used_up_quota() {
        let hit = |cause: Cause| Event {
            id: 1,
            at: 1_000,
            kind: Kind::LimitHit {
                account: "codex".into(),
                scope: Scope::Account,
                lifts: Lifts::Until(9_000),
                cause,
            },
        };
        let said = hit(Cause::Message("try again later".into()));
        let used_up = hit(Cause::Quota(UsedUp {
            name: "codex".into(),
            window: Window::Minutes(300),
        }));
        assert_eq!(
            serde_json::to_value(&said).unwrap()["data"],
            serde_json::json!({"account": "codex", "until": 9_000, "message": "try again later"})
        );
        assert_eq!(
            serde_json::to_value(&used_up).unwrap()["data"],
            serde_json::json!({"account": "codex", "until": 9_000,
                "quota": {"name": "codex", "window": {"minutes": 300}}})
        );
        for event in [said, used_up] {
            let line = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), event, "{line}");
        }
    }

    #[test]
    fn a_probe_that_died_lifts_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::built_in();
        let ran_out = probed_limit(&settings);
        reconcile(&settings, &roster, at_going(ran_out + 60)).unwrap();
        assert_eq!(limit_events(&settings), [EventName::LimitHit]);
        reconcile(&settings, &roster, at_ended(ran_out + 120)).unwrap();
        assert_eq!(limit_events(&settings), [EventName::LimitHit, EventName::LimitLifted]);
    }

    fn finished(run: &str) -> Kind {
        Kind::RunFinished {
            run: self::run(run),
            agent: "sol".into(),
            account: "codex".into(),
            state: RunStatus::Done,
        }
    }

    #[test]
    fn every_event_is_logged_under_its_event_name() {
        let kinds = [
            finished("sol-00000a"),
            Kind::LimitHit {
                account: "agy".into(),
                scope: Scope::Account,
                lifts: Lifts::RetryAt(2_800),
                cause: Cause::Message("credits too low".into()),
            },
            Kind::LimitLifted {
                account: "agy".into(),
                scope: Scope::Account,
            },
        ];
        for kind in kinds {
            let logged = serde_json::to_value(&kind).unwrap();
            assert_eq!(logged["name"], kind.name().as_str());
            assert_eq!(EventName::parse(logged["name"].as_str().unwrap()), Some(kind.name()));
        }
    }

    #[test]
    fn pruning_keeps_the_newest_event_so_ids_keep_counting_up() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let week = Duration::from_secs(7 * 24 * 60 * 60);
        clock.set(1_000);
        run_finished(&settings, &run("sol-00000a"), "sol", "codex", RunStatus::Done).unwrap();
        clock.set(2_000);
        run_finished(&settings, &run("sol-00000b"), "sol", "codex", RunStatus::Done).unwrap();
        clock.set(2_000 + week.as_secs() + 1);
        prune(&settings, week).unwrap();
        let kept = all(&settings);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].kind, finished("sol-00000b"));

        clock.set(3_000);
        run_finished(&settings, &run("sol-00000c"), "sol", "codex", RunStatus::Done).unwrap();
        assert_eq!(latest(&settings).unwrap(), 3);
    }

    #[test]
    fn an_event_after_a_line_brigade_cant_read_takes_the_next_id() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        clock.set(1_000);
        run_finished(&settings, &run("sol-00000a"), "sol", "codex", RunStatus::Done).unwrap();
        log_old_backoff_hit(&settings, 2, 1_000);
        assert_eq!(latest(&settings).unwrap(), 2, "a cursor for now passes the line");

        run_finished(&settings, &run("sol-00000b"), "sol", "codex", RunStatus::Done).unwrap();
        let logged: Vec<u64> = all(&settings).iter().map(|e| e.id).collect();
        assert_eq!(logged, [1, 3]);
        let page = after(&settings, 2, None, 10, None, 1_000).unwrap();
        assert_eq!(
            ids(&page),
            [3],
            "a client holding the line's id hears of the next event"
        );
    }

    #[test]
    fn a_line_cut_inside_a_character_loses_only_its_own_event() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let week = Duration::from_secs(7 * 24 * 60 * 60);
        clock.set(1_000);
        run_finished(&settings, &run("sol-00000a"), "sol", "codex", RunStatus::Done).unwrap();
        clock.set(2_000);
        run_finished(&settings, &run("sol-00000b"), "sol", "codex", RunStatus::Done).unwrap();
        let log = log_file(&settings.state_dir);
        let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(b"{\"id\":3,\"at\":2000,\"name\":\"limit_hit\",\"data\":{\"message\":\"You\xe2\x80")
            .unwrap();

        for id in ["sol-00000b", "sol-00000c"] {
            run_finished(&settings, &run(id), "sol", "codex", RunStatus::Done).unwrap();
        }
        let kinds: Vec<(u64, Kind)> = all(&settings).into_iter().map(|e| (e.id, e.kind)).collect();
        assert_eq!(
            kinds,
            [
                (1, finished("sol-00000a")),
                (2, finished("sol-00000b")),
                (3, finished("sol-00000c"))
            ]
        );

        clock.set(1_000 + week.as_secs());
        prune(&settings, week).unwrap();
        let pruned = fs::read_to_string(&log).unwrap();
        assert_eq!(pruned.lines().count(), 2, "{pruned}");
        assert_eq!(all(&settings)[0].id, 2, "event 1 was pruned");
    }

    #[test]
    fn a_log_that_cant_be_read_gets_no_events() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        run_finished(&settings, &run("sol-00000a"), "sol", "codex", RunStatus::Done).unwrap();
        let log = log_file(&settings.state_dir);
        let before = fs::read_to_string(&log).unwrap();
        backoff(&settings);

        fs::set_permissions(&log, fs::Permissions::from_mode(0o200)).unwrap();
        let finished = run_finished(&settings, &run("sol-00000b"), "sol", "codex", RunStatus::Done);
        let reconciled = reconcile(&settings, &roster_file::built_in(), at_going(1_000));
        let cursor = latest(&settings);
        fs::set_permissions(&log, fs::Permissions::from_mode(0o600)).unwrap();

        assert_eq!(fs::read_to_string(&log).unwrap(), before);
        assert!(finished.is_err() && reconciled.is_err());
        assert!(cursor.is_err(), "a cursor of 0 would replay every event: {cursor:?}");
    }

    #[test]
    fn pruning_keeps_the_newest_line_even_one_brigade_cant_read() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let week = Duration::from_secs(7 * 24 * 60 * 60);
        clock.set(1_000);
        run_finished(&settings, &run("sol-00000a"), "sol", "codex", RunStatus::Done).unwrap();
        log_old_backoff_hit(&settings, 2, 2_000);
        clock.set(2_000 + week.as_secs() + 1);
        prune(&settings, week).unwrap();
        run_finished(&settings, &run("sol-00000b"), "sol", "codex", RunStatus::Done).unwrap();
        assert_eq!(latest(&settings).unwrap(), 3);
        assert_eq!(all(&settings)[0].id, 3, "event 1 was pruned");
    }

    #[test]
    fn a_run_is_reported_finished_once() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        run_finished(&settings, &run("sol-00000a"), "sol", "codex", RunStatus::Done).unwrap();
        run_finished(&settings, &run("sol-00000a"), "sol", "codex", RunStatus::Failed).unwrap();
        assert_eq!(all(&settings).len(), 1);
    }

    #[test]
    fn pruning_drops_only_events_older_than_keep() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        for (at, id) in [(1_000, "sol-00000a"), (5_000, "sol-00000b"), (6_000, "sol-00000c")] {
            clock.set(at);
            run_finished(&settings, &run(id), "sol", "codex", RunStatus::Done).unwrap();
        }
        clock.set(7_000);
        prune(&settings, Duration::from_secs(3_000)).unwrap();
        let kept: Vec<u64> = all(&settings).iter().map(|e| e.id).collect();
        assert_eq!(kept, [2, 3]);
    }

    #[test]
    fn a_full_page_with_nothing_after_it_has_no_more() {
        let log = logged([finish(1, 0), finish(2, 0), lift(3, 0)]);
        let all_of_them = page(&log, 0, Some(EventName::RunFinished), 2, None, 0);
        assert_eq!((all_of_them.has_more, all_of_them.next), (false, 3));
    }

    #[test]
    fn a_used_up_quota_on_a_model_no_route_uses_is_reconciled() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::built_in();
        change(&settings, |state| {
            state.record_quotas(
                vec![Quota {
                    name: "Claude and GPT models".into(),
                    window: Window::Named("5h".into()),
                    used: 1.0,
                    resets_at: Some(5_000),
                    covers: Covers::Models(vec!["claude-opus-5-5".into()]),
                }],
                1_000,
            );
        });
        assert!(reconcile(&settings, &roster, at_going(1_000)).unwrap().is_empty());
        assert_eq!(
            hits(&settings),
            [serde_json::json!({
                "account": "agy",
                "model": "claude-opus-5-5",
                "until": 5_000,
                "quota": {"name": "Claude and GPT models", "window": {"named": "5h"}},
            })]
        );
        assert!(reconcile(&settings, &roster, at_going(5_000)).unwrap().is_empty());
        assert_eq!(limit_events(&settings), [EventName::LimitHit, EventName::LimitLifted]);
    }

    #[test]
    fn an_unreadable_account_is_returned_without_stopping_others_or_lifting_its_limits() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = settings(dir.path());
        let roster = roster_file::built_in();
        accounts::update(&settings, "claude", |state| {
            state.record_limit(&Scope::Account, "weekly limit", Some(9_000), 1_000);
        })
        .saved()
        .unwrap();
        assert!(reconcile(&settings, &roster, at_going(1_000)).unwrap().is_empty());
        assert_eq!(limit_events(&settings), [EventName::LimitHit]);

        write_atomic(&settings.state_dir.join("accounts/claude.json"), b"{broken").unwrap();
        accounts::update(&settings, "codex", |state| {
            state.record_limit(&Scope::Account, "out of usage", Some(9_000), 1_100);
        })
        .saved()
        .unwrap();

        let logged = || -> Vec<(String, EventName)> {
            all(&settings)
                .into_iter()
                .filter_map(|event| match event.kind {
                    Kind::LimitHit { account, .. } => Some((account, EventName::LimitHit)),
                    Kind::LimitLifted { account, .. } => Some((account, EventName::LimitLifted)),
                    Kind::RunFinished { .. } => None,
                })
                .collect()
        };
        let mut expected = vec![
            ("claude".to_string(), EventName::LimitHit),
            ("codex".to_string(), EventName::LimitHit),
        ];
        let unreadable = reconcile(&settings, &roster, at_going(1_100)).unwrap();
        let accounts: Vec<&str> = unreadable.iter().map(|error| error.account.as_str()).collect();
        assert_eq!(accounts, ["claude"]);
        assert_eq!(logged(), expected, "whether claude's limit lifted isn't known");

        accounts::clear(&settings, "claude", at_going(1_200)).unwrap();
        assert!(reconcile(&settings, &roster, at_going(1_200)).unwrap().is_empty());
        expected.push(("claude".to_string(), EventName::LimitLifted));
        assert_eq!(logged(), expected);
    }

    #[test]
    fn a_finished_runs_line_with_an_id_or_state_brigade_doesnt_know_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let finished = |id: u64, run: &str, state: &str| {
            format!(
                r#"{{"id":{id},"at":1000,"name":"run_finished","data":{{"run":"{run}","agent":"neon","account":"agy","state":"{state}"}}}}"#
            )
        };
        let lines = [
            finished(1, "neon-000001", "done"),
            finished(2, "../neon", "done"),
            finished(3, "neon-000003", "Done"),
            finished(4, "neon-000004", "lost"),
        ];
        write_atomic(&log_file(dir.path()), lines.join("\n").as_bytes()).unwrap();
        let read: Vec<u64> = read(dir.path()).unwrap().events.iter().map(|event| event.id).collect();
        assert_eq!(read, [1, 4]);
    }

    #[test]
    fn stored_events_are_kept_byte_for_byte() {
        crate::stored_fixtures::assert_kept("events", |kept| {
            let [read_in, written_in] = [(); 2].map(|()| tempfile::tempdir().unwrap());
            write_atomic(&log_file(read_in.path()), kept).unwrap();
            for Event { id, at, kind } in read(read_in.path()).unwrap().events {
                let before = Log {
                    newest: id - 1,
                    ..Log::default()
                };
                append(written_in.path(), &before, vec![kind], at).unwrap();
            }
            read_text(written_in.path()).unwrap().into_bytes()
        });
    }
}
