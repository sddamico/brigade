//! A roster file's entries, and what a run's record says turned a route off.

use super::harness::customs;
use super::text;
use brigade_domain::class::Class;
use brigade_domain::custom::CustomHarness;
use brigade_domain::effort::Effort;
use brigade_domain::roster::entries::{
    AccountEntry, BenchmarkEntry, CatalogEntry, OwnAgent, RosterFile, ServedModelEntry, SourceEntry,
};
use brigade_domain::roster::{Origin, Switch, TurnOff};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(remote = "RosterFile", deny_unknown_fields)]
pub(crate) struct StoredRosterFile {
    #[serde(default, deserialize_with = "map")]
    benchmark_sources: BTreeMap<String, SourceEntry>,
    #[serde(default, deserialize_with = "list")]
    catalog: Vec<CatalogEntry>,
    #[serde(default, deserialize_with = "list")]
    served_model: Vec<ServedModelEntry>,
    #[serde(default, deserialize_with = "list")]
    account: Vec<AccountEntry>,
    #[serde(default, deserialize_with = "customs")]
    harness: Vec<CustomHarness>,
    #[serde(default)]
    fallbacks: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(remote = "SourceEntry", deny_unknown_fields)]
struct StoredSourceEntry {
    name: String,
    url: String,
    read: String,
}

#[derive(Deserialize)]
#[serde(remote = "BenchmarkEntry", deny_unknown_fields)]
struct StoredBenchmarkEntry {
    source: String,
    intelligence: f64,
    #[serde(default)]
    cost_per_task: Option<f64>,
    #[serde(default)]
    minutes_per_task: Option<f64>,
    #[serde(default, with = "text")]
    effort: Option<Effort>,
}

#[derive(Deserialize)]
#[serde(remote = "ServedModelEntry", deny_unknown_fields)]
struct StoredServedModelEntry {
    id: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    best_for: Option<String>,
    #[serde(default, deserialize_with = "option")]
    benchmark: Option<BenchmarkEntry>,
}

#[derive(Deserialize)]
#[serde(remote = "CatalogEntry", deny_unknown_fields)]
struct StoredCatalogEntry {
    name: String,
    description: String,
    #[serde(default)]
    best_for: Option<String>,
    #[serde(default, with = "text")]
    class: Option<Class>,
    #[serde(default, deserialize_with = "option")]
    benchmark: Option<BenchmarkEntry>,
    models: BTreeMap<String, String>,
    #[serde(default, with = "text")]
    efforts: BTreeMap<String, Vec<Effort>>,
}

#[derive(Deserialize)]
#[serde(remote = "AccountEntry", deny_unknown_fields)]
struct StoredAccountEntry {
    name: String,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    #[serde(default)]
    disabled_agents: Vec<String>,
    #[serde(default)]
    harness: Option<String>,
    #[serde(default)]
    agents: Vec<String>,
    #[serde(default, deserialize_with = "list")]
    agent: Vec<OwnAgent>,
    #[serde(default)]
    max_runs: Option<u32>,
    #[serde(default)]
    models_url: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    args: Vec<String>,
}

fn enabled_by_default() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(remote = "OwnAgent", deny_unknown_fields)]
struct StoredOwnAgent {
    name: String,
    #[serde(default)]
    harness: Option<String>,
    model: String,
    #[serde(default, with = "text")]
    effort: Option<Effort>,
    #[serde(default, with = "text")]
    efforts: Option<Vec<Effort>>,
    description: String,
    #[serde(default)]
    best_for: Option<String>,
    #[serde(default, with = "text")]
    class: Option<Class>,
    #[serde(default, deserialize_with = "option")]
    benchmark: Option<BenchmarkEntry>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    args: Vec<String>,
}

/// An entry inside one of serde's own collections, read by its shape.
struct Read<T>(T);

impl<'de> Deserialize<'de> for Read<SourceEntry> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        StoredSourceEntry::deserialize(deserializer).map(Read)
    }
}

impl<'de> Deserialize<'de> for Read<BenchmarkEntry> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        StoredBenchmarkEntry::deserialize(deserializer).map(Read)
    }
}

impl<'de> Deserialize<'de> for Read<ServedModelEntry> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        StoredServedModelEntry::deserialize(deserializer).map(Read)
    }
}

impl<'de> Deserialize<'de> for Read<CatalogEntry> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        StoredCatalogEntry::deserialize(deserializer).map(Read)
    }
}

impl<'de> Deserialize<'de> for Read<AccountEntry> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        StoredAccountEntry::deserialize(deserializer).map(Read)
    }
}

impl<'de> Deserialize<'de> for Read<OwnAgent> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        StoredOwnAgent::deserialize(deserializer).map(Read)
    }
}

fn option<'de, T, D: Deserializer<'de>>(deserializer: D) -> Result<Option<T>, D::Error>
where
    Read<T>: Deserialize<'de>,
{
    let entry = Option::<Read<T>>::deserialize(deserializer)?;
    Ok(entry.map(|Read(entry)| entry))
}

fn list<'de, T, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    Read<T>: Deserialize<'de>,
{
    let entries = Vec::<Read<T>>::deserialize(deserializer)?;
    Ok(entries.into_iter().map(|Read(entry)| entry).collect())
}

fn map<'de, T, D: Deserializer<'de>>(deserializer: D) -> Result<BTreeMap<String, T>, D::Error>
where
    Read<T>: Deserialize<'de>,
{
    let entries = BTreeMap::<String, Read<T>>::deserialize(deserializer)?;
    Ok(entries.into_iter().map(|(key, Read(entry))| (key, entry)).collect())
}

/// The key and the file, as a run's record names them.
#[derive(Serialize, Deserialize)]
#[serde(remote = "TurnOff")]
pub(crate) struct StoredTurnOff {
    account: String,
    #[serde(rename = "key", with = "StoredSwitch")]
    by: Switch,
    #[serde(rename = "file", with = "StoredOrigin")]
    origin: Origin,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Switch", rename_all = "snake_case")]
pub(crate) enum StoredSwitch {
    Enabled,
    DisabledAgents,
}

/// The file's path, and null for the built-in roster.
#[derive(Serialize, Deserialize)]
#[serde(remote = "Origin", untagged)]
pub(crate) enum StoredOrigin {
    BuiltIn,
    User(String),
}
