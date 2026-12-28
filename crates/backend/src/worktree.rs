//! Worktrees give each writer on a team its own checkout, on a branch of its
//! own, so their changes can be reviewed and merged one at a time.

use crate::lock::{FileLock, lock_dir_within};
use crate::settings::Settings;
use brigade_domain::names::{AccountName, AgentName};
use brigade_domain::run_id::RunId;
use serde::{Deserialize, Serialize};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    /// The main checkout the worktree belongs to.
    pub repo: PathBuf,
    /// The commit the run started from.
    pub base: String,
    /// `checkout` had uncommitted changes, which the worktree doesn't have,
    /// since it starts from HEAD.
    #[serde(default)]
    pub left_out_uncommitted: bool,
    /// The run continues in a worktree an earlier run made, so it isn't this
    /// run's to remove.
    #[serde(default)]
    pub reused: bool,
    /// The run started with the worktree off `branch`, as an earlier run or
    /// the user left it.
    #[serde(default)]
    pub off_branch: bool,
    /// The branch the worktree was on then, when it wasn't `branch`. None for a
    /// detached HEAD too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_on: Option<String>,
    /// The user's checkout the worktree stands in for, which the agent must
    /// leave alone, and its HEAD and branch when the run started.
    pub checkout: PathBuf,
    /// None before the checkout's first commit, such as on an orphan branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_head: Option<String>,
    /// None for a detached HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_branch: Option<String>,
}

/// What a run did to its worktree, and to the user's checkout.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorktreeReport {
    pub worktree: WorktreeState,
    /// A branch the agent switched the worktree to, which it was switched back
    /// from when the run ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_branch: Option<AgentBranch>,
    /// How the checkout changed during the run, which it never should.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_changed: Option<CheckoutChange>,
}

/// A branch the agent switched the worktree to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentBranch {
    pub name: String,
    /// Whether the agent made it, rather than switched to one that may be the
    /// user's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub made: bool,
    /// Its commits that the run's branch doesn't have, oldest first: the agent
    /// went another way than the run's branch, and they stay on its own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diverged: Vec<String>,
}

/// How the user's checkout moved while a run had its worktree: a switched
/// branch or a new HEAD means the agent worked there instead.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckoutChange {
    /// None is a detached HEAD.
    Branch { was: Option<String>, now: Option<String> },
    /// The same branch, at another commit.
    Head { was: String, now: String },
}

/// What became of a run's worktree once the run ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WorktreeState {
    Committed {
        commit: String,
    },
    Unchanged,
    Uncommitted {
        error: String,
    },
    /// A failed or cancelled run that left nothing behind: worktree and branch removed.
    Removed,
    /// A failed or cancelled run's worktree, kept because it has changes or
    /// belongs to an earlier run.
    Kept {
        /// Its directory isn't there: the agent deleted or moved it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        missing: bool,
    },
    /// The agent left the worktree where brigade couldn't put it back on the
    /// run's branch, so its work is there and not on that branch.
    OffBranch(OffBranch),
}

/// Where a worktree that isn't on its run's branch was left, and why.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OffBranch {
    /// HEAD, as the agent left it.
    pub commit: String,
    /// None for a detached HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_branch: Option<String>,
    pub reason: OffBranchReason,
}

/// Why brigade couldn't check the run's branch back out in its worktree.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OffBranchReason {
    /// The agent committed on a detached HEAD, off the run's branch: checking
    /// that branch out would leave those commits on no branch.
    DetachedCommits,
    /// Checking the run's branch out would overwrite changes the agent left
    /// uncommitted.
    UncommittedInTheWay,
}

/// Why a directory has nothing to make a worktree from.
#[derive(Clone, Debug, PartialEq)]
pub enum CantBranch {
    NotInARepo {
        cwd: PathBuf,
    },
    NoCommit {
        repo: PathBuf,
    },
    NotInHead {
        cwd: PathBuf,
    },
    /// git couldn't say, with why.
    Git(String),
}

/// Why a run's worktree wasn't made.
#[derive(Debug, PartialEq)]
pub enum CreateError {
    CantBranch(CantBranch),
    /// git failed, with what it said.
    Git(String),
}

impl From<String> for CreateError {
    fn from(error: String) -> CreateError {
        CreateError::Git(error)
    }
}

/// How long brigade waits for its turn at a repo's worktrees. Making one can
/// take minutes in a large repo, or start a hook that itself waits for brigade,
/// and going ahead anyway rarely fails.
const TURN: Duration = Duration::from_secs(10);

/// Held while brigade adds or removes one of `repo`'s worktrees, or moves a
/// branch: git reads every worktree's files for each of those, and fails on
/// ones another git is halfway through writing.
fn turn_at(repo: &Path) -> Option<FileLock> {
    lock_dir_within(repo, TURN)
}

