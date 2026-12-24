//! brigade's events: the `next_event` tool, and MCP's Events extension, which
//! lists them, polls for them and streams them. A server that is asked for
//! events first brings the log's limit events up to date.

use super::connection::{Failure, Request};
use super::lock;
use crate::output::say;
use crate::views::event::EventView;
use crate::wording::{Kinded, Reader};
use brigade_backend::accounts::Unreadable;
use brigade_backend::events::{self, LogError};
use brigade_backend::json;
use brigade_backend::roster_file;
use brigade_backend::runs;
use brigade_backend::settings::Settings;
use brigade_domain::events::{Event, EventName};
use brigade_domain::limits::At;
use brigade_domain::run_id::RunId;
use brigade_domain::run_status::RunStatus;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The Events extension's own code.
const UNKNOWN_EVENT: i64 = -32023;
const SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";
/// How soon a client that polls for events should ask again.
const NEXT_POLL_MS: u64 = 5_000;
const EVENT_POLL: Duration = Duration::from_secs(1);
const HEARTBEAT_MS: (u64, u64, u64) = (5_000, 30_000, 120_000);
const MAX_EVENTS: usize = 100;

/// Why `next_event` has no events to give.
pub(super) enum NextEventError {
    /// The cursor isn't one brigade gave, and what's wrong with it.
    Cursor(String),
    Log(LogError),
}

impl From<LogError> for NextEventError {
    fn from(error: LogError) -> NextEventError {
        NextEventError::Log(error)
    }
}

impl From<LogError> for Failure {
    fn from(error: LogError) -> Failure {
        Failure::internal(error.to_string())
    }
}

#[derive(Default)]
struct Reconciliation {
    last: Option<Instant>,
    reported: HashSet<String>,
    unreadable: Vec<Unreadable>,
}

pub(super) struct Events {
    settings: Arc<Settings>,
    reconciliation: Mutex<Reconciliation>,
}

impl Events {
    pub(super) fn new(settings: Arc<Settings>) -> Events {
        Events {
            settings,
            reconciliation: Mutex::default(),
        }
    }

    /// Brings the log's limit events up to date. A request for events reads
    /// the log only after this, so what it gets is never behind the limits
    /// `capacity` would show it. Returns the accounts whose state can't be
    /// read, which it can't say that of.
    fn reconcile(&self) -> Vec<Unreadable> {
        let mut reconciliation = lock(&self.reconciliation);
        self.reconcile_with(&mut reconciliation);
        reconciliation.unreadable.clone()
    }

    /// The same for a request that is waiting and looks again: at most once a
    /// second however many of them wait.
    fn reconcile_if_due(&self) -> Vec<Unreadable> {
        let mut reconciliation = lock(&self.reconciliation);
        if reconciliation.last.is_none_or(|at| at.elapsed() >= EVENT_POLL) {
            self.reconcile_with(&mut reconciliation);
        }
        reconciliation.unreadable.clone()
    }

    fn reconcile_with(&self, reconciliation: &mut Reconciliation) {
        reconciliation.last = Some(Instant::now());
        let result = roster_file::load(&self.settings.roster_file)
            .map_err(|e| e.to_string())
            .and_then(|roster| {
                let alive = |id: &RunId| runs::is_going(&self.settings, id);
                events::reconcile(&self.settings, &roster, At::new(self.settings.now(), &alive))
                    .map_err(|e| e.to_string())
            });
        let (unreadable, errors) = match result {
            Ok(unreadable) => {
                let errors = unreadable.iter().map(|u| u.message(Reader::CommandLine)).collect();
                (unreadable, errors)
            }
            Err(error) => (Vec::new(), vec![error]),
        };
        reconciliation.unreadable = unreadable;
        for error in errors {
            if reconciliation.reported.insert(error.clone()) {
                say(format_args!("brigade: couldn't reconcile limit events: {error}\n"));
            }
        }
    }

    /// The events after `cursor`, waiting up to `within` for one, or none and
    /// a cursor for now.
    pub(super) fn next(
        &self,
        cursor: Option<&str>,
        within: Duration,
        reader: Reader<'_>,
        request: &Request,
    ) -> Result<Value, NextEventError> {
        let mut unreadable = self.reconcile();
        let page = |events: &[Event], cursor: u64, truncated: bool, unreadable: &[Unreadable]| {
            let occurrences: Vec<Value> = events.iter().map(occurrence).collect();
            let mut reply = json!({
                "events": occurrences,
                "cursor": cursor.to_string(),
                "truncated": truncated,
            });
            if !unreadable.is_empty() {
                let accounts: Vec<Value> = unreadable
                    .iter()
                    .map(|u| json!({ "account": u.account.as_str(), "message": u.message(reader) }))
                    .collect();
                json::set(&mut reply, "unreadable_accounts", json!(accounts));
            }
            reply
        };
        let Some(cursor) = cursor else {
            return Ok(page(&[], events::latest(&self.settings)?, false, &unreadable));
        };
        let cursor = parse_cursor(cursor).map_err(NextEventError::Cursor)?;
        let started = Instant::now();
        loop {
            let found = events::after(&self.settings, cursor, None, MAX_EVENTS, None, self.settings.now())?;
            if !found.events.is_empty() || started.elapsed() >= within || request.should_stop() {
                return Ok(page(&found.events, found.next, found.truncated, &unreadable));
            }
            std::thread::sleep(EVENT_POLL);
            unreadable = self.reconcile_if_due();
        }
    }

