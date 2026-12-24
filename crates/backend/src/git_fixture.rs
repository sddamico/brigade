//! Runs git in a test repo with fixed author settings and without hook repo
//! variables, shared by backend and root unit tests until `fixtures.rs` moves.

use crate::worktree::without_repo_vars;
use std::path::Path;
use std::process::Command;

/// What git prints for `args` in `dir`, trimmed. It commits as someone made
/// up, whatever the machine's own git config says.
pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let output = without_repo_vars(&mut Command::new("git"))
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}
