//! English for messages, shared by everything that words one.

use crate::prelude::*;

/// Words as an English list: "a", "a and b", "a, b and c" with `last` as the
/// final joiner.
pub fn listing(words: &[&str], last: &str) -> String {
    match words {
        [] => String::new(),
        [only] => only.to_string(),
        [rest @ .., final_word] => format!("{} {last} {final_word}", rest.join(", ")),
    }
}
