use super::{Kinded, Reader, RunOption};
use brigade_backend::worktree::CantBranch;

impl Kinded for CantBranch {
    fn kind(&self) -> &'static str {
        match self {
            CantBranch::NotInARepo { .. } => "worktree_needs_a_repo",
            CantBranch::NoCommit { .. } => "worktree_needs_a_commit",
            CantBranch::NotInHead { .. } => "worktree_needs_a_committed_dir",
            CantBranch::Git(_) => "worktree_git_failed",
        }
    }

    fn message(&self, reader: Reader<'_>) -> String {
        let worktree = RunOption::Worktree.named_for(reader);
        match self {
            CantBranch::NotInARepo { cwd } => {
                format!("{worktree} needs a git repo, and {} isn't in one", cwd.display())
            }
            CantBranch::NoCommit { repo } => {
                format!(
                    "{worktree} needs a commit to branch from, and {} has none yet",
                    repo.display()
                )
            }
            CantBranch::NotInHead { cwd } => format!(
                "{worktree} makes the worktree from HEAD, and {} isn't in that commit; run from a directory \
                 that is, or commit this one first",
                cwd.display()
            ),
            CantBranch::Git(error) => format!("{worktree} needs git to make the worktree, and it failed: {error}"),
        }
    }
}