/// The checkout containing `cwd`, when a worktree can be made from it: a git
/// repo with a commit to branch from, which has `cwd` in it. The run runs in
/// the same directory of the worktree, which starts from HEAD, so it has no
/// directory that's empty or untracked there.
pub(crate) fn branchable(cwd: &Path) -> Result<PathBuf, CantBranch> {
    let root = toplevel(cwd)
        .map_err(CantBranch::Git)?
        .ok_or_else(|| CantBranch::NotInARepo { cwd: cwd.to_path_buf() })?;
    if object_at(&root, "HEAD").map_err(CantBranch::Git)?.is_none() {
        return Err(CantBranch::NoCommit { repo: root });
    }
    if object_at(cwd, "HEAD:./").map_err(CantBranch::Git)?.is_none() {
        return Err(CantBranch::NotInHead { cwd: cwd.to_path_buf() });
    }
    Ok(root)
}

/// Creates a worktree on a new `brigade/<run id>` branch from the HEAD of the
/// repo containing `cwd`, and returns it with the directory to run in: the same
/// subdirectory of the worktree that `cwd` is of the repo.
pub fn create(settings: &Settings, cwd: &Path, run_id: &RunId) -> Result<(Worktree, PathBuf), CreateError> {
    let root = branchable(cwd).map_err(CreateError::CantBranch)?;
    let prefix = git(cwd, &["rev-parse", "--show-prefix"])?;
    let left_out_uncommitted = !git(&root, &["status", "--porcelain"])?.trim().is_empty();
    let repo = main_checkout(&root)?;
    let name = repo
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into());
    let path = settings.worktrees_dir().join(name).join(run_id.as_str());
    let branch = branch_of(run_id);
    let path_arg = path.to_string_lossy();
    let branch_existed = object_at(&root, &branch_ref(&branch))?.is_some();
    // Read before the worktree is there to leave behind if git fails.
    let base = head(&root)?;
    let checkout_branch = current_branch(&root)?;
    let _turn = turn_at(&repo);
    // Set before the branch is there, so a prune can tell a worktree whose run
    // was killed as it started. Deleting the branch deletes this with it.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "without it a reused worktree is kept rather than pruned"
    )]
    let _ = git(&root, &["config", &base_key(&branch), &base]);
    // `drops_commits` needs the log of its HEAD, which git otherwise leaves out for some users and bare repos.
    let logged = ["-c", "core.logAllRefUpdates=true", "worktree", "add", "--quiet", "-b"];
    if let Err(error) = git(&root, &[&logged[..], &[&branch, &path_arg, &base]].concat()) {
        // `worktree add -b` makes the branch before it makes the directory, and
        // leaves both when a `post-checkout` hook fails. The branch can't go
        // before the worktree, and takes its config with it, if it was made.
        if !branch_existed {
            for left in [
                &["worktree", "remove", "--force", &path_arg][..],
                &["branch", "--quiet", "-D", &branch],
                &["config", "--remove-section", &format!("branch.{branch}")],
            ] {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the failure to report is the worktree's; a branch left behind does no harm"
                )]
                let _ = git(&root, left);
            }
        }
        return Err(CreateError::Git(error));
    }
    // git's prefix ends in a slash (`sub/`), or is empty at the repo root.
    // Joined as it is, either leaves a trailing slash in the paths brigade
    // prints; collecting the components drops it.
    let run_cwd: PathBuf = path.join(prefix.trim()).components().collect();
    let worktree = Worktree {
        path,
        branch,
        repo,
        base: base.clone(),
        left_out_uncommitted,
        reused: false,
        off_branch: false,
        started_on: None,
        checkout: root,
        checkout_head: Some(base),
        checkout_branch,
    };
    Ok((worktree, run_cwd))
}

/// The brigade worktree `cwd` is in, when a run continues in one an earlier run
/// made, or None when it isn't in one. Its directory is named after that run,
/// which says what its branch is even when the worktree was left off it, or when
/// the branch was renamed or deleted since: the run then starts from HEAD, and
/// `finish` makes the branch again.
pub fn existing(settings: &Settings, cwd: &Path) -> Result<Option<Worktree>, String> {
    if !cwd.starts_with(settings.worktrees_dir()) {
        return Ok(None);
    }
    let Some(path) = toplevel(cwd)? else {
        return Ok(None);
    };
    let name = path.file_name().and_then(|name| name.to_str());
    let Some(made_by) = name.and_then(|name| RunId::parse(name).ok()) else {
        return Ok(None);
    };
    if !is_worktree(&path)? {
        return Ok(None);
    }
    let branch = branch_of(&made_by);
    let repo = main_checkout(&path)?;
    let checkout_head = object_at(&repo, "HEAD")?;
    let checkout_branch = current_branch(&repo)?;
    let on = current_branch(&path)?;
    // This run's own start, not the branch's (`tidy_abandoned` reads that from
    // git config), so `commit` counts only what this run added to it.
    let base = match object_at(&path, &branch_ref(&branch))? {
        Some(tip) => tip,
        None => head(&path)?,
    };
    let off_branch = on.as_deref() != Some(branch.as_str());
    Ok(Some(Worktree {
        base,
        path,
        branch,
        checkout: repo.clone(),
        repo,
        left_out_uncommitted: false,
        reused: true,
        off_branch,
        started_on: on.filter(|_| off_branch),
        checkout_head,
        checkout_branch,
    }))
}

