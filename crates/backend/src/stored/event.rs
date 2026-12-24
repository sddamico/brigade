//! The event log's lines, each an event under its id and time. The domain's
//! types are held to the shapes here by serde's `remote` derives.

use super::limit::{StoredCause, StoredLifts, scope};
use super::text;
use crate::json;
use brigade_domain::events::{Event, Kind};
use brigade_domain::limits::{Cause, Lifts, Scope};
use brigade_domain::names::{AccountName, AgentName};
use brigade_domain::run_id::RunId;
use brigade_domain::run_status::RunStatus;
use serde::{Deserialize, Serialize};

/// What every line of the log has, whatever its event. Read apart from the
/// event, so a line this brigade can't read, such as an event an older one
/// wrote, still holds its id, and the next event doesn't reuse it.
#[derive(Deserialize)]
pub(crate) struct Stamp {
    pub(crate) id: u64,
    pub(crate) at: u64,
}

impl Stamp {
    /// The stamp of `line`, or None for one that has none.
    pub(crate) fn of(line: &str) -> Option<Stamp> {
        serde_json::from_str(line).ok()
    }
}

/// The event `line` holds, or None for one this brigade can't read.
pub(crate) fn read(line: &str) -> Option<Event> {
    serde_json::from_str(line).ok().map(|KeptEvent(event)| event)
}

/// The line that holds `event`, without its end.
pub(crate) fn written(event: Event) -> String {
    json::compact(&KeptEvent(event))
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct KeptEvent(#[serde(with = "StoredEvent")] Event);

#[derive(Serialize, Deserialize)]
#[serde(remote = "Event")]
struct StoredEvent {
    id: u64,
    at: u64,
    #[serde(flatten, with = "StoredKind")]
    kind: Kind,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Kind", tag = "name", content = "data", rename_all = "snake_case")]
enum StoredKind {
    RunFinished {
        #[serde(with = "text")]
        run: RunId,
        #[serde(with = "text")]
        agent: AgentName,
        #[serde(with = "text")]
        account: AccountName,
        #[serde(with = "text")]
        state: RunStatus,
    },
    LimitHit {
        #[serde(with = "text")]
        account: AccountName,
        #[serde(rename = "model", default, skip_serializing_if = "Scope::is_account", with = "scope")]
        scope: Scope,
        /// One of `until`, `retry_at` and `probe`.
        #[serde(flatten, with = "StoredLifts")]
        lifts: Lifts,
        /// The harness's `message` about it, or the `quota` that is used up.
        #[serde(flatten, with = "StoredCause")]
        cause: Cause,
    },
    LimitLifted {
        #[serde(with = "text")]
        account: AccountName,
        #[serde(rename = "model", default, skip_serializing_if = "Scope::is_account", with = "scope")]
        scope: Scope,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::named;
    use brigade_domain::events::EventName;
    use brigade_domain::limits::{UsedUp, Window};
    use serde_json::Value;

    const NEON: &str = "gemini-4-neon";

    fn event(kind: Kind) -> Event {
        Event { id: 1, at: 1_000, kind }
    }

    /// What the log's line for `event` holds.
    fn logged(event: &Event) -> Value {
        serde_json::from_str(&written(event.clone())).unwrap()
    }

    #[test]
    fn a_limit_event_names_its_model_or_none_for_the_account() {
        let hit = |scope: Scope| {
            event(Kind::LimitHit {
                account: named("agy"),
                scope,
                lifts: Lifts::RetryAt(2_800),
                cause: Cause::Message("credits too low".into()),
            })
        };
        let on_model = hit(Scope::Model(NEON.into()));
        assert_eq!(logged(&on_model)["data"]["model"], NEON);
        let on_account = hit(Scope::Account);
        let line = logged(&on_account);
        assert!(line["data"].get("model").is_none(), "{line}");
        for event in [on_model, on_account] {
            let line = written(event.clone());
            assert_eq!(read(&line), Some(event), "{line}");
        }
    }

    #[test]
    fn a_limit_event_carries_the_harnesss_message_or_the_used_up_quota() {
        let hit = |cause: Cause| {
            event(Kind::LimitHit {
                account: named("codex"),
                scope: Scope::Account,
                lifts: Lifts::Until(9_000),
                cause,
            })
        };
        let said = hit(Cause::Message("try again later".into()));
        let used_up = hit(Cause::Quota(UsedUp {
            name: "codex".into(),
            window: Window::Minutes(300),
        }));
        assert_eq!(
            logged(&said)["data"],
            serde_json::json!({"account": "codex", "until": 9_000, "message": "try again later"})
        );
        assert_eq!(
            logged(&used_up)["data"],
            serde_json::json!({"account": "codex", "until": 9_000,
                "quota": {"name": "codex", "window": {"minutes": 300}}})
        );
        for event in [said, used_up] {
            let line = written(event.clone());
            assert_eq!(read(&line), Some(event), "{line}");
        }
    }

    #[test]
    fn every_event_is_logged_under_its_event_name() {
        let kinds = [
            Kind::RunFinished {
                run: RunId::parse("sol-00000a").unwrap(),
                agent: named("sol"),
                account: named("codex"),
                state: RunStatus::Done,
            },
            Kind::LimitHit {
                account: named("agy"),
                scope: Scope::Account,
                lifts: Lifts::RetryAt(2_800),
                cause: Cause::Message("credits too low".into()),
            },
            Kind::LimitLifted {
                account: named("agy"),
                scope: Scope::Account,
            },
        ];
        for kind in kinds {
            let name = kind.name();
            let line = logged(&event(kind));
            assert_eq!(line["name"], name.as_str());
            assert_eq!(EventName::parse(line["name"].as_str().unwrap()), Some(name));
        }
    }
}
