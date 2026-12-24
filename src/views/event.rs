//! What the MCP server says about an event, in `next_event` and the Events
//! extension, apart from how the event log keeps it.

use super::capacity::{CauseView, LiftsView, limited_model};
use brigade_backend::time::utc_timestamp;
use brigade_domain::events::{Event, Kind};
use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventView<'a> {
    pub event_id: String,
    pub name: &'static str,
    pub timestamp: String,
    pub data: EventDataView<'a>,
}

/// An event's own fields, as its `payloadSchema` in `events/list` lists them.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum EventDataView<'a> {
    RunFinished {
        run: &'a str,
        agent: &'a str,
        account: &'a str,
        state: &'static str,
    },
    LimitHit {
        account: &'a str,
        /// Left out when the limit is on the whole account.
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// One of `until`, `retry_at` and `probe`.
        #[serde(flatten)]
        lifts: LiftsView,
        /// The harness's `message` about it, or the `quota` that is used up.
        #[serde(flatten)]
        cause: CauseView,
    },
    LimitLifted {
        account: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}

impl<'a> EventView<'a> {
    pub fn new(event: &'a Event) -> EventView<'a> {
        let Event { id, at, kind } = event;
        EventView {
            event_id: id.to_string(),
            name: kind.name().as_str(),
            timestamp: utc_timestamp(*at),
            data: EventDataView::of(kind),
        }
    }
}

impl<'a> EventDataView<'a> {
    pub fn of(kind: &'a Kind) -> EventDataView<'a> {
        match kind {
            Kind::RunFinished {
                run,
                agent,
                account,
                state,
            } => EventDataView::RunFinished {
                run: run.as_str(),
                agent: agent.as_str(),
                account: account.as_str(),
                state: state.as_str(),
            },
            Kind::LimitHit {
                account,
                scope,
                lifts,
                cause,
            } => EventDataView::LimitHit {
                account: account.as_str(),
                model: limited_model(scope.clone()),
                lifts: LiftsView::of(lifts.clone()),
                cause: CauseView::of(cause.clone()),
            },
            Kind::LimitLifted { account, scope } => EventDataView::LimitLifted {
                account: account.as_str(),
                model: limited_model(scope.clone()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::named;
    use brigade_backend::json;
    use brigade_domain::limits::{Cause, Lifts, Scope, UsedUp, Window};
    use brigade_domain::run_id::RunId;
    use brigade_domain::run_status::RunStatus;
    use serde_json::{Value, json};

    #[test]
    fn an_event_shows_its_own_fields_as_data() {
        let shown = |kind| json::value(&EventView::new(&Event { id: 7, at: 1_000, kind }));
        let event = |name: &str, data: Value| {
            json!({
                "eventId": "7",
                "name": name,
                "timestamp": "1970-01-01T00:16:40Z",
                "data": data,
            })
        };
        let limit = |scope, lifts, cause| Kind::LimitHit {
            account: named("agy"),
            scope,
            lifts,
            cause,
        };
        let on_a_model = || Scope::Model("example-model-30b".into());
        let message = || Cause::Message("out of usage".into());
        for (kind, printed) in [
            (
                Kind::RunFinished {
                    run: RunId::parse("neon-000001").unwrap(),
                    agent: named("neon"),
                    account: named("agy"),
                    state: RunStatus::Cancelled,
                },
                event(
                    "run_finished",
                    json!({ "run": "neon-000001", "agent": "neon", "account": "agy", "state": "cancelled" }),
                ),
            ),
            (
                limit(Scope::Account, Lifts::Until(9_000), message()),
                event(
                    "limit_hit",
                    json!({ "account": "agy", "until": 9_000, "message": "out of usage" }),
                ),
            ),
            (
                limit(
                    on_a_model(),
                    Lifts::Probe(RunId::parse("neon-000001").unwrap()),
                    message(),
                ),
                event(
                    "limit_hit",
                    json!({
                        "account": "agy",
                        "model": "example-model-30b",
                        "probe": "neon-000001",
                        "message": "out of usage",
                    }),
                ),
            ),
            (
                limit(
                    on_a_model(),
                    Lifts::RetryAt(2_800),
                    Cause::Quota(UsedUp {
                        name: "example quota".into(),
                        window: Window::Minutes(300),
                    }),
                ),
                event(
                    "limit_hit",
                    json!({
                        "account": "agy",
                        "model": "example-model-30b",
                        "retry_at": 2_800,
                        "quota": { "name": "example quota", "window": { "minutes": 300 } },
                    }),
                ),
            ),
            (
                Kind::LimitLifted {
                    account: named("agy"),
                    scope: on_a_model(),
                },
                event(
                    "limit_lifted",
                    json!({ "account": "agy", "model": "example-model-30b" }),
                ),
            ),
            (
                Kind::LimitLifted {
                    account: named("agy"),
                    scope: Scope::Account,
                },
                event("limit_lifted", json!({ "account": "agy" })),
            ),
        ] {
            assert_eq!(shown(kind), printed);
        }
    }
}