/// Removes the worktree made for `run`, which has no record: whatever started
/// it was killed first. One that isn't as it was made stays, and so does one
/// that isn't `unused`.
pub(crate) fn tidy_unrecorded(settings: &Settings, run: &RunId, unused: impl Fn(&Path) -> bool) {
    let repos = std::fs::read_dir(settings.worktrees_dir()).into_iter().flatten();
    for path in repos.flatten().map(|repo| repo.path().join(run.as_str())) {
        if path.is_dir()
            && let Ok(Some(worktree)) = existing(settings, &path)
            && unused(&path)
            && unused(&worktree.path)
        {
            tidy_abandoned(&worktree);
        }
    }
}

/// The branch of the worktree made for `run`.
fn branch_of(run: &RunId) -> String {
    format!("brigade/{run}")
}

fn branch_ref(branch: &str) -> String {
    format!("refs/heads/{branch}")
}

fn head(checkout: &Path) -> Result<String, String> {
    Ok(git(checkout, &["rev-parse", "HEAD"])?.trim().to_string())
}

/// None for a detached HEAD.
fn current_branch(checkout: &Path) -> Result<Option<String>, String> {
    let branch = git(checkout, &["branch", "--show-current"])?.trim().to_string();
    Ok(Some(branch).filter(|branch| !branch.is_empty()))
}

/// A commit as git abbreviates it for people.
pub fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn checkout_change(worktree: &Worktree) -> Option<CheckoutChange> {
    let branch = current_branch(&worktree.checkout).ok()?;
    if branch != worktree.checkout_branch {
        return Some(CheckoutChange::Branch {
            was: worktree.checkout_branch.clone(),
            now: branch,
        });
    }
    let was = worktree.checkout_head.clone()?;
    let now = head(&worktree.checkout).ok()?;
    (now != was).then_some(CheckoutChange::Head { was, now })
}

/// The task's first line as the subject, so the branch's log says what each
/// run did.
pub(crate) fn commit_message(task: &str, run: &RunId, agent: &AgentName, account: &AccountName) -> String {
    format!(
        "{}\n\nbrigade run {run}: {agent} on the {account} account\n",
        subject(task)
    )
}

/// The task's first line of words (not a code fence or a rule), cut at a word
/// to fit 72 characters.
fn subject(task: &str) -> String {
    // A fence's character and length: "```" or "~~~", three or more.
    let fence = |l: &str| {
        let l = l.trim_start();
        let mark = l.chars().next().filter(|c| *c == '`' || *c == '~')?;
        let len = l.chars().take_while(|c| *c == mark).count();
        (len >= 3).then_some((mark, len))
    };
    let words = |l: &&str| fence(l).is_none() && l.chars().any(char::is_alphanumeric);
    // A block closes only on a fence of its own character, at least as long.
    let mut open: Option<(char, usize)> = None;
    let prose = task.lines().find(|l| {
        match (open, fence(l)) {
            (None, Some(opening)) => open = Some(opening),
            (Some((mark, len)), Some((m, n))) if m == mark && n >= len => open = None,
            _ => {}
        }
        open.is_none() && words(l)
    });
    // A task that is all code takes its first line of code.
    let line = prose.or_else(|| task.lines().find(words)).unwrap_or("").trim();
    if line.chars().count() <= 72 {
        line.to_string()
    } else {
        let cut: String = line.chars().take(71).collect();
        let whole_word = line.chars().nth(71) == Some(' ');
        let cut = match cut.rsplit_once(' ') {
            Some((head, _)) if !whole_word => head,
            _ => cut.as_str(),
        };
        format!("{}…", cut.trim_end())
    }
}

/// How a run's worktree is left once the run ends.
pub enum Finish {
    /// Its changes are committed on its branch.
    Commit { message: String },
    /// It's removed if the run left nothing in it.
    Tidy,
}

