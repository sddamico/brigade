use crate::prelude::*;
use core::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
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
    fn every_effort_is_known_by_its_name() {
        let after = |effort: &Effort| match effort {
            Effort::Low => Some(Effort::Medium),
            Effort::Medium => Some(Effort::High),
            Effort::High => Some(Effort::Xhigh),
            Effort::Xhigh => Some(Effort::Max),
            Effort::Max => Some(Effort::Ultra),
            Effort::Ultra => None,
        };
        let every: Vec<Effort> = std::iter::successors(Some(Effort::Low), after).collect();
        assert_eq!(Effort::ALL.to_vec(), every);
        for effort in Effort::ALL {
            assert_eq!(Effort::parse(effort.as_str()), Some(effort));
        }
    }
}
