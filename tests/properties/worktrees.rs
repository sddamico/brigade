//! What becomes of an agent's work when brigade puts its worktree away: each
//! case makes a real repo and worktree, does to it what an agent might, and
//! checks that ending the run, follow-ups and pruning lose none of it.

use brigade_backend::settings::{Probes, Settings};
use brigade_backend::time::SystemClock;
use brigade_backend::worktree::{self, Finish, Worktree, WorktreeState};
use brigade_domain::run_id::RunId;
use brigade_domain::vars::Env;
use proptest::prelude::*;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// `tracked` and `sub/tracked` are in the commit the run starts from.
const FILES: [&str; 4] = ["tracked", "sub/tracked", "new", "sub/new"];

/// Something an agent does in its worktree. Git refuses some of them where
/// they don't apply, as it would the agent.
#[derive(Clone, Debug)]
enum Act {
    Write(&'static str, u8),
    Delete(&'static str),
    /// Everything, along with a new version of a file.
    Commit(&'static str, u8),
    /// To a branch of its own, made if it isn't there.
    Switch(&'static str),
    SwitchBack,
    Detach,
    /// To the commit before HEAD, detached.
    StepBack,
    RenameBranch,
    /// The run's, which leaves HEAD detached.
    DeleteBranch,
    Merge(&'static str),
    Rebase(&'static str),
    Stash,
}

#[derive(Clone, Debug)]
struct Run {
    acts: Vec<Act>,
    done: bool,
}

fn act() -> impl Strategy<Value = Act> {
    let file = || prop::sample::select(FILES.to_vec());
    let branch = || prop::sample::select(vec!["feature", "other"]);
    prop_oneof![
        6 => (file(), 0..4_u8).prop_map(|(file, text)| Act::Write(file, text)),
        2 => file().prop_map(Act::Delete),
        8 => (file(), 0..4_u8).prop_map(|(file, text)| Act::Commit(file, text)),
        4 => branch().prop_map(Act::Switch),
        2 => Just(Act::SwitchBack),
        2 => Just(Act::Detach),
        4 => Just(Act::StepBack),
        1 => Just(Act::RenameBranch),
        1 => Just(Act::DeleteBranch),
        1 => branch().prop_map(Act::Merge),
        1 => branch().prop_map(Act::Rebase),
        1 => Just(Act::Stash),
    ]
}

fn run() -> impl Strategy<Value = Run> {
    (prop::collection::vec(act(), 0..8), any::<bool>()).prop_map(|(acts, done)| Run { acts, done })
}

/// By the user, or by read-only runs, which put nothing away. The run's branch
/// is as likely to be gone after it as not.
fn between_runs() -> impl Strategy<Value = Vec<Act>> {
    let gone = prop_oneof![
        2 => Just(None),
        1 => Just(Some(Act::RenameBranch)),
        1 => Just(Some(Act::DeleteBranch)),
    ];
    (prop::collection::vec(act(), 0..3), gone).prop_map(|(mut acts, gone)| {
        acts.extend(gone);
        acts
    })
}

fn try_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = worktree::without_repo_vars(&mut Command::new("git"))
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim_end().to_string();
    match output.status.success() {
        true => Ok(text(&output.stdout)),
        false => Err(text(&output.stderr)),
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    try_git(dir, args).unwrap_or_else(|error| panic!("git {args:?}: {error}"))
}

/// A repo with a commit, which the machine's own git config doesn't reach
/// where it would matter.
fn repo(dir: &Path, untracked: Option<&str>) -> PathBuf {
    let repo = dir.join("repo");
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(repo.join("tracked"), "start").unwrap();
    fs::write(repo.join("sub/tracked"), "start").unwrap();
    git(&repo, &["init", "--quiet", "--initial-branch=main"]);
    let mut config = String::from(
        "[user]\nname = t\nemail = t@example.com\n[commit]\ngpgsign = false\n[core]\nhooksPath = /dev/null\n\
         excludesFile = /dev/null\neditor = true\nfsync = none\n[gc]\nauto = 0\n",
    );
    if let Some(untracked) = untracked {
        config.push_str(&format!("[status]\nshowUntrackedFiles = {untracked}\n"));
    }
    let file = repo.join(".git/config");
    fs::write(&file, fs::read_to_string(&file).unwrap() + &config).unwrap();
    git(&repo, &["add", "--all"]);
    git(&repo, &["commit", "--quiet", "-m", "start"]);
    repo
}

fn write(worktree: &Path, file: &str, text: u8) {
    fs::create_dir_all(worktree.join("sub")).unwrap();
    fs::write(worktree.join(file), format!("text {text}")).unwrap();
}

fn take(worktree: &Worktree, act: &Act) {
    let path = &worktree.path;
    let tried = match act {
        Act::Write(file, text) => {
            write(path, file, *text);
            return;
        }
        Act::Delete(file) => {
            // It may not be there.
            let _gone = fs::remove_file(path.join(file)).is_ok();
            return;
        }
        Act::Commit(file, text) => {
            write(path, file, *text);
            git(path, &["add", "--all"]);
            try_git(path, &["commit", "--quiet", "-m", "the agent's"])
        }
        Act::Switch(branch) => try_git(path, &["checkout", "--quiet", branch])
            .or_else(|_| try_git(path, &["checkout", "--quiet", "-b", branch])),
        Act::SwitchBack => try_git(path, &["checkout", "--quiet", &worktree.branch]),
        Act::Detach => try_git(path, &["checkout", "--quiet", "--detach"]),
        Act::StepBack => try_git(path, &["checkout", "--quiet", "--detach", "HEAD~1"]),
        Act::RenameBranch => try_git(path, &["branch", "-m", "renamed"]),
        Act::DeleteBranch => try_git(path, &["checkout", "--quiet", "--detach"])
            .and_then(|_| try_git(path, &["branch", "--quiet", "-D", &worktree.branch])),
        Act::Merge(branch) => try_git(path, &["merge", "--quiet", "--no-edit", branch]),
        Act::Rebase(branch) => try_git(path, &["rebase", "--quiet", branch]),
        Act::Stash => try_git(path, &["stash", "--quiet", "--include-untracked"]),
    };
    // Where git refuses, the agent is left where it was.
    drop(tried);
}

/// Every commit something still points at: a branch, a stash, or the HEAD of
/// a worktree.
fn commits(repo: &Path) -> BTreeSet<String> {
    let mut from = vec!["rev-list".to_string(), "--all".into()];
    from.extend(
        git(repo, &["worktree", "list", "--porcelain"])
            .lines()
            .filter_map(|line| line.strip_prefix("HEAD "))
            .map(String::from),
    );
    let from: Vec<&str> = from.iter().map(String::as_str).collect();
    git(repo, &from).lines().map(String::from).collect()
}

/// The files whose changes aren't in HEAD, and what each now holds; None for
/// one that was deleted.
fn uncommitted(path: &Path) -> BTreeSet<(String, Option<String>)> {
    let status = git(
        path,
        &["status", "--porcelain", "--untracked-files=all", "--no-renames", "-z"],
    );
    status
        .split('\0')
        .filter_map(|entry| entry.get(3..))
        .map(|file| (file.to_string(), fs::read_to_string(path.join(file)).ok()))
        .collect()
}

fn tip(repo: &Path, branch: &str) -> Option<String> {
    try_git(
        repo,
        &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")],
    )
    .ok()
}

/// Every branch but the run's, and the commit it's at.
fn other_branches(worktree: &Worktree) -> BTreeSet<String> {
    let branches = git(
        &worktree.repo,
        &["for-each-ref", "--format=%(refname:short) %(objectname)", "refs/heads"],
    );
    branches
        .lines()
        .filter(|line| !line.starts_with(&format!("{} ", worktree.branch)))
        .map(String::from)
        .collect()
}

/// What an agent left, before brigade puts its worktree away.
struct Left {
    commits: BTreeSet<String>,
    uncommitted: BTreeSet<(String, Option<String>)>,
    tip: Option<String>,
    on_the_runs_branch: bool,
    other_branches: BTreeSet<String>,
}

impl Left {
    fn by(worktree: &Worktree) -> Left {
        Left {
            commits: commits(&worktree.repo),
            uncommitted: uncommitted(&worktree.path),
            tip: tip(&worktree.repo, &worktree.branch),
            on_the_runs_branch: git(&worktree.path, &["branch", "--show-current"]) == worktree.branch,
            other_branches: other_branches(worktree),
        }
    }

    /// Whether everything is still there: each commit on something, and each
    /// change where it was, committed since or not.
    fn is_kept(&self, worktree: &Worktree, state: &WorktreeState) -> Result<(), TestCaseError> {
        let now = commits(&worktree.repo);
        let lost: Vec<_> = self.commits.difference(&now).collect();
        prop_assert!(lost.is_empty(), "{state:?} left commits on nothing: {lost:?}");
        for (file, text) in &self.uncommitted {
            // Checking a branch out brings back a file deleted off it, when
            // the branch has another version of the file.
            if text.is_none() && !self.on_the_runs_branch {
                continue;
            }
            let after = fs::read_to_string(worktree.path.join(file)).ok();
            prop_assert_eq!(&after, text, "{:?} lost the change to {}", state, file);
        }
        if let (Some(before), Some(after)) = (&self.tip, tip(&worktree.repo, &worktree.branch)) {
            prop_assert!(
                try_git(&worktree.repo, &["merge-base", "--is-ancestor", before, &after]).is_ok(),
                "{state:?} moved the run's branch off its commits"
            );
        }
        prop_assert_eq!(
            &other_branches(worktree),
            &self.other_branches,
            "{:?} moved a branch that isn't the run's",
            state
        );
        Ok(())
    }
}

/// Whether what brigade says of the worktree is so.
fn is_true(state: &WorktreeState, worktree: &Worktree) -> Result<(), TestCaseError> {
    let path = &worktree.path;
    let tip = tip(&worktree.repo, &worktree.branch);
    if *state == WorktreeState::Removed {
        prop_assert!(
            !path.exists() && tip.is_none(),
            "the worktree or its branch is still there"
        );
        return Ok(());
    }
    prop_assert!(path.exists(), "{state:?}, but the worktree is gone");
    let head = git(path, &["rev-parse", "HEAD"]);
    let on = git(path, &["branch", "--show-current"]);
    match state {
        WorktreeState::Committed { commit } => {
            prop_assert!(head.starts_with(commit.as_str()), "HEAD is {head}, not {commit}");
            prop_assert_eq!(&on, &worktree.branch);
            prop_assert_eq!(uncommitted(path), BTreeSet::new(), "not all of it was committed");
        }
        WorktreeState::Unchanged => {
            prop_assert_eq!(&head, &worktree.base);
            prop_assert_eq!(&on, &worktree.branch);
            prop_assert_eq!(uncommitted(path), BTreeSet::new(), "it has changes");
        }
        WorktreeState::OffBranch(off) => {
            prop_assert!(head.starts_with(&off.commit), "HEAD is {head}, not {}", off.commit);
            prop_assert_eq!(&on, off.on_branch.as_deref().unwrap_or_default());
        }
        WorktreeState::Kept { missing } => {
            prop_assert!(!missing);
            prop_assert_eq!(&on, &worktree.branch);
        }
        WorktreeState::Uncommitted { error } => prop_assert!(false, "nothing here stops a commit: {error}"),
        WorktreeState::Removed => {}
    }
    Ok(())
}

/// The repo a hook runs these in reaches them only as variables, so this runs
/// a case of the property as its own process.
#[test]
fn these_tests_leave_the_repo_a_git_hook_runs_them_from_alone() {
    let home = tempfile::tempdir().unwrap();
    let hooked = repo(home.path(), None);
    let state = || {
        (
            git(&hooked, &["for-each-ref"]),
            git(&hooked, &["config", "--local", "--list"]),
            uncommitted(&hooked),
        )
    };
    let before = state();
    let tests = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "worktrees::putting_a_worktree_away_loses_none_of_the_agents_work",
        ])
        .env("PROPTEST_CASES", "8")
        .env("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1")
        .env("GIT_DIR", hooked.join(".git"))
        .env("GIT_INDEX_FILE", hooked.join(".git/index"))
        .output()
        .unwrap();
    assert_eq!(state(), before, "the hook's repo changed");
    let said = String::from_utf8_lossy(&tests.stdout);
    assert!(said.contains("1 passed"), "{said}");
}

proptest! {
    // Each case runs git a hundred times or so.
    #![proptest_config(ProptestConfig {
        cases: ProptestConfig::default().cases / 8,
        ..ProptestConfig::default()
    })]

    #[test]
    fn putting_a_worktree_away_loses_none_of_the_agents_work(
        untracked in prop_oneof![Just(None), Just(Some("no"))],
        first in run(),
        follow_ups in prop::collection::vec((between_runs(), run()), 0..3),
        since in between_runs(),
    ) {
        let home = tempfile::tempdir().unwrap();
        let env = Env::from_pairs([("HOME", home.path().to_str().unwrap())]);
        let settings = Settings::new(env, Probes::default(), Arc::new(SystemClock)).unwrap();
        let repo = repo(home.path(), untracked);
        let checkout = (git(&repo, &["rev-parse", "HEAD"]), uncommitted(&repo));
        let id = RunId::parse("example-0a1b2c").unwrap();
        let (mut worktree, cwd) = worktree::create(&settings, &repo, &id).unwrap();

        for (before, run) in std::iter::once((Vec::new(), first)).chain(follow_ups) {
            for act in &before {
                take(&worktree, act);
            }
            worktree = match worktree::existing(&settings, &cwd) {
                Ok(Some(found)) => Worktree { reused: worktree.reused, ..found },
                other => return Err(TestCaseError::fail(format!("the run isn't in its worktree: {other:?}"))),
            };
            for act in &run.acts {
                take(&worktree, act);
            }
            let left = Left::by(&worktree);
            let finish = match run.done {
                true => Finish::Commit { message: "the run's".into() },
                false => Finish::Tidy,
            };
            let report = worktree::finish(&worktree, finish, None);
            left.is_kept(&worktree, &report.worktree)?;
            is_true(&report.worktree, &worktree)?;
            prop_assert_eq!(report.checkout_changed, None);
            if !worktree.path.exists() {
                break;
            }
            worktree.reused = true;
        }
        if worktree.path.exists() {
            for act in &since {
                take(&worktree, act);
            }
            let left = Left::by(&worktree);
            let state = worktree::tidy_abandoned(&worktree);
            left.is_kept(&worktree, &state)?;
            prop_assert_eq!(state == WorktreeState::Removed, !worktree.path.exists());
        }
        prop_assert_eq!((git(&repo, &["rev-parse", "HEAD"]), uncommitted(&repo)), checkout);
    }
}