/// Leaves a write run's worktree as its outcome asks, back on the run's branch
/// whatever that is, so the reply names the branch the worktree is on and a
/// follow-up there starts from it. A worktree that can't go back is left where
/// the agent left it: a finished run's changes are committed there if that's a
/// detached HEAD, on top of the commits already on it, and otherwise nothing is
/// committed or removed. `began` is when its agent did, if that's known.
pub fn finish(worktree: &Worktree, finish: Finish, began: Option<u64>) -> WorktreeReport {
    let (state, agent_branch) = match reclaim_branch(worktree, began) {
        Ok(agent_branch) => {
            let state = match finish {
                Finish::Commit { message } => commit(worktree, &message),
                Finish::Tidy => tidy(worktree),
            };
            (state, agent_branch)
        }
        Err(Unreclaimed::OffBranch(off)) => {
            let state = match (off.reason, finish) {
                (OffBranchReason::DetachedCommits, Finish::Commit { message }) => {
                    match commit_changes(worktree, &message) {
                        Ok(head) => WorktreeState::OffBranch(OffBranch {
                            commit: short_sha(&head).to_string(),
                            ..off
                        }),
                        Err(error) => WorktreeState::Uncommitted {
                            error: format!(
                                "{error}; its HEAD is detached at {}, with commits that aren't on the branch",
                                off.commit
                            ),
                        },
                    }
                }
                _ => WorktreeState::OffBranch(off),
            };
            (state, None)
        }
        Err(Unreclaimed::Git(error)) => match finish {
            Finish::Commit { .. } => (WorktreeState::Uncommitted { error }, None),
            Finish::Tidy => (tidy(worktree), None),
        },
    };
    WorktreeReport {
        worktree: state,
        agent_branch,
        checkout_changed: checkout_change(worktree),
    }
}

/// Commits whatever a finished write run left uncommitted. An agent that
/// committed its work itself has nothing left to commit, but its commits still
/// count as the run's changes.
fn commit(worktree: &Worktree, message: &str) -> WorktreeState {
    match commit_changes(worktree, message) {
        Ok(head) if head == worktree.base => WorktreeState::Unchanged,
        Ok(head) => WorktreeState::Committed {
            commit: short_sha(&head).to_string(),
        },
        Err(error) => WorktreeState::Uncommitted { error },
    }
}

/// Commits any uncommitted changes at the worktree's HEAD, and returns HEAD.
fn commit_changes(worktree: &Worktree, message: &str) -> Result<String, String> {
    if has_changes(&worktree.path)? {
        git(&worktree.path, &["add", "--all"])?;
        git(&worktree.path, &["commit", "--quiet", "-m", message])?;
    }
    head(&worktree.path)
}

/// Whether a worktree has changes its HEAD doesn't, new files among them even
/// where the user's git config keeps those out of `git status`.
fn has_changes(worktree: &Path) -> Result<bool, String> {
    let status = git(worktree, &["status", "--porcelain", "--untracked-files=normal"])?;
    Ok(!status.trim().is_empty())
}

/// Whether git, run in the worktree at `path`, works on that worktree. An agent
/// may delete its `.git`, or put another there, and git then works in whichever
/// repo that leads to or it finds further up, such as one the user keeps their
/// home directory in. git's own record of a worktree is named after the run and
/// says where its `.git` is, from the record's directory if it's set to keep
/// relative paths. One whose directory was moved says where that was, and is
/// still the run's.
fn is_worktree(path: &Path) -> Result<bool, String> {
    let said = git(path, &["rev-parse", "--absolute-git-dir", "--show-cdup"])?;
    let mut said = said.lines();
    let (record, up) = (
        Path::new(said.next().unwrap_or_default()),
        said.next().unwrap_or_default(),
    );
    let Ok(recorded) = std::fs::read_to_string(record.join("gitdir")) else {
        return Ok(false);
    };
    // Not followed: a link to another worktree's `.git` isn't this one's.
    let file = |path: PathBuf| {
        std::fs::symlink_metadata(path)
            .map(|file| (file.dev(), file.ino()))
            .ok()
    };
    let recorded = file(record.join(recorded.trim()));
    let is_here = recorded.is_none() || recorded == file(path.join(".git"));
    Ok(up.is_empty() && is_here && record.file_name() == path.file_name())
}

