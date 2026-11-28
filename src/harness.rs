use crate::custom::CustomHarness;
use crate::effort::{Effort, Efforts};
use serde::{Deserialize, Serialize};
use std::fmt;

/// The CLI an agent runs in. The three built-in harnesses are handled in code,
/// quirks and all; a custom one is declared in the user's roster.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    Claude,
    Codex,
    Agy,
    Custom(Box<CustomHarness>),
}

/// The built-in harnesses' names, which a custom harness can't take.
pub const BUILT_IN_NAMES: [&str; 3] = ["claude", "codex", "agy"];

impl Harness {
    pub fn built_in(name: &str) -> Option<Harness> {
        match name {
            "claude" => Some(Harness::Claude),
            "codex" => Some(Harness::Codex),
            "agy" => Some(Harness::Agy),
            _ => None,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Agy => "agy",
            Harness::Custom(custom) => &custom.name,
        }
    }

    pub fn program(&self) -> &str {
        match self {
            Harness::Custom(custom) => &custom.program,
            built_in => built_in.name(),
        }
    }

    pub fn product(&self) -> &str {
        match self {
            Harness::Claude => "Claude Code",
            Harness::Codex => "Codex",
            Harness::Agy => "Antigravity",
            Harness::Custom(custom) => custom.product.as_deref().unwrap_or(&custom.name),
        }
    }

    /// The effort levels the harness's CLI accepts. agy's Gemini 4 families only
    /// come in low through xhigh tiers.
    pub fn efforts(&self) -> Efforts<'_> {
        use Effort::*;
        Efforts(match self {
            Harness::Claude => &[Low, Medium, High, Xhigh, Max],
            Harness::Codex => &[Low, Medium, High, Xhigh, Max, Ultra],
            Harness::Agy => &[Low, Medium, High, Xhigh],
            Harness::Custom(custom) => &custom.efforts,
        })
    }

    /// A custom harness declared without `resume_args` can't continue a session.
    pub fn can_resume(&self) -> bool {
        match self {
            Harness::Custom(custom) => !custom.resume_args.is_empty(),
            _ => true,
        }
    }
}

impl fmt::Display for Harness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}