    pub(super) fn poll(&self, params: &Value) -> Result<Value, Failure> {
        let name = event_name(params)?;
        let Some(cursor) = params["cursor"].as_str() else {
            return Ok(json!({
                "events": [],
                "cursor": events::latest(&self.settings)?.to_string(),
                "truncated": false,
                "hasMore": false,
                "nextPollMs": NEXT_POLL_MS,
            }));
        };
        let cursor = parse_cursor(cursor).map_err(Failure::invalid)?;
        let max_events = params["maxEvents"]
            .as_u64()
            .map_or(MAX_EVENTS, |n| usize::try_from(n).unwrap_or(usize::MAX))
            .max(1);
        self.reconcile();
        let now = self.settings.now();
        let page = events::after(&self.settings, cursor, Some(name), max_events, max_age(params), now)?;
        let occurrences: Vec<Value> = page.events.iter().map(occurrence).collect();
        Ok(json!({
            "events": occurrences,
            "cursor": page.next.to_string(),
            "truncated": page.truncated,
            "hasMore": page.has_more,
            "nextPollMs": NEXT_POLL_MS,
        }))
    }

    /// Pushes events of one name as notifications until the client cancels the
    /// request or goes away.
    pub(super) fn stream(&self, request: &Request) -> Result<(), Failure> {
        let params = &request.params;
        let name = event_name(params)?;
        let mut cursor = match params["cursor"].as_str() {
            Some(cursor) => parse_cursor(cursor).map_err(Failure::invalid)?,
            None => events::latest(&self.settings)?,
        };
        let (low, default, high) = HEARTBEAT_MS;
        let heartbeat_ms = params["heartbeatMs"].as_u64().unwrap_or(default).clamp(low, high);
        let meta = json!({ SUBSCRIPTION_ID: request.id() });
        // A stream pushes every event there is, however many.
        let after = |cursor: u64, max_age: Option<Duration>| {
            self.reconcile_if_due();
            events::after(
                &self.settings,
                cursor,
                Some(name),
                usize::MAX,
                max_age,
                self.settings.now(),
            )
        };
        self.reconcile();
        let mut page = after(cursor, max_age(params))?;
        request.notify(
            "notifications/events/active",
            json!({
                "cursor": cursor.to_string(),
                "truncated": page.truncated,
                "heartbeatMs": heartbeat_ms,
                "_meta": meta,
            }),
        );
        let mut quiet_since = Instant::now();
        loop {
            if request.should_stop() {
                return Ok(());
            }
            for event in &page.events {
                let mut params = occurrence(event);
                json::set(&mut params, "cursor", event.id.to_string());
                json::set(&mut params, "_meta", meta.clone());
                request.notify("notifications/events/event", params);
                quiet_since = Instant::now();
            }
            // Every event up to here has been delivered or isn't this stream's.
            cursor = page.next;
            if quiet_since.elapsed() >= Duration::from_millis(heartbeat_ms) {
                request.notify(
                    "notifications/events/heartbeat",
                    json!({ "cursor": cursor.to_string(), "_meta": meta }),
                );
                quiet_since = Instant::now();
            }
            std::thread::sleep(EVENT_POLL);
            page = after(cursor, None)?;
        }
    }
}

fn parse_cursor(cursor: &str) -> Result<u64, String> {
    cursor
        .parse()
        .map_err(|_| format!("`{cursor}` isn't a cursor brigade gave"))
}

fn event_name(params: &Value) -> Result<EventName, Failure> {
    let name = params["name"].as_str().unwrap_or_default();
    let Some(event) = EventName::parse(name) else {
        return Err(Failure {
            code: UNKNOWN_EVENT,
            message: format!("brigade has no event {name}"),
            data: Some(json!({ "kind": "event" })),
        });
    };
    if !params["arguments"].is_null() && !params["arguments"].as_object().is_some_and(|a| a.is_empty()) {
        return Err(Failure::invalid(format!("{name} takes no arguments")));
    }
    Ok(event)
}

fn max_age(params: &Value) -> Option<Duration> {
    params["maxAgeMs"].as_u64().map(Duration::from_millis)
}

fn occurrence(event: &Event) -> Value {
    json::value(&EventView::new(event))
}

/// Every event, as `events/list` gives them.
pub(super) fn list() -> Vec<Value> {
    EventName::ALL.into_iter().map(event_type).collect()
}

