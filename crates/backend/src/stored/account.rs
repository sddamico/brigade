//! An account's state as its file has it. The domain's types are held to the
//! shapes here by serde's `remote` derives, and `AccountState` by its
//! conversions.

use super::limit::StoredWindow;
use super::text;
use crate::json;
use brigade_domain::limits::{AccountState, Covers, Limit, Quota, QuotaReading, Reset, Usage, UsageStatus, Window};
use brigade_domain::run_id::RunId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The format of an account's state file. State another version wrote is
/// dropped, not read, so a change to these shapes needs a new number and no
/// migration.
pub(crate) const STATE_VERSION: u32 = 2;

/// The state in `text`, what an account's file holds. One that another
/// brigade version wrote is dropped, for the default state.
pub fn read(text: &str) -> serde_json::Result<AccountState> {
    #[derive(Deserialize)]
    struct Versioned {
        version: Option<u32>,
    }
    match serde_json::from_str::<Versioned>(text)?.version {
        Some(STATE_VERSION) => serde_json::from_str::<StoredAccountState>(text).map(AccountState::from),
        _ => Ok(AccountState::default()),
    }
}

/// What an account's file holds for `state`.
pub fn written(state: &AccountState) -> String {
    json::pretty(&StoredAccountState::from(state.clone()))
}

#[derive(Serialize, Deserialize)]
struct StoredAccountState {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<KeptLimit>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    models: BTreeMap<String, KeptLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    usage: Option<KeptUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quotas: Option<KeptQuotaReading>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    serving: Vec<String>,
}

impl From<AccountState> for StoredAccountState {
    fn from(state: AccountState) -> StoredAccountState {
        let AccountState {
            limit,
            models,
            usage,
            quotas,
            serving,
        } = state;
        StoredAccountState {
            version: STATE_VERSION,
            limit: limit.map(KeptLimit),
            models: models
                .into_iter()
                .map(|(model, limit)| (model, KeptLimit(limit)))
                .collect(),
            usage: usage.map(KeptUsage),
            quotas: quotas.map(KeptQuotaReading),
            serving,
        }
    }
}

impl From<StoredAccountState> for AccountState {
    fn from(stored: StoredAccountState) -> AccountState {
        let StoredAccountState {
            version: _,
            limit,
            models,
            usage,
            quotas,
            serving,
        } = stored;
        AccountState {
            limit: limit.map(|KeptLimit(limit)| limit),
            models: models
                .into_iter()
                .map(|(model, KeptLimit(limit))| (model, limit))
                .collect(),
            usage: usage.map(|KeptUsage(usage)| usage),
            quotas: quotas.map(|KeptQuotaReading(quotas)| quotas),
            serving,
        }
    }
}

// Each by its shape, for a field with an `Option`, a list or a map of them.

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct KeptLimit(#[serde(with = "StoredLimit")] Limit);

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct KeptUsage(#[serde(with = "StoredUsage")] Usage);

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct KeptQuotaReading(#[serde(with = "StoredQuotaReading")] QuotaReading);

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct KeptQuota(#[serde(with = "StoredQuota")] Quota);

#[derive(Serialize, Deserialize)]
#[serde(remote = "Limit")]
struct StoredLimit {
    since: u64,
    last_hit: u64,
    message: String,
    #[serde(with = "StoredReset")]
    reset: Reset,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Reset", rename_all = "snake_case")]
enum StoredReset {
    At(u64),
    Backoff {
        retry_at: u64,
        secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "text")]
        probe: Option<RunId>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Usage")]
struct StoredUsage {
    at: u64,
    #[serde(with = "StoredUsageStatus")]
    status: UsageStatus,
    #[serde(default, skip_serializing_if = "Window::is_unnamed", with = "StoredWindow")]
    window: Window,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    utilization: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resets_at: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "UsageStatus", rename_all = "snake_case")]
enum StoredUsageStatus {
    Allowed,
    AllowedWarning,
    Rejected,
    Other(String),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "QuotaReading")]
struct StoredQuotaReading {
    read_at: u64,
    #[serde(with = "quotas")]
    quotas: Vec<Quota>,
}

mod quotas {
    use super::{Deserialize, KeptQuota, Quota, Serialize, StoredQuota};
    use serde::{Deserializer, Serializer};

    #[derive(Serialize)]
    #[serde(transparent)]
    struct Written<'a>(#[serde(with = "StoredQuota")] &'a Quota);

    pub(super) fn serialize<S: Serializer>(quotas: &[Quota], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(quotas.iter().map(Written))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Quota>, D::Error> {
        let quotas = Vec::<KeptQuota>::deserialize(deserializer)?;
        Ok(quotas.into_iter().map(|KeptQuota(quota)| quota).collect())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Quota")]
struct StoredQuota {
    name: String,
    #[serde(default, skip_serializing_if = "Window::is_unnamed", with = "StoredWindow")]
    window: Window,
    used: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resets_at: Option<u64>,
    #[serde(rename = "models", default, skip_serializing_if = "Covers::is_all", with = "covers")]
    covers: Covers,
}

/// The models a quota covers as the list of them, and null when it covers
/// every model on the account.
mod covers {
    use super::{Covers, Deserialize, Serialize};
    use serde::{Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(covers: &Covers, serializer: S) -> Result<S::Ok, S::Error> {
        let models = match covers {
            Covers::All => None,
            Covers::Models(models) => Some(models),
        };
        models.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Covers, D::Error> {
        let models = Option::<Vec<String>>::deserialize(deserializer)?;
        Ok(models.map_or(Covers::All, Covers::Models))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backoffs_probe_is_a_run_id_or_none() {
        let read = |probe: &str| {
            let reset = format!(r#"{{"backoff": {{"retry_at": 2000, "secs": 1800{probe}}}}}"#);
            StoredReset::deserialize(&mut serde_json::Deserializer::from_str(&reset)).map_err(|error| error.to_string())
        };
        let backoff = |probe| Reset::Backoff {
            retry_at: 2_000,
            secs: 1_800,
            probe,
        };
        let neon = RunId::parse("neon-000001").unwrap();
        assert_eq!(read(r#", "probe": "neon-000001""#), Ok(backoff(Some(neon))));
        assert_eq!(read(r#", "probe": null"#), Ok(backoff(None)));
        assert_eq!(read(""), Ok(backoff(None)));
        let refused = read(r#", "probe": "../neon""#).unwrap_err();
        assert!(refused.starts_with("`../neon` isn't a run id: "), "{refused}");
    }
}
