//! The rule for the names a roster gives agents, accounts and harnesses. A run
//! id starts with its agent's name, so the rule also bounds what an id can be.

/// A lowercase letter, then lowercase letters, digits and hyphens.
pub fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}
