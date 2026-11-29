//! The rule for the names a roster gives agents, accounts and harnesses. A run
//! id starts with its agent's name, so the rule also bounds what an id can be.

/// The rule as a refusal says it: "needs a name that …".
pub const NAME_RULE: &str = "starts with a lowercase letter and has only lowercase letters, digits and hyphens";

/// A lowercase letter, then lowercase letters, digits and hyphens.
pub fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}