/// An agent may switch to a branch of its own (users' instructions often name
/// a branch convention) and leave its work there. The run's branch is
/// fast-forwarded to that commit and checked out again, with any uncommitted
/// changes, so the branch the reply names has the work. Moving it anywhere else
/// would drop the run's own commits, so when the agent's branch went another
/// way, the run's branch is checked out as it is and the agent's commits stay
/// on its branch. A run's branch that was renamed or deleted, by the agent or
/// since the last run, is made again where HEAD is. Returns the branch the agent
/// switched to, if it did. One the worktree was on when the run started is only
/// returned for commits the run's branch doesn't have.
fn reclaim_branch(worktree: &Worktree, began: Option<u64>) -> Result<Option<AgentBranch>, Unreclaimed> {
    if !is_worktree(&worktree.path)? {
        return Err("its .git no longer leads to the run's repo".to_string().into());
    }
    let current = current_branch(&worktree.path)?;
    if current.as_deref() == Some(worktree.branch.as_str()) {
        return Ok(None);
    }
    let _turn = turn_at(&worktree.repo);
    let run = branch_ref(&worktree.branch);
    let gone = object_at(&worktree.path, &run)?.is_none();
    let diverged = if gone || ask(&worktree.path, &["merge-base", "--is-ancestor", &run, "HEAD"])?.is_some() {
        // git won't force a branch an unfinished rebase in this worktree is
        // moving, but checks it out here at HEAD all the same.
        if git(&worktree.path, &["branch", "--force", &worktree.branch, "HEAD"]).is_err() {
            git(&worktree.path, &["checkout", "--quiet", "-B", &worktree.branch])?;
        }
        Vec::new()
    } else {
        git(&worktree.path, &["rev-list", "--reverse", "HEAD", &format!("^{run}")])?
            .lines()
            .map(|sha| short_sha(sha).to_string())
            .collect()
    };
    let off_branch = |reason| -> Result<Unreclaimed, String> {
        Ok(Unreclaimed::OffBranch(OffBranch {
            commit: short_sha(&head(&worktree.path)?).to_string(),
            on_branch: current.clone(),
            reason,
        }))
    };
    // A detached HEAD's commits are on no branch, so leaving it would lose them.
    if current.is_none() && !diverged.is_empty() {
        return Err(off_branch(OffBranchReason::DetachedCommits)?);
    }
    if let Err(error) = git(&worktree.path, &["checkout", "--quiet", &worktree.branch]) {
        // git refuses to check a branch out over changes it would overwrite.
        return Err(if has_changes(&worktree.path).unwrap_or(false) {
            off_branch(OffBranchReason::UncommittedInTheWay)?
        } else {
            Unreclaimed::Git(error)
        });
    }
    Ok(current
        .filter(|name| worktree.started_on.as_ref() != Some(name) || !diverged.is_empty())
        .map(|name| AgentBranch {
            made: began.is_some_and(|began| made_since(began, &name, worktree) == Ok(true)),
            name,
            diverged,
        }))
}

/// Whether an agent that began at `began` made the branch `name`, as git's log
/// of it tells: it was made since, or is the run's own, renamed since. One with
/// no log, or made in the second the agent began, may be the user's.
fn made_since(began: u64, name: &str, worktree: &Worktree) -> Result<bool, String> {
    let log = git(
        &worktree.path,
        &[
            "reflog",
            "show",
            "--date=unix",
            "--format=%gd %gs",
            &branch_ref(name),
            "--",
        ],
    )?;
    let renamed = format!("Branch: renamed {} to ", branch_ref(&worktree.branch));
    let entries = || log.lines().filter_map(|line| line.split_once("@{")?.1.split_once("} "));
    let is_since = |at: &str| at.parse::<u64>().is_ok_and(|at| at > began);
    let is_new = entries()
        .next_back()
        .is_some_and(|(at, what)| what.starts_with("branch: Created from ") && is_since(at));
    Ok(is_new || entries().any(|(at, what)| what.starts_with(&renamed) && is_since(at)))
}

/// Why a worktree wasn't put back on its run's branch.
enum Unreclaimed {
    OffBranch(OffBranch),
    /// git failed, with what it said.
    Git(String),
}

impl From<String> for Unreclaimed {
    fn from(error: String) -> Unreclaimed {
        Unreclaimed::Git(error)
    }
}

/// After a run failed or was cancelled: removes its worktree and branch if the
/// run left nothing in them, so an abandoned run doesn't litter the repo. A
/// worktree an earlier run made is that run's to remove.
fn tidy(worktree: &Worktree) -> WorktreeState {
    if worktree.reused {
        return kept(worktree);
    }
    remove_if_clean(worktree, &worktree.base)
}

fn kept(worktree: &Worktree) -> WorktreeState {
    WorktreeState::Kept {
        missing: !worktree.path.exists(),
    }
}

/// Removes the worktree and its branch if it has no changes and both are still
/// at `base`, the commit it started from. A worktree off its branch can be there
/// while the branch has a run's commits.
///
/// Whoever did this before may have been killed once the worktree was gone and
/// before its branch was, so a worktree that isn't there only has its branch
/// left to remove.
pub(crate) fn remove_if_clean(worktree: &Worktree, base: &str) -> WorktreeState {
    let there = worktree.path.exists();
    let path = &worktree.path;
    let unchanged = || Ok::<_, String>(is_worktree(path)? && !has_changes(path)? && !drops_commits(worktree)?);
    let clean = !there || unchanged() == Ok(true);
    let at_base = |dir: &Path, at: &str| git(dir, &["rev-parse", at]).is_ok_and(|commit| commit.trim() == base);
    let moved = !at_base(&worktree.repo, &branch_ref(&worktree.branch)) || (there && !at_base(path, "HEAD"));
    if !clean || moved {
        return kept(worktree);
    }
    let _turn = turn_at(&worktree.repo);
    // One that isn't there may have been moved, so git's record of it stays, and with it the branch.
    let gone = match there {
        true => git(&worktree.repo, &["worktree", "remove", &path.to_string_lossy()]).map(|_| ()),
        false => Ok(()),
    };
    let removed = gone.and_then(|()| git(&worktree.repo, &["branch", "--quiet", "-D", &worktree.branch]));
    match removed {
        Ok(_) => WorktreeState::Removed,
        Err(_) => kept(worktree),
    }
}

