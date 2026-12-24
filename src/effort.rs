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

/// The efforts something takes, as a message says it after "takes": "effort
/// low, medium, high".
pub fn phrase(efforts: &[Effort]) -> String {
    let names: Vec<&str> = efforts.iter().map(|effort| effort.as_str()).collect();
    match names.as_slice() {
        [] => "no effort levels".into(),
        names => format!("effort {}", names.join(", ")),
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