/// An event as `events/list` describes it. Its `payloadSchema` lists the
/// fields `views::event` gives the event.
fn event_type(name: EventName) -> Value {
    let model = json!({ "type": "string", "description": "The model it's on; absent when it's on the whole account" });
    let (description, payload) = match name {
        EventName::RunFinished => (
            "A run ended: done, failed, limited or cancelled. `wait` on it for the reply.",
            json!({
                "type": "object",
                "required": ["run", "agent", "account", "state"],
                "properties": {
                    "run": { "type": "string" },
                    "agent": { "type": "string" },
                    "account": { "type": "string" },
                    "state": { "type": "string", "enum": RunStatus::FINISHED.map(RunStatus::as_str) },
                },
            }),
        ),
        EventName::LimitHit => (
            "An account, or one model on it, ran out of usage. Runs there end as limited until it lifts: at its \
             reset time `until`; at `retry_at`, when its backoff runs out and one run may try it; or when run \
             `probe`, which is trying it, ends. Logged again when the limit changes before it lifts: a new reset \
             time or cause, a probe trying it, or a probe limited again, which doubles the backoff.",
            json!({
                "type": "object",
                "required": ["account"],
                "properties": {
                    "account": { "type": "string" },
                    "model": model,
                    "until": {
                        "type": "integer",
                        "description": "When it resets, in Unix seconds, as the harness said",
                    },
                    "retry_at": {
                        "type": "integer",
                        "description": "With no reset time from the harness, when its backoff runs out and one run \
                            may try it, in Unix seconds",
                    },
                    "probe": {
                        "type": "string",
                        "description": "The run trying it now that its backoff ran out; the rest wait until it \
                            ends",
                    },
                    "message": { "type": "string", "description": "The harness's message, for a limit a run hit" },
                    "quota": {
                        "type": "object",
                        "description": "The quota that is used up, in place of `message`, for a limit brigade read \
                            from the account's usage",
                        "required": ["name"],
                        "properties": {
                            "name": { "type": "string", "description": "The harness's name for the quota" },
                            "window": {
                                "type": "object",
                                "description": "Its window: `minutes`, or `named` in the harness's own word",
                                "properties": { "minutes": { "type": "integer" }, "named": { "type": "string" } },
                            },
                        },
                    },
                },
            }),
        ),
        EventName::LimitLifted => (
            "A limit reset, was cleared, or its backoff ran out so one run may try it: the account or model takes \
             runs again. A run that then probes the limit brings a new limit_hit.",
            json!({
                "type": "object",
                "required": ["account"],
                "properties": { "account": { "type": "string" }, "model": model },
            }),
        ),
    };
    json!({
        "name": name.as_str(),
        "description": description,
        "delivery": ["poll", "push"],
        "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
        "payloadSchema": payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{keys, named};
    use crate::views::event::EventDataView;
    use brigade_domain::events::Kind;
    use brigade_domain::limits::{Cause, Lifts, Scope, UsedUp, Window};
    use std::collections::BTreeSet;

    /// Events of one name that between them have every field it can have.
    fn events_named(name: EventName) -> Vec<Kind> {
        let on_a_model = || Scope::Model("example-model-30b".into());
        match name {
            EventName::RunFinished => vec![Kind::RunFinished {
                run: RunId::parse("sol-000001").unwrap(),
                agent: named("sol"),
                account: named("codex"),
                state: RunStatus::Done,
            }],
            EventName::LimitHit => vec![
                Kind::LimitHit {
                    account: named("agy"),
                    scope: on_a_model(),
                    lifts: Lifts::Until(9_000),
                    cause: Cause::Message("out of usage".into()),
                },
                Kind::LimitHit {
                    account: named("agy"),
                    scope: on_a_model(),
                    lifts: Lifts::Probe(RunId::parse("neon-000001").unwrap()),
                    cause: Cause::Message("out of usage".into()),
                },
                Kind::LimitHit {
                    account: named("agy"),
                    scope: Scope::Account,
                    lifts: Lifts::RetryAt(2_800),
                    cause: Cause::Quota(UsedUp {
                        name: "example quota".into(),
                        window: Window::Minutes(300),
                    }),
                },
            ],
            EventName::LimitLifted => vec![
                Kind::LimitLifted {
                    account: named("agy"),
                    scope: on_a_model(),
                },
                Kind::LimitLifted {
                    account: named("agy"),
                    scope: Scope::Account,
                },
            ],
        }
    }

    #[test]
    fn each_events_payload_schema_lists_the_fields_the_event_has() {
        for name in EventName::ALL {
            let schema = event_type(name);
            let payload = &schema["payloadSchema"];
            let data: Vec<Value> = events_named(name)
                .iter()
                .map(|kind| {
                    assert_eq!(kind.name(), name);
                    json::value(&EventDataView::of(kind))
                })
                .collect();
            let had: BTreeSet<&str> = data.iter().flat_map(keys).collect();
            assert_eq!(keys(&payload["properties"]), had, "{name:?}");
            for required in payload["required"].as_array().unwrap() {
                let required = required.as_str().unwrap();
                assert!(
                    data.iter().all(|data| data.get(required).is_some()),
                    "not every {name:?} has `{required}`"
                );
            }
        }
    }
}