/// Whether removing the worktree would drop commits: ones its HEAD has been at,
/// as git's log of that says, and no branch, tag or stash has. An agent can
/// commit on a detached HEAD and then check its branch out again. Asked of the
/// repo, so that what goes with the worktree, such as the refs of a bisect in
/// it, doesn't count. The log starts with the worktree, so one with nothing in
/// it was emptied, or never kept, and doesn't tell.
fn drops_commits(worktree: &Worktree) -> Result<bool, String> {
    let name = worktree.path.file_name().unwrap_or_default().to_string_lossy();
    let been_at = git(
        &worktree.repo,
        &["rev-list", "--walk-reflogs", &format!("worktrees/{name}/HEAD")],
    )?;
    if been_at.is_empty() {
        return Ok(true);
    }
    let mut args = vec!["rev-list", "--max-count=1"];
    args.extend(been_at.lines());
    args.extend(["--not", "--single-worktree", "--all"]);
    Ok(!git(&worktree.repo, &args)?.is_empty())
}

/// Where the commit a brigade worktree started from is kept.
fn base_key(branch: &str) -> String {
    format!("branch.{branch}.brigadeBase")
}

/// For a pruned run's worktree that no remaining run uses: removes it and its
/// branch if it's still clean at the commit it started from, whichever run
/// last worked in it. A worktree whose starting commit isn't known is kept.
pub fn tidy_abandoned(worktree: &Worktree) -> WorktreeState {
    let recorded = git(&worktree.path, &["config", &base_key(&worktree.branch)]).map(|b| b.trim().to_string());
    match recorded {
        Ok(base) => remove_if_clean(worktree, &base),
        Err(_) if !worktree.reused => remove_if_clean(worktree, &worktree.base),
        Err(_) => kept(worktree),
    }
}

/// None for a directory that isn't in a repo.
fn toplevel(dir: &Path) -> Result<Option<PathBuf>, String> {
    let args = ["rev-parse", "--show-toplevel"];
    // git exits with 128 whatever went wrong, so only its message, which it
    // translates, tells no repo from one it can't use.
    let output = output_of(command(dir, &args).env("LC_ALL", "C"))?;
    if String::from_utf8_lossy(&output.stderr).contains("not a git repository (or any") {
        return Ok(None);
    }
    printed(&args, &output).map(|root| Some(PathBuf::from(root.trim())))
}

/// The object `name` stands for, or None when there's no such object.
fn object_at(dir: &Path, name: &str) -> Result<Option<String>, String> {
    let object = ask(dir, &["rev-parse", "--verify", "--quiet", name])?;
    Ok(object.map(|object| object.trim().to_string()))
}

