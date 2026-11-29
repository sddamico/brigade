use serde::{Deserialize, Serialize};

/// Whether a run may change files. Read-only runs remove the harness's file-edit
/// tools; Codex additionally sandboxes its shell read-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Access {
    ReadOnly,
    Write,
}

impl Access {
    /// What a run that was or wasn't asked to write may do.
    pub fn of(write: bool) -> Access {
        if write { Access::Write } else { Access::ReadOnly }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Access::ReadOnly => "read-only",
            Access::Write => "write",
        }
    }
}
