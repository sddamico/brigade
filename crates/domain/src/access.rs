/// Whether a run may change files. Read-only runs remove the harness's file-edit
/// tools; Codex additionally sandboxes its shell read-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    ReadOnly,
    Write,
}

impl Access {
    pub const ALL: [Access; 2] = [Access::ReadOnly, Access::Write];

    /// What a run that was or wasn't asked to write may do.
    pub fn of(write: bool) -> Access {
        if write { Access::Write } else { Access::ReadOnly }
    }

    pub fn parse(name: &str) -> Option<Access> {
        Access::ALL.into_iter().find(|access| access.as_str() == name)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Access::ReadOnly => "read-only",
            Access::Write => "write",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_mode_is_known_by_its_name() {
        for access in [false, true].map(Access::of) {
            assert_eq!(Access::parse(access.as_str()), Some(access));
        }
    }
}