/// The repo a checkout belongs to, which for a worktree is the main checkout
/// rather than the worktree itself.
fn main_checkout(root: &Path) -> Result<PathBuf, String> {
    let common = git(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let common = PathBuf::from(common.trim());
    Ok(match common.file_name() {
        Some(name) if name == ".git" => common.parent().map(Path::to_path_buf).unwrap_or(common),
        _ => common,
    })
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    printed(args, &output_of(&mut command(dir, args))?)
}

/// What git prints for a question it answers with its exit code, or None when
/// its answer is no: it exits with 1 for that, and with another code when it
/// can't tell.
fn ask(dir: &Path, args: &[&str]) -> Result<Option<String>, String> {
    let output = output_of(&mut command(dir, args))?;
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    printed(args, &output).map(Some)
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    without_repo_vars(&mut command).arg("-C").arg(dir).args(args);
    command
}

/// The variables that say which repo git is in and how it reads it, as
/// `git rev-parse --local-env-vars` lists them.
const REPO_VARS: [&str; 13] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// Has the git that `command` is, or runs, find its repo by its directory. git
/// sets these variables for the hooks it runs, so a brigade started from one
/// has them for the hook's repo. git lists the variables its config can come
/// in too, and those stay: they can't name a repo, and may be the user's own,
/// such as a `safe.directory` without which git refuses the repo.
pub fn without_repo_vars(command: &mut Command) -> &mut Command {
    for name in REPO_VARS {
        command.env_remove(name);
    }
    command
}

fn output_of(command: &mut Command) -> Result<Output, String> {
    command.output().map_err(|e| format!("can't run git: {e}"))
}

/// What git printed, or what it said when it failed.
fn printed(args: &[&str], output: &Output) -> Result<String, String> {
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let args = match args {
        ["-c", _, args @ ..] => args,
        args => args,
    };
    // The subcommand only: a commit's arguments carry its whole message.
    let command: Vec<&str> = args
        .iter()
        .copied()
        .take_while(|a| !a.starts_with('-'))
        .take(2)
        .collect();
    let said = String::from_utf8_lossy(&output.stderr);
    // A hook that fails can leave git with nothing to say.
    let why = match (said.trim(), output.status.code()) {
        ("", Some(code)) => format!("it exited with code {code}"),
        ("", None) => "it was killed".to_string(),
        (said, _) => said.to_string(),
    };
    Err(format!("git {} failed: {why}", command.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::git as run_git;
    use crate::json;
    use crate::settings::Probes;
    use crate::stored_fixtures;
    use crate::time::SystemClock;
    use brigade_domain::vars::Env;
    use std::sync::Arc;

    const BRANCH: &str = "brigade/sol-0a1b2c";

    /// A worktree on a run's branch, in a repo with one commit.
    fn on_a_runs_branch(dir: &Path) -> Worktree {
        let (repo, path) = (dir.join("repo"), dir.join("worktree"));
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "start"]);
        run_git(&repo, &["worktree", "add", "-q", "-b", BRANCH, path.to_str().unwrap()]);
        let base = run_git(&repo, &["rev-parse", "HEAD"]);
        Worktree {
            path,
            branch: BRANCH.into(),
            base: base.clone(),
            left_out_uncommitted: false,
            reused: false,
            off_branch: false,
            started_on: None,
            checkout: repo.clone(),
            repo,
            checkout_head: Some(base),
            checkout_branch: None,
        }
    }

    #[test]
    fn work_left_in_an_unfinished_rebase_is_committed_on_the_runs_branch() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = on_a_runs_branch(dir.path());
        let git = |args: &[&str]| run_git(&worktree.path, args);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["-c", "sequence.editor=echo break >", "rebase", "-q", "-i", "HEAD"]);
        git(&["commit", "-q", "--allow-empty", "-m", "the agent's"]);
        let agents = git(&["rev-parse", "HEAD"]);
        crate::lock::write_atomic(&worktree.path.join("left"), b"uncommitted").unwrap();

        let message = "the run's".into();
        let report = finish(&worktree, Finish::Commit { message }, None);

        assert!(
            matches!(report.worktree, WorktreeState::Committed { .. }),
            "{:?}",
            report.worktree
        );
        assert_eq!(git(&["branch", "--show-current"]), BRANCH);
        assert_eq!(git(&["rev-parse", "HEAD~1"]), agents);
        assert_eq!(git(&["show", "HEAD:left"]), "uncommitted");
    }

    #[test]
    fn a_detached_head_with_commits_off_the_runs_branch_is_left_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = on_a_runs_branch(dir.path());
        let git = |args: &[&str]| run_git(&worktree.path, args);
        git(&["commit", "-q", "--allow-empty", "-m", "the run's own"]);
        git(&["checkout", "-q", "--detach", "HEAD~1"]);
        git(&["commit", "-q", "--allow-empty", "-m", "detached"]);
        let detached = git(&["rev-parse", "HEAD"]);
        let short = short_sha(&detached).to_string();
        assert!(matches!(
            reclaim_branch(&worktree, None),
            Err(Unreclaimed::OffBranch(OffBranch {
                commit,
                on_branch: None,
                reason: OffBranchReason::DetachedCommits,
            })) if commit == short
        ));
        assert_eq!(
            git(&["rev-parse", "HEAD"]),
            detached,
            "checking out the run's branch would lose it"
        );
    }

    #[test]
    fn every_variable_git_knows_a_repo_by_is_kept_from_it() {
        let listed = Command::new("git")
            .args(["rev-parse", "--local-env-vars"])
            .output()
            .unwrap();
        let config = ["GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS"];
        let missed: Vec<String> = String::from_utf8(listed.stdout)
            .unwrap()
            .lines()
            .filter(|name| !REPO_VARS.contains(name) && !config.contains(name))
            .map(String::from)
            .collect();
        assert_eq!(missed, Vec::<String>::new());
    }

    /// The repo a hook starts brigade in reaches it only as variables, so this
    /// runs another of these tests as its own process.
    #[test]
    fn these_tests_leave_the_repo_a_git_hook_runs_them_from_alone() {
        let dir = tempfile::tempdir().unwrap();
        let hooked = on_a_runs_branch(dir.path()).repo;
        let state = || {
            [
                &["for-each-ref"][..],
                &["config", "--local", "--list"],
                &["status", "--short"],
            ]
            .map(|args| run_git(&hooked, args))
        };
        let before = state();
        let tests = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worktree::tests::work_left_in_an_unfinished_rebase_is_committed_on_the_runs_branch",
            ])
            .env("GIT_DIR", hooked.join(".git"))
            .env("GIT_INDEX_FILE", hooked.join(".git/index"))
            .output()
            .unwrap();
        assert_eq!(state(), before, "the hook's repo changed");
        let said = String::from_utf8_lossy(&tests.stdout);
        assert!(said.contains("1 passed"), "{said}");
    }

    /// A worktree a run made, in a repo of its own.
    fn made(home: &Path) -> (Settings, Worktree) {
        let env = Env::from_pairs([("HOME", home.to_str().unwrap())]);
        let settings = Settings::new(env, Probes::default(), Arc::new(SystemClock)).unwrap();
        let repo = home.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "start"]);
        let id = RunId::parse("sol-0a1b2c").unwrap();
        let (worktree, _) = create(&settings, &repo, &id).unwrap();
        run_git(&worktree.path, &["commit", "-q", "--allow-empty", "-m", "the run's"]);
        (settings, worktree)
    }

    #[test]
    fn a_worktree_whose_branch_is_gone_is_still_the_runs_and_starts_from_its_head() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, worktree) = made(dir.path());
        let git = |args: &[&str]| run_git(&worktree.path, args);
        let head = git(&["rev-parse", "HEAD"]);
        let started = || existing(&settings, &worktree.path).unwrap().unwrap();

        git(&["branch", "-m", "feature"]);
        let renamed = started();
        assert_eq!((&renamed.branch, &renamed.base), (&worktree.branch, &head));
        assert_eq!(
            (renamed.off_branch, renamed.started_on.as_deref()),
            (true, Some("feature"))
        );

        git(&["checkout", "-q", "--detach"]);
        let detached = started();
        assert_eq!((&detached.branch, &detached.base), (&worktree.branch, &head));
        assert_eq!((detached.off_branch, detached.started_on), (true, None));
    }

    #[test]
    fn a_worktree_git_cant_read_is_an_error_and_not_a_directory_like_any_other() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, worktree) = made(dir.path());
        let beside = settings.worktrees_dir().join("notes");
        std::fs::create_dir_all(&beside).unwrap();
        assert!(matches!(existing(&settings, &beside), Ok(None)));

        std::fs::rename(&worktree.repo, dir.path().join("moved")).unwrap();
        assert!(existing(&settings, &worktree.path).is_err());
        assert!(matches!(branchable(&worktree.path), Err(CantBranch::Git(_))));
    }

    #[test]
    fn a_worktree_can_be_continued_in_while_its_checkout_is_on_a_branch_with_no_commit() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, worktree) = made(dir.path());
        run_git(&worktree.repo, &["checkout", "-q", "--orphan", "pages"]);
        let again = existing(&settings, &worktree.path).unwrap().unwrap();
        assert_eq!(again.checkout_branch.as_deref(), Some("pages"));
        assert_eq!(checkout_change(&again), None);
    }

    #[test]
    fn a_commit_subject_is_the_tasks_first_line_of_words_cut_at_a_word() {
        assert_eq!(subject("\n\n  Fix the parser\nmore"), "Fix the parser");
        assert_eq!(subject("```\nfn main() {}\n```"), "fn main() {}");
        assert_eq!(subject("```diff\n- old\n+ new\n```\napply this"), "apply this");
        assert_eq!(
            subject("  ~~~rust\n  fn main() {}\n  ~~~\nAdd a main function"),
            "Add a main function"
        );
        assert_eq!(subject("~~~\ncode only\n~~~"), "code only");
        assert_eq!(subject("~~~md\n```\ninside\n~~~\nProse after"), "Prose after");
        assert_eq!(subject("````\n```\nnested\n````\nAfter"), "After");
        let words = format!("{} yyyy zzzz more", "x".repeat(66));
        assert_eq!(subject(&words), format!("{} yyyy…", "x".repeat(66)));
        let split = format!("{} yyyyyy zzzz", "x".repeat(66));
        assert_eq!(subject(&split), format!("{}…", "x".repeat(66)));
        assert_eq!(subject(&"x".repeat(100)), format!("{}…", "x".repeat(71)));
        assert_eq!(subject(&"x".repeat(72)), "x".repeat(72));
    }

    #[test]
    fn stored_worktree_reports_are_kept_byte_for_byte() {
        stored_fixtures::assert_kept("worktree", |kept| {
            let report: WorktreeReport = serde_json::from_slice(kept).unwrap();
            json::pretty(&report).into_bytes()
        });
    }
}
