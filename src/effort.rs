use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Ultra,
}

impl Effort {
    /// Every effort, lowest first.
    pub const ALL: [Effort; 6] = [
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
        Effort::Ultra,
    ];

    pub fn parse(name: &str) -> Option<Effort> {
        Effort::ALL.into_iter().find(|effort| effort.as_str() == name)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
            Effort::Ultra => "ultra",
        }
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub struct Efforts<'a>(pub(crate) &'a [Effort]);

impl<'a> Efforts<'a> {
    pub fn as_slice(&self) -> &'a [Effort] {
        self.0
    }

    pub fn supports(&self, effort: Effort) -> bool {
        self.0.contains(&effort)
    }
}

impl fmt::Display for Efforts<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some((first, rest)) = self.0.split_first() else {
            return f.write_str("no effort levels");
        };
        write!(f, "effort {first}")?;
        for effort in rest {
            write!(f, ", {effort}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_effort_has_one_name_everywhere() {
        for effort in Effort::ALL {
            assert_eq!(serde_json::to_value(effort).unwrap(), effort.as_str());
            assert_eq!(Effort::parse(effort.as_str()), Some(effort));
        }
        let names = Effort::ALL.map(|effort| format!("`{effort}`")).join(", ");
        let refused = serde_json::from_str::<Effort>("\"\"").unwrap_err().to_string();
        assert!(
            refused.contains(&format!("expected one of {names} at ")),
            "serde lists every variant: {refused}"
        );
    }
}
