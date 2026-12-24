//! A usage limit's parts as brigade's files have them, in an account's
//! state, a run's record and outcome, and the event log. An enum that is
//! flattened into its record is renamed as the domain's type: a record with
//! none of its variants is refused by that name.

use super::text;
use brigade_domain::limits::{Cause, Lifts, UsedUp, Window};
use brigade_domain::run_id::RunId;
use serde::{Deserialize, Serialize};

/// A scope as the model it's on, and null for the whole account. A field for
/// one is left out for the whole account.
pub(crate) mod scope {
    use brigade_domain::limits::Scope;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(crate) fn serialize<S: Serializer>(scope: &Scope, serializer: S) -> Result<S::Ok, S::Error> {
        let model = match scope {
            Scope::Account => None,
            Scope::Model(model) => Some(model),
        };
        model.serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Scope, D::Error> {
        let model = Option::<String>::deserialize(deserializer)?;
        Ok(model.map_or(Scope::Account, Scope::Model))
    }
}

/// A cause as its `message` or `quota`.
#[derive(Serialize, Deserialize)]
#[serde(remote = "Cause", rename = "Cause", rename_all = "snake_case")]
pub(crate) enum StoredCause {
    Message(String),
    Quota(#[serde(with = "StoredUsedUp")] UsedUp),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "UsedUp")]
pub(crate) struct StoredUsedUp {
    name: String,
    #[serde(default, skip_serializing_if = "Window::is_unnamed", with = "StoredWindow")]
    window: Window,
}

/// When a limit lifts, as one of `until`, `retry_at` and `probe`.
#[derive(Serialize, Deserialize)]
#[serde(remote = "Lifts", rename = "Lifts", rename_all = "snake_case")]
pub(crate) enum StoredLifts {
    Until(u64),
    RetryAt(u64),
    Probe(#[serde(with = "text")] RunId),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Window", rename_all = "snake_case")]
pub(crate) enum StoredWindow {
    Minutes(u64),
    Named(String),
    Unnamed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use brigade_domain::limits::Scope;
    use serde_json::json;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Record {
        #[serde(rename = "model", default, skip_serializing_if = "Scope::is_account", with = "scope")]
        scope: Scope,
        #[serde(flatten, with = "StoredLifts")]
        lifts: Lifts,
        #[serde(flatten, with = "StoredCause")]
        cause: Cause,
    }

    #[test]
    fn a_limits_parts_are_fields_of_its_record() {
        let probe = RunId::parse("neon-000001").unwrap();
        for (record, stored) in [
            (
                Record {
                    scope: Scope::Account,
                    lifts: Lifts::Until(9_000),
                    cause: Cause::Message("out of usage".into()),
                },
                json!({ "until": 9_000, "message": "out of usage" }),
            ),
            (
                Record {
                    scope: Scope::Model("example-model-30b".into()),
                    lifts: Lifts::RetryAt(2_800),
                    cause: Cause::Quota(UsedUp {
                        name: "weekly".into(),
                        window: Window::Unnamed,
                    }),
                },
                json!({ "model": "example-model-30b", "retry_at": 2_800, "quota": { "name": "weekly" } }),
            ),
            (
                Record {
                    scope: Scope::Account,
                    lifts: Lifts::Probe(probe),
                    cause: Cause::Quota(UsedUp {
                        name: "codex".into(),
                        window: Window::Minutes(300),
                    }),
                },
                json!({ "probe": "neon-000001", "quota": { "name": "codex", "window": { "minutes": 300 } } }),
            ),
        ] {
            assert_eq!(serde_json::to_value(&record).unwrap(), stored);
            assert_eq!(serde_json::from_value::<Record>(stored).unwrap(), record);
        }
    }

    #[test]
    fn a_record_without_one_of_a_limits_parts_is_refused_by_the_parts_name() {
        let refused = |stored| serde_json::from_value::<Record>(stored).unwrap_err().to_string();
        assert_eq!(
            refused(json!({ "message": "out of usage" })),
            "no variant of enum Lifts found in flattened data"
        );
        assert_eq!(
            refused(json!({ "until": 9_000 })),
            "no variant of enum Cause found in flattened data"
        );
    }
}
