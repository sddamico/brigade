//! Reading and writing JSON without a way to panic at each use.

use serde::Serialize;
use serde_json::Value;

/// `value` on one line.
pub fn compact(value: &(impl Serialize + ?Sized)) -> String {
    written(serde_json::to_string(value))
}

pub fn pretty(value: &(impl Serialize + ?Sized)) -> String {
    written(serde_json::to_string_pretty(value))
}

pub fn value(value: &(impl Serialize + ?Sized)) -> Value {
    written(serde_json::to_value(value))
}

#[expect(
    clippy::expect_used,
    reason = "it fails only for a map whose keys aren't strings or a `Serialize` written to fail, and brigade has neither"
)]
fn written<T>(result: serde_json::Result<T>) -> T {
    result.expect("brigade's types serialize")
}

/// What `value` holds under `path`, one key per level, or null when any level
/// lacks its key. Indexing a `Value` does the same, but clippy's
/// `indexing_slicing` can't tell it from indexing that panics.
pub fn at<'a>(value: &'a Value, path: &[&str]) -> &'a Value {
    path.iter()
        .try_fold(value, |value, key| value.get(key))
        .unwrap_or(&Value::Null)
}

/// Sets `key` of `object`, which must be one: its callers pass what they just
/// built.
pub fn set(object: &mut Value, key: &str, value: impl Into<Value>) {
    object[key] = value.into();
}
