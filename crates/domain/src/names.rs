//! The names a roster gives agents, accounts and harnesses, and the one rule
//! for them. A run id starts with its agent's name, so the rule also bounds
//! what an id can be. An agent's name and an account's are each a type of
//! their own, made only by parsing, so one can't be passed for the other.

use crate::prelude::*;
use core::borrow::Borrow;
use core::fmt;
use core::marker::PhantomData;

/// The rule as a refusal says it: "needs a name that …".
pub const NAME_RULE: &str = "starts with a lowercase letter and has only lowercase letters, digits and hyphens";

/// A lowercase letter, then lowercase letters, digits and hyphens.
pub(crate) fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub type AgentName = Name<OfAgent>;
pub type AccountName = Name<OfAccount>;

/// A name that keeps the rule, of what `Of` says.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Name<Of> {
    text: String,
    of: PhantomData<Of>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OfAgent {}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OfAccount {}

#[derive(Debug, PartialEq)]
pub struct InvalidName(String);

impl<Of> Name<Of> {
    pub fn parse(text: &str) -> Result<Name<Of>, InvalidName> {
        if is_valid_name(text) {
            Ok(Name {
                text: text.to_string(),
                of: PhantomData,
            })
        } else {
            Err(InvalidName(text.to_string()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl<Of> fmt::Display for Name<Of> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// A map keyed by names is looked up by text too, as a caller typed it or a
/// roster file has it.
impl<Of> Borrow<str> for Name<Of> {
    fn borrow(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for InvalidName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` isn't a name: one {NAME_RULE}", self.0)
    }
}

impl core::error::Error for InvalidName {}

/// A name a test writes out.
#[cfg(test)]
pub(crate) fn named<Of>(text: &str) -> Name<Of> {
    Name::parse(text).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_a_lowercase_letter_and_then_letters_digits_and_hyphens() {
        for name in ["a", "neon", "lab-claude", "x9-"] {
            assert_eq!(
                AgentName::parse(name).map(|name| name.to_string()),
                Ok(name.to_string())
            );
        }
        for name in [
            "",
            " ",
            "Neon",
            "neon ",
            "foo bar",
            "9lab",
            "-lab",
            "lab_claude",
            "lab.claude",
            "../neon",
            "lab/x",
            "é",
            "labé",
            "neon\n",
        ] {
            assert_eq!(AccountName::parse(name), Err(InvalidName(name.to_string())), "{name:?}");
        }
    }
}
