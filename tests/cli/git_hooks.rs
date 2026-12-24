//! brigade started from a git hook, or by `git rebase --exec`. git gives those
//! variables that name the repo they're for, which isn't always the run's.

use super::*;

/// A repo whose hook starts brigade.
struct Hooked<'a> {
    sandbox: &'a Sandbox,
    path: PathBuf,
}

impl Hooked<'_> {
    fn new(sandbox: &Sandbox) -> Hooked<'_> {
        let path = sandbox.root().join("hooked");
        fs::create_dir_all(&path).unwrap();
        sandbox.git_in(&path, &["init", "-q", "-b", "main"]);
        sandbox.git_in(&path, &["commit", "-q", "--allow-empty", "-m", "the hook's"]);
        Hooked { sandbox, path }
    }

    /// `brigade run` as the hook would start it, in the sandbox's work dir.
    fn run(&self, args: &[&str]) -> Command {
        let git_dir = self.path.join(".git");
        let mut command = self.sandbox.command(&["run", "--cwd"]);
        command
            .arg(self.sandbox.work())
            .args(args)
            .current_dir(&self.path)
            .env("GIT_INDEX_FILE", git_dir.join("index"))
            .env("GIT_DIR", git_dir)
            .env("GIT_PREFIX", "");
        command
    }

    /// Its branches with their commits, its settings, and what it has staged.
    fn state(&self) -> [String; 3] {
        [
            &["for-each-ref"][..],
            &["config", "--local", "--list"],
            &["ls-files", "--stage"],
        ]
        .map(|args| self.sandbox.git_in(&self.path, args))
    }
}

#[test]
fn a_worktree_run_from_a_hook_is_made_in_the_repo_it_was_asked_for() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let hooked = Hooked::new(&sandbox);
    let before = hooked.state();
    let output = hooked
        .run(&["--write", "--worktree", "--json", "sol", "job"])
        .env(FAKE_WRITE, "new.txt")
        .output()
        .unwrap();
    assert_eq!(hooked.state(), before, "the hook's repo changed");
    let branch = run_from_json(&output).worktree.unwrap().branch;
    assert_eq!(
        sandbox.git(&["ls-tree", "--name-only", &branch, "new.txt"]).trim(),
        "new.txt"
    );
}

#[test]
fn an_agents_own_git_commands_work_on_the_repo_it_runs_in() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let hooked = Hooked::new(&sandbox);
    let before = hooked.state();
    let output = hooked
        .run(&["--write", "sol", "job"])
        .env(FAKE_COMMIT, "mine.txt")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(hooked.state(), before, "the hook's repo changed");
    assert_eq!(
        sandbox.git(&["ls-tree", "--name-only", "HEAD", "mine.txt"]).trim(),
        "mine.txt"
    );
}

/// Git's config can come from the environment too, as where a container's
/// checkouts belong to another user.
#[test]
fn git_config_from_the_environment_reaches_brigades_git_and_the_agents() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let output = sandbox
        .command(&["run", "--write", "--worktree", "--json", "sol", "job"])
        .env(FAKE_COMMIT, "mine.txt")
        .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
        .envs([
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "safe.directory"),
            ("GIT_CONFIG_VALUE_0", "*"),
        ])
        .output()
        .unwrap();
    let branch = run_from_json(&output).worktree.unwrap().branch;
    assert_eq!(
        sandbox.git(&["ls-tree", "--name-only", &branch, "mine.txt"]).trim(),
        "mine.txt"
    );
}
