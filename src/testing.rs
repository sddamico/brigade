//! What the frontends' unit tests share. It's built from what the backend and
//! the domain make public, as the frontends are: a crate's tests can't use
//! another crate's test code, such as `fixtures.rs`.

use crate::views::capacity::ReportFields;
use brigade_backend::runs::{RUN_RECORD_VERSION, RunRecord};
use brigade_backend::settings::{Probes, Settings};
use brigade_backend::time::Clock;
use brigade_domain::names::Name;
use brigade_domain::vars::Env;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug)]
struct StoppedClock;

impl Clock for StoppedClock {
    fn now(&self) -> u64 {
        1_000
    }
}

/// Settings under `dir`, on a clock that stays at 1,000.
pub(crate) fn settings(dir: &Path) -> Settings {
    settings_from(Env::from_pairs([("HOME", dir.to_str().unwrap())]))
}

/// The settings brigade reads from `env`, on the same clock.
pub(crate) fn settings_from(env: Env) -> Settings {
    Settings::new(env, Probes::default(), Arc::new(StoppedClock)).unwrap()
}

/// An agent's or an account's name, as a test writes it.
pub(crate) fn named<Of>(text: &str) -> Name<Of> {
    Name::parse(text).unwrap()
}

/// neon's route, as run.json keeps it.
pub(crate) fn neon() -> Value {
    json!({
        "agent": "neon",
        "account": "agy",
        "harness": "agy",
        "model": "gemini-4-neon",
        "efforts": ["low", "medium", "high", "xhigh"],
    })
}

/// A read-only run on neon that hasn't run yet, read from a run.json with
/// `fields` in place of its own.
pub(crate) fn run(fields: Value) -> RunRecord {
    let mut record = json!({
        "version": RUN_RECORD_VERSION,
        "id": "neon-00000a",
        "routes": [neon()],
        "current": 0,
        "access": "read-only",
        "cwd": "/",
        "depth": 1,
        "started_at": 0,
        "wait": false,
    });
    let Value::Object(fields) = fields else {
        panic!("not run.json's fields: {fields}")
    };
    record.as_object_mut().unwrap().extend(fields);
    serde_json::from_value(record).unwrap()
}

/// The names of `object`'s fields.
pub(crate) fn keys(object: &Value) -> BTreeSet<&str> {
    object
        .as_object()
        .unwrap_or_else(|| panic!("not an object: {object}"))
        .keys()
        .map(String::as_str)
        .collect()
}

/// The names of `report`'s fields, its listing's first.
pub(crate) fn field_names(report: &ReportFields) -> Vec<&'static str> {
    std::iter::once(report.primary)
        .chain(report.rest.iter().map(|field| field.name))
        .collect()
}
