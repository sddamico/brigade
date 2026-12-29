//! `--worktree` runs, branch recovery, follow-ups and worktree pruning.

use super::*;

#[test]
fn a_write_run_in_a_worktree_commits_its_changes_on_its_branch() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = sandbox
        .command(&["run", "helium", "--write", "--worktree", "--json", "build", "it"])
        .current_dir(work.join("pkg"))
        .env(FAKE_WRITE, "made.txt")
        .output()
        .unwrap();
    let started = run_from_json(&started);
    let StartedWorktree { path: worktree, branch } = started.worktree.unwrap();
    let output = sandbox.brigade(&["wait", &started.id]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);

    // It ran in the same subdirectory of the worktree that it was started from.
    let cwd = PathBuf::from(sandbox.call("agy", "cwd").trim());
    assert_eq!(cwd, worktree.join("pkg"));
    assert!(worktree.starts_with(sandbox.root().join("state/brigade/worktrees/work")));

    assert_eq!(branch, format!("brigade/{}", started.id));
    assert_eq!(sandbox.git_in(&worktree, &["branch", "--show-current"]).trim(), branch);
    assert!(
        out.contains(&format!("on branch {branch}, in worktree {}", worktree.display())),
        "{out}"
    );
    assert!(out.contains("[brigade] its changes are committed as "), "{out}");
    assert_eq!(
        sandbox
            .git_in(&work, &["log", "--format=%s%n%b", &format!("main..{branch}")])
            .trim(),
        format!("build it\nbrigade run {}: helium on the agy account", started.id)
    );
    assert!(sandbox.git_in(&worktree, &["status", "--porcelain"]).is_empty());
    assert!(!work.join("pkg/made.txt").exists(), "the main checkout was changed");
    assert!(!sandbox.args("agy").contains(&"--settings".to_string()));

    // A follow-up in the worktree still names it.
    let resume_line = out
        .lines()
        .find(|l| l.starts_with("[brigade] continue it with: "))
        .unwrap();
    let mut words: Vec<String> = resume_line
        .trim_start_matches("[brigade] continue it with: brigade ")
        .split(' ')
        .map(String::from)
        .collect();
    words.push("more".into());
    let args: Vec<&str> = words.iter().map(String::as_str).collect();
    let followup = sandbox.command(&args).env(FAKE_WRITE, "more.txt").output().unwrap();
    assert!(followup.status.success(), "{}", stderr(&followup));
    assert!(
        stdout(&followup).contains(&format!("on branch {branch}, in worktree {}", worktree.display())),
        "{}",
        stdout(&followup)
    );
}

#[test]
fn a_worktree_needs_a_write_run_and_a_commit_to_start_from() {
    let sandbox = Sandbox::new();
    let read_only = sandbox.brigade(&["run", "neon", "--worktree", "look"]);
    assert_eq!(read_only.status.code(), Some(1));
    assert!(
        stderr(&read_only).contains("brigade: --worktree needs --write"),
        "{}",
        stderr(&read_only)
    );

    sandbox.git_in(&sandbox.work(), &["init", "-q", "-b", "main"]);
    let empty = sandbox.brigade(&["run", "neon", "--write", "--worktree", "go"]);
    assert!(
        stderr(&empty).contains("--worktree needs a commit to branch from"),
        "{}",
        stderr(&empty)
    );
    let runs = sandbox.root().join("state/brigade/runs");
    assert_eq!(
        fs::read_dir(&runs).map(|d| d.count()).unwrap_or(0),
        0,
        "a refused run left a run dir"
    );
}

#[test]
fn a_failed_worktree_run_cleans_up_only_when_it_changed_nothing() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let failed = sandbox
        .command(&["run", "sol", "--write", "--worktree", "go"])
        .env(FAKE_FAIL, "boom")
        .output()
        .unwrap();
    assert!(
        stderr(&failed).contains("it left no changes, so its worktree and branch brigade/sol-"),
        "{}",
        stderr(&failed)
    );
    assert!(
        !sandbox
            .git_in(&work, &["branch", "--list", "brigade/*"])
            .contains("brigade/")
    );

    let messy = sandbox
        .command(&["run", "sol", "--write", "--worktree", "go"])
        .env(FAKE_FAIL, "boom")
        .env(FAKE_WRITE, "half.txt")
        .output()
        .unwrap();
    assert!(stderr(&messy).contains("is still there"), "{}", stderr(&messy));
    assert!(
        sandbox
            .git_in(&work, &["branch", "--list", "brigade/*"])
            .contains("brigade/sol-")
    );
}

/// A `codex` that does `work`, a shell script, in its worktree before it goes on
/// as the fake does.
fn codex_that(sandbox: &Sandbox, work: &str) {
    let fakes = sandbox.root().join("fakes");
    if !fakes.exists() {
        fs::create_dir_all(&fakes).unwrap();
        fs::rename(sandbox.root().join("bin/codex"), fakes.join("codex")).unwrap();
    }
    sandbox.stand_in("codex", &format!("{work}\nexec \"$HOME/fakes/codex\" \"$@\"\n"));
}

/// The home directory is a repo too, as some people keep theirs, and has
/// brigade's worktrees in it.
#[test]
fn nothing_is_committed_in_another_repo_a_worktree_was_made_to_lead_to() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let home = sandbox.root();
    let other = home.join("other");
    let users = home.join("users");
    fs::create_dir_all(&other).unwrap();
    for repo in [home, &other] {
        sandbox.git_in(repo, &["init", "-q", "-b", "mine"]);
        sandbox.git_in(repo, &["commit", "-q", "--allow-empty", "-m", "start"]);
    }
    sandbox.git(&["worktree", "add", "-q", "-b", "users", users.to_str().unwrap()]);
    for repo in [&work, &other, &users] {
        fs::write(repo.join("staged.txt"), "the user's\n").unwrap();
        sandbox.git_in(repo, &["add", "staged.txt"]);
    }
    let as_it_was = |repo: &Path| {
        let ask = |args: &[&str]| sandbox.git_in(repo, args);
        let not_brigades = [
            "for-each-ref",
            "--exclude=refs/heads/brigade",
            "--format=%(refname) %(objectname)",
        ];
        [
            ask(&["symbolic-ref", "HEAD"]),
            ask(&not_brigades),
            ask(&["diff", "--cached", "--stat"]),
        ]
    };
    let repos = [home, &work, &other, &users];
    let before = repos.map(as_it_was);

    let cut_off = "because its .git no longer leads to the run's repo";
    for (work, expected) in [
        ("rm .git", cut_off),
        ("rm .git; exit 1", "is still there"),
        ("rm .git; git init -q", cut_off),
        ("rm .git; git init -q; git commit -q --allow-empty -m own", cut_off),
        (
            "rm .git; git clone -q \"$HOME/work\" ../clone; mv ../clone/.git .git",
            cut_off,
        ),
        ("echo \"gitdir: $HOME/other/.git\" > .git", cut_off),
        ("rm .git; ln -s \"$HOME/other/.git\" .git", cut_off),
        ("rm .git; ln -s \"$HOME/users/.git\" .git", cut_off),
        (
            "git checkout -q -b brigade/own; ln -f \"$HOME/users/.git\" .git",
            cut_off,
        ),
        (
            "rm .git; git -C \"$HOME/work\" worktree prune; cp \"$HOME/users/.git\" .git",
            cut_off,
        ),
        (
            "rm .git; git -C \"$HOME/work\" worktree prune; echo \"gitdir: $HOME/work/.git\" > .git",
            cut_off,
        ),
        (
            "git config extensions.worktreeConfig true; git config --worktree core.worktree \"$HOME/other\"",
            cut_off,
        ),
    ] {
        codex_that(&sandbox, &format!("echo new > new.txt; {work}"));
        let output = sandbox.brigade(&["run", "sol", "--write", "--worktree", "go"]);
        let said = stdout(&output) + &stderr(&output);
        assert!(said.contains(expected), "{work}: {said}");
        assert_eq!(repos.map(as_it_was), before, "{work}");

        let worktree = PathBuf::from(sandbox.call("codex", "cwd").trim());
        codex_that(&sandbox, "echo more > more.txt");
        let again = sandbox.brigade(&["run", "sol", "--write", "--cwd", worktree.to_str().unwrap(), "more"]);
        assert!(again.status.success(), "{work}: {}", stderr(&again));
        assert!(
            worktree.join("new.txt").exists() && worktree.join("more.txt").exists(),
            "{work}"
        );
        assert_eq!(repos.map(as_it_was), before, "{work}, then a follow-up");
    }
}

#[test]
fn commits_an_agent_left_on_no_branch_are_kept() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let lost = "git commit -q --allow-empty -m lost";
    let detached = &format!("git checkout -q --detach; {lost}");
    let elsewhere = "mine=$PWD; cd /; rm -rf \"$mine\"";
    for (logs, agent) in [
        ("true", format!("{detached}; git checkout -q -")),
        ("true", format!("{detached}; git checkout -q -; exit 1")),
        ("true", format!("{lost}; git reset -q --hard HEAD~; exit 1")),
        ("false", format!("{lost}; git reset -q --hard HEAD~; exit 1")),
        (
            "true",
            format!("{lost}; git update-ref refs/bisect/bad HEAD; git reset -q --hard HEAD~; exit 1"),
        ),
        ("true", format!("{detached}; {elsewhere}; exit 1")),
        ("true", format!("{detached}; git checkout -q -; {elsewhere}; exit 1")),
    ] {
        sandbox.git(&["config", "core.logAllRefUpdates", logs]);
        codex_that(&sandbox, &agent);
        let id = detach(&sandbox, &["sol", "--write", "--worktree", "go"]).id;
        sandbox.brigade(&["wait", &id]);
        pruned_runs(&sandbox);
        let log = ["log", "-g", "--format=%s", &format!("worktrees/{id}/HEAD")];
        assert!(sandbox.git(&log).contains("lost"), "{logs}, {agent}");
    }
    // One whose agent put its commit on a branch has nothing to lose.
    codex_that(
        &sandbox,
        &format!("{detached}; git checkout -q -; git branch kept HEAD@{{1}}; exit 1"),
    );
    let failed = sandbox.brigade(&["run", "sol", "--write", "--worktree", "go"]);
    assert!(stderr(&failed).contains("it left no changes"), "{}", stderr(&failed));
    assert_eq!(sandbox.git_in(&work, &["log", "-1", "--format=%s", "kept"]), "lost\n");
}

#[test]
fn new_files_are_kept_and_committed_where_git_is_set_to_hide_them() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    sandbox.git_in(&work, &["config", "status.showUntrackedFiles", "no"]);
    let run = |fails: bool| {
        let mut command = sandbox.command(&["run", "sol", "--write", "--worktree", "go"]);
        command.env(FAKE_WRITE, "made.txt");
        if fails {
            command.env(FAKE_FAIL, "boom");
        }
        command.output().unwrap()
    };
    let failed = run(true);
    assert!(stderr(&failed).contains("is still there"), "{}", stderr(&failed));
    let done = run(false);
    assert!(
        stdout(&done).contains("[brigade] its changes are committed as "),
        "{}",
        stdout(&done)
    );
}

#[test]
fn a_worktree_run_notes_uncommitted_changes_it_left_out() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    fs::write(work.join("pkg/inner.txt"), "v2 in progress\n").unwrap();
    let output = sandbox.brigade(&["run", "opus", "--write", "--worktree", "go"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("note: the worktree started from HEAD, so uncommitted changes in"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn the_uncommitted_changes_note_names_the_checkout_the_run_branched_from() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let linked = sandbox.root().join("linked");
    sandbox.git_in(
        &work,
        &["worktree", "add", "-q", "-b", "feature", linked.to_str().unwrap()],
    );
    fs::write(linked.join("pkg/inner.txt"), "v2 in progress\n").unwrap();
    let output = sandbox
        .command(&["run", "opus", "--write", "--worktree", "go"])
        .current_dir(&linked)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains(&format!(
            "note: the worktree started from HEAD, so uncommitted changes in {} aren't in it\n",
            linked.display()
        )),
        "{}",
        stdout(&output)
    );
}

#[test]
fn an_agent_that_commits_its_own_work_still_counts_as_changing_something() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["neon", "--write", "--worktree", "go"],
        &[(FAKE_COMMIT, "self.txt")],
    );
    let output = sandbox.brigade(&["wait", &started.id]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("[brigade] its changes are committed as "), "{out}");
    assert!(!out.contains("changed nothing"), "{out}");
    let branch = started.worktree.unwrap().branch;
    assert_eq!(
        sandbox
            .git_in(&work, &["log", "--format=%s", &format!("main..{branch}")])
            .trim(),
        "agent's own commit"
    );
}

#[test]
fn a_worktree_agent_is_told_to_leave_the_checkout_alone_and_caught_when_it_doesnt() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let output = sandbox
        .command(&["run", "sol", "--write", "--worktree", "go"])
        .env(FAKE_ESCAPE, &work)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let brief = sandbox.call("codex", "stdin");
    assert!(
        brief.starts_with("You're working in a git worktree made for this task, at "),
        "{brief}"
    );
    assert!(
        brief.contains(&format!("{} is the user's own checkout", work.display())),
        "{brief}"
    );
    let out = stdout(&output);
    assert!(
        out.contains(&format!(
            "[brigade] warning: the user's checkout {} changed during the run: it's on branch escaped now, not branch main. Unless the user did that, the agent worked there",
            work.display()
        )),
        "{out}"
    );

    let clean = sandbox.brigade(&["run", "sol", "--write", "--worktree", "go"]);
    assert!(!stdout(&clean).contains("warning"), "{}", stdout(&clean));
}

#[test]
fn a_checkout_that_switched_branch_is_reported_with_both_branches() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let output = sandbox
        .command(&["run", "sol", "--write", "--worktree", "--json", "go"])
        .env(FAKE_ESCAPE, &work)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(
        view["checkout_changed"],
        serde_json::json!({ "kind": "branch", "was": "main", "now": "escaped" }),
        "{view}"
    );
}

#[test]
fn work_committed_on_the_agents_own_branch_lands_on_the_runs_branch() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["neon", "--write", "--worktree", "go"],
        &[(FAKE_BRANCH, "own"), (FAKE_COMMIT, "self.txt")],
    );
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    let output = sandbox.brigade(&["wait", &started.id]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(branch.starts_with("brigade/neon-"), "{out}");
    assert_eq!(
        sandbox
            .git_in(&work, &["log", "--format=%s", &format!("main..{branch}")])
            .trim(),
        "agent's own commit"
    );
    assert!(
        out.contains(&format!(
            "[brigade] the agent also made branch own; anything it committed there is on {branch} too, so delete it \
             once {branch} is merged\n"
        )),
        "{out}"
    );
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);
}

#[test]
fn an_agent_that_renames_its_branch_still_leaves_its_work_on_the_runs_branch() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["neon", "--write", "--worktree", "go"],
        &[(FAKE_RENAME_BRANCH, "own"), (FAKE_WRITE, "made.txt")],
    );
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    let output = sandbox.brigade(&["wait", &started.id]);
    let out = stdout(&output);
    assert!(out.contains("[brigade] its changes are committed as "), "{out}");
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);
    assert!(
        sandbox
            .git_in(&work, &["show", "--name-only", "--format=", &branch])
            .contains("made.txt")
    );
    assert!(out.contains("the agent also made branch own"), "{out}");
}

#[test]
fn a_branch_that_was_there_before_the_run_is_not_one_to_delete() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    for (name, does, said) in [
        ("untouched", vec![], "and committed nothing there"),
        (
            "worked-on",
            vec![(FAKE_COMMIT, "self.txt")],
            "anything it committed there is on brigade/",
        ),
    ] {
        sandbox.git_in(&work, &["branch", name]);
        let env = [vec![(FAKE_SWITCH, name)], does].concat();
        let started = detach_with(&sandbox, &["neon", "--write", "--worktree", "go"], &env);
        let out = stdout(&sandbox.brigade(&["wait", &started.id]));
        assert!(
            out.contains(&format!("the agent also switched to branch {name}")),
            "{out}"
        );
        assert!(out.contains(said), "{out}");
        assert!(!out.contains("delete"), "{out}");
    }
}

#[test]
fn a_run_branch_renamed_before_a_follow_up_is_not_one_to_delete() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = detach(&sandbox, &["neon", "--write", "--worktree", "go"]);
    sandbox.brigade(&["wait", &started.id]);
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    sandbox.git_in(&work, &["branch", "-m", &branch, "mine"]);
    let follow_up = |env: &[(&str, &str)]| {
        let args = ["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "more"];
        stdout(&sandbox.command(&args).envs(env.iter().copied()).output().unwrap())
    };
    // Which puts the worktree back on a run's branch.
    follow_up(&[]);
    let out = follow_up(&[(FAKE_SWITCH, "mine")]);
    assert!(out.contains("the agent also switched to branch mine"), "{out}");
}

#[test]
fn a_branch_made_while_the_run_waited_is_not_one_to_delete() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    sandbox.user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\"]\nmax_runs = 1\n");
    let first = detach_with(&sandbox, &["neon", "hold"], &[(FAKE_HOLD, "1")]);
    let waiting = detach_with(
        &sandbox,
        &["neon", "--write", "--worktree", "go"],
        &[(FAKE_SWITCH, "develop")],
    );
    // git's log has whole seconds.
    let started = now();
    assert!(eventually(|| now() > started.saturating_add(1)));
    sandbox.git_in(&work, &["branch", "develop"]);
    sandbox.release("agy");
    sandbox.brigade(&["wait", &first.id]);
    let out = stdout(&sandbox.brigade(&["wait", &waiting.id]));
    assert!(out.contains("the agent also switched to branch develop"), "{out}");
}

#[test]
fn a_failed_runs_worktree_that_is_gone_is_not_said_to_be_there() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    for (name, end) in [
        ("deleted", "rm -rf \"$OLDPWD\""),
        ("moved", "mv \"$OLDPWD\" \"$HOME/moved\""),
    ] {
        codex_that(
            &sandbox,
            &format!("git commit -q --allow-empty -m own; cd \"$HOME\"; {end}; exit 1"),
        );
        let started = detach(&sandbox, &["sol", "--write", "--worktree", "go"]);
        let StartedWorktree { branch, path } = started.worktree.unwrap();
        let failed = sandbox.brigade(&["wait", &started.id]);
        assert!(
            stderr(&failed).contains(&format!(
                "[brigade] its worktree {} isn't there any more, and brigade didn't remove it; look for anything it \
                 committed on branch {branch}, or one the agent made\n",
                path.display()
            )),
            "{name}: {}",
            stderr(&failed)
        );
        assert_eq!(
            sandbox.git_in(&work, &["log", "-1", "--format=%s", &branch]).trim(),
            "own"
        );
        let view = json_of(&sandbox.brigade(&["wait", &started.id, "--json"]));
        assert_eq!(
            view["worktree"],
            serde_json::json!({ "state": "kept", "missing": true })
        );
    }
}

/// A worktree run whose agent switched to branch `own` and committed nothing,
/// with its reply.
fn switched_branch_and_committed_nothing(sandbox: &Sandbox) -> (String, StartedWorktree) {
    let started = detach_with(
        sandbox,
        &["neon", "--write", "--worktree", "go"],
        &[(FAKE_BRANCH, "own")],
    );
    let output = sandbox.brigade(&["wait", &started.id]);
    assert!(output.status.success(), "{}", stderr(&output));
    (stdout(&output), started.worktree.unwrap())
}

#[test]
fn an_agent_that_switches_branch_and_commits_nothing_is_put_back_on_the_runs_branch() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let (out, StartedWorktree { branch, path }) = switched_branch_and_committed_nothing(&sandbox);
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);
    assert!(
        out.contains(&format!(
            "[brigade] it changed nothing; its worktree {} is on branch {branch}\n\
             [brigade] the agent also made branch own, with nothing committed on it; delete it if it isn't needed\n",
            path.display()
        )),
        "{out}"
    );
}

#[test]
fn a_follow_up_after_a_branch_switch_commits_on_the_runs_branch() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let (_, StartedWorktree { branch, path }) = switched_branch_and_committed_nothing(&sandbox);
    let follow_up = sandbox
        .command(&["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "more"])
        .env(FAKE_WRITE, "more.txt")
        .output()
        .unwrap();
    assert!(follow_up.status.success(), "{}", stderr(&follow_up));
    assert!(
        stdout(&follow_up).contains(&format!("on branch {branch}, in worktree {}", path.display())),
        "{}",
        stdout(&follow_up)
    );
    assert_eq!(
        sandbox
            .git_in(&work, &["log", "--format=%s", &format!("main..{branch}")])
            .trim(),
        "more"
    );
    assert!(sandbox.git_in(&path, &["status", "--porcelain"]).is_empty());
}

#[test]
fn a_failed_run_that_switched_branch_is_put_back_on_the_runs_branch_with_its_changes() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["neon", "--write", "--worktree", "go"],
        &[(FAKE_BRANCH, "own"), (FAKE_WRITE, "half.txt"), (FAKE_FAIL, "boom")],
    );
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    let failed = sandbox.brigade(&["wait", &started.id]);
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    let err = stderr(&failed);
    assert!(
        err.contains(&format!(
            "[brigade] its worktree {} on branch {branch} is still there\n\
             [brigade] the agent also made branch own; anything it committed there is on {branch} too, so delete it \
             once {branch} is merged\n",
            path.display()
        )),
        "{err}"
    );
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);
    assert!(path.join("half.txt").exists());

    let follow_up = sandbox
        .command(&["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "finish it"])
        .env(FAKE_WRITE, "fix.txt")
        .output()
        .unwrap();
    assert!(follow_up.status.success(), "{}", stderr(&follow_up));
    assert_eq!(
        sandbox
            .git_in(&work, &["log", "--format=%s", &format!("main..{branch}")])
            .trim(),
        "finish it"
    );
    assert!(sandbox.git_in(&path, &["status", "--porcelain"]).is_empty());
}

/// A worktree run whose agent commits on the run's branch and then switches to
/// a new branch, `leave`, from the commit before, with `more` env on top.
fn left_after_committing(sandbox: &Sandbox, leave: &str, more: &[(&str, &str)]) -> (Output, StartedWorktree) {
    let mut env = vec![(FAKE_COMMIT, "self.txt"), (FAKE_LEAVE, leave)];
    env.extend_from_slice(more);
    let started = detach_with(sandbox, &["sol", "--write", "--worktree", "go"], &env);
    (sandbox.brigade(&["wait", &started.id]), started.worktree.unwrap())
}

#[test]
fn putting_a_worktree_back_on_its_runs_branch_never_drops_the_runs_commits() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let runs_commits = |branch: &str| sandbox.git_in(&work, &["log", "--format=%s", &format!("main..{branch}")]);

    let (done, StartedWorktree { branch, path }) = left_after_committing(&sandbox, "own", &[]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(runs_commits(&branch).trim(), "agent's own commit");
    let commit = sandbox.git_in(&work, &["rev-parse", "--short=7", &branch]);
    assert!(
        stdout(&done).contains(&format!(
            "[brigade] its changes are committed as {} on branch {branch}",
            commit.trim()
        )),
        "{}",
        stdout(&done)
    );
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);

    let (failed, StartedWorktree { branch, path }) = left_after_committing(&sandbox, "own-too", &[(FAKE_FAIL, "boom")]);
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    assert_eq!(runs_commits(&branch).trim(), "agent's own commit");
    assert!(
        stderr(&failed).contains(&format!(
            "[brigade] its worktree {} on branch {branch} is still there",
            path.display()
        )),
        "{}",
        stderr(&failed)
    );
}

#[test]
fn an_agents_branch_that_went_another_way_keeps_its_commits_and_is_named_as_diverged() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let (done, StartedWorktree { branch, path }) =
        left_after_committing(&sandbox, "own", &[(FAKE_OTHER_COMMIT, "other.txt")]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);
    let log = |range: String| sandbox.git_in(&work, &["log", "--format=%s", &range]);
    assert_eq!(log(format!("main..{branch}")).trim(), "agent's own commit");
    assert_eq!(log(format!("{branch}..own")).trim(), "agent's other commit");

    let other = sandbox.git_in(&work, &["rev-parse", "--short=7", "own"]);
    let other = other.trim();
    assert!(
        stdout(&done).contains(&format!(
            "[brigade] the agent also made branch own, which went another way; {branch} doesn't have what it \
             committed there ({other}), so merge or cherry-pick that if it's wanted\n"
        )),
        "{}",
        stdout(&done)
    );
    let id = branch.trim_start_matches("brigade/");
    let view = json_of(&sandbox.brigade(&["wait", id, "--json"]));
    assert_eq!(
        view["worktree"]["agent_branch"],
        serde_json::json!({ "name": "own", "diverged": [other] }),
        "{view}"
    );
}

#[test]
fn work_committed_on_a_detached_head_is_reported_where_it_is_and_not_on_the_runs_branch() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    for (fail, code) in [(None, 0), (Some((FAKE_FAIL, "boom")), 1)] {
        let mut env = vec![
            (FAKE_COMMIT, "self.txt"),
            (FAKE_DETACH, "1"),
            (FAKE_OTHER_COMMIT, "other.txt"),
        ];
        env.extend(fail);
        let started = detach_with(&sandbox, &["sol", "--write", "--worktree", "go"], &env);
        let StartedWorktree { branch, path } = started.worktree.unwrap();
        let output = sandbox.brigade(&["wait", &started.id]);
        assert_eq!(output.status.code(), Some(code), "{}", stderr(&output));
        assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), "");
        let head = sandbox.git_in(&path, &["rev-parse", "--short=7", "HEAD"]);
        let head = head.trim();
        let reply = format!("{}{}", stdout(&output), stderr(&output));
        assert!(
            reply.contains(&format!(
                "[brigade] its changes are committed as {head} in worktree {}, but not on branch {branch}: the agent \
                 committed on a detached HEAD, which checking out {branch} would leave on no branch\n",
                path.display()
            )),
            "{reply}"
        );
        let view = json_of(&sandbox.brigade(&["wait", &started.id, "--json"]));
        assert_eq!(
            view["worktree"],
            serde_json::json!({ "state": "off_branch", "commit": head, "reason": "detached_commits" }),
            "{view}"
        );
    }
}

#[test]
fn work_that_uncommitted_changes_keep_off_the_runs_branch_is_reported_on_the_branch_it_is_on() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let (done, StartedWorktree { branch, path }) = left_after_committing(
        &sandbox,
        "own",
        &[(FAKE_OTHER_COMMIT, "other.txt"), (FAKE_DIRTY, "self.txt")],
    );
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), "own");
    let head = sandbox.git_in(&path, &["rev-parse", "--short=7", "HEAD"]);
    let head = head.trim();
    let out = stdout(&done);
    assert!(
        out.contains(&format!(
            "[brigade] its changes are in worktree {}, at {head} on branch own, but not on branch {branch}: \
             checking out {branch} would overwrite what the agent left uncommitted there\n",
            path.display()
        )),
        "{out}"
    );
    assert!(!out.contains("the agent also made branch own"), "{out}");
    let id = branch.trim_start_matches("brigade/");
    let view = json_of(&sandbox.brigade(&["wait", id, "--json"]));
    assert_eq!(
        view["worktree"],
        serde_json::json!({
            "state": "off_branch",
            "commit": head,
            "on_branch": "own",
            "reason": "uncommitted_in_the_way",
        }),
        "{view}"
    );
}

#[test]
fn a_follow_up_on_a_detached_head_commits_there_and_says_its_not_on_the_runs_branch() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["sol", "--write", "--worktree", "go"],
        &[
            (FAKE_COMMIT, "self.txt"),
            (FAKE_DETACH, "1"),
            (FAKE_OTHER_COMMIT, "other.txt"),
        ],
    );
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    assert!(sandbox.brigade(&["wait", &started.id]).status.success());

    let follow_up = sandbox
        .command(&["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "more"])
        .env(FAKE_WRITE, "more.txt")
        .output()
        .unwrap();
    assert!(follow_up.status.success(), "{}", stderr(&follow_up));
    assert!(sandbox.git_in(&path, &["status", "--porcelain"]).is_empty());
    assert_eq!(
        sandbox.git_in(&path, &["log", "--format=%s", &format!("{branch}..HEAD")]),
        "more\nagent's other commit\n"
    );
    let head = sandbox.git_in(&path, &["rev-parse", "--short=7", "HEAD"]);
    let out = stdout(&follow_up);
    assert!(
        out.contains(&format!(
            "[brigade] its changes are committed as {} in worktree {}, but not on branch {branch}: ",
            head.trim(),
            path.display()
        )),
        "{out}"
    );
}

#[test]
fn a_follow_up_goes_back_on_the_runs_branch_once_nothing_is_in_the_way() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let (done, StartedWorktree { branch, path }) = left_after_committing(
        &sandbox,
        "own",
        &[(FAKE_OTHER_COMMIT, "other.txt"), (FAKE_DIRTY, "self.txt")],
    );
    assert!(done.status.success(), "{}", stderr(&done));
    fs::remove_file(path.join("self.txt")).unwrap();

    let follow_up = sandbox
        .command(&["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "more"])
        .env(FAKE_WRITE, "more.txt")
        .output()
        .unwrap();
    assert!(follow_up.status.success(), "{}", stderr(&follow_up));
    assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), branch);
    assert_eq!(
        sandbox.git_in(&work, &["log", "--format=%s", &format!("main..{branch}")]),
        "more\nagent's own commit\n"
    );
}

#[test]
fn a_follow_up_whose_runs_branch_is_gone_makes_it_again_and_commits_there() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let renamed: &[&[&str]] = &[&["branch", "-m", "feature"]];
    let deleted: &[&[&str]] = &[
        &["checkout", "-q", "-b", "feature"],
        &["checkout", "-q", "--detach"],
        &["branch", "-q", "-D"],
    ];
    for (user_does, on_branch) in [(renamed, "feature"), (deleted, "")] {
        let first = sandbox
            .command(&["run", "neon", "--write", "--worktree", "--json", "build"])
            .env(FAKE_WRITE, "one.txt")
            .output()
            .unwrap();
        let StartedWorktree { branch, path } = run_from_json(&first).worktree.unwrap();
        for args in user_does {
            let mut args = args.to_vec();
            if args.contains(&"-D") {
                args.push(&branch);
            }
            sandbox.git_in(&path, &args);
        }
        assert_eq!(sandbox.git_in(&path, &["branch", "--show-current"]).trim(), on_branch);

        let follow_up = sandbox
            .command(&["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "more"])
            .env(FAKE_WRITE, "two.txt")
            .output()
            .unwrap();
        assert!(follow_up.status.success(), "{}", stderr(&follow_up));
        let log = |range: String| sandbox.git_in(&work, &["log", "--format=%s", &range]);
        let commit = sandbox.git_in(&path, &["rev-parse", "--short=7", "HEAD"]);
        let out = stdout(&follow_up);
        assert!(
            out.contains(&format!(
                "[brigade] its changes are committed as {} on branch {branch}, in worktree {}\n",
                commit.trim(),
                path.display()
            )),
            "{out}"
        );
        assert_eq!(log(format!("main..{branch}")), "more\nbuild\n");
        assert_eq!(log("main..feature".into()), "build\n", "the user's branch moved");
        assert!(!out.contains("feature"), "it isn't the agent's to report: {out}");
        sandbox.git_in(&work, &["branch", "-q", "-D", "feature"]);
    }
}

#[test]
fn a_worktree_run_without_git_says_git_cant_run() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let output = sandbox
        .command(&["run", "sol", "--write", "--worktree", "go"])
        .env("PATH", sandbox.root().join("bin"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains("can't run git") && !err.contains("isn't in one"), "{err}");
}

#[test]
fn pruning_keeps_a_branch_with_commits_when_its_worktree_was_left_off_it() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    // Detached at the commit the run started from, with its commit on the branch.
    let started = detach_with(
        &sandbox,
        &["sol", "--write", "--worktree", "go"],
        &[(FAKE_COMMIT, "self.txt"), (FAKE_DETACH, "1"), (FAKE_DIRTY, "self.txt")],
    );
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    assert!(sandbox.brigade(&["wait", &started.id]).status.success());
    fs::remove_file(path.join("self.txt")).unwrap();
    age_run(&sandbox, &started.id, 8);
    sandbox.brigade(&["runs", "--prune"]);
    assert_eq!(
        sandbox.git_in(&work, &["log", "--format=%s", &format!("main..{branch}")]),
        "agent's own commit\n"
    );
}

#[test]
fn a_follow_up_that_changes_nothing_in_a_reused_worktree_reports_no_commit() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let first = sandbox
        .command(&["run", "neon", "--write", "--worktree", "--json", "build"])
        .env(FAKE_WRITE, "made.txt")
        .output()
        .unwrap();
    let path = run_from_json(&first).worktree.unwrap().path;
    let follow_up = sandbox.brigade(&["run", "neon", "--write", "--cwd", path.to_str().unwrap(), "look"]);
    assert!(follow_up.status.success(), "{}", stderr(&follow_up));
    let out = stdout(&follow_up);
    assert!(out.contains("[brigade] it changed nothing; its worktree "), "{out}");
    assert!(!out.contains("committed as"), "{out}");
}

#[test]
fn a_worktree_run_from_a_subdirectory_runs_in_that_subdirectory_with_no_trailing_slash() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let output = sandbox
        .command(&["run", "helium", "--write", "--worktree", "go"])
        .current_dir(work.join("pkg"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    let cwd = sandbox.call("agy", "cwd");
    let cwd = cwd.trim();
    assert!(cwd.ends_with("/pkg"), "{cwd}");
    assert!(out.contains(&format!(" --cwd {cwd} --write")), "{out}");
}

#[test]
fn a_read_only_run_inside_a_worktree_leaves_its_changes_uncommitted() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let first = sandbox
        .command(&["run", "helium", "--write", "--worktree", "start"])
        .env(FAKE_WRITE, "made.txt")
        .output()
        .unwrap();
    assert!(first.status.success(), "{}", stderr(&first));
    let worktree = PathBuf::from(sandbox.call("agy", "cwd").trim());
    let head = sandbox.git_in(&worktree, &["rev-parse", "HEAD"]);
    fs::write(worktree.join("draft.txt"), "in progress\n").unwrap();

    let review = sandbox
        .command(&["run", "helium", "review", "it"])
        .current_dir(&worktree)
        .output()
        .unwrap();
    assert!(review.status.success(), "{}", stderr(&review));
    assert_eq!(sandbox.git_in(&worktree, &["rev-parse", "HEAD"]), head);
    assert!(
        sandbox
            .git_in(&worktree, &["status", "--porcelain"])
            .contains("draft.txt")
    );
}

#[test]
fn a_failed_worktree_leaves_no_branch_behind() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let parent = sandbox.root().join("state/brigade/worktrees/work");
    fs::create_dir_all(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
    let output = sandbox.brigade(&["run", "helium", "--write", "--worktree", "build"]);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!output.status.success());
    assert_eq!(sandbox.git_in(&work, &["branch", "--list", "brigade/*"]), "");

    // git has made the worktree by the time it runs this.
    let hook = work.join(".git/hooks/post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    sandbox.stand_in("failing-hook", "exit 1\n");
    std::os::unix::fs::symlink(sandbox.root().join("bin/failing-hook"), &hook).unwrap();
    let output = sandbox.brigade(&["run", "helium", "--write", "--worktree", "build"]);
    assert!(
        stderr(&output).contains("git worktree add failed: it exited with code 1\n"),
        "{}",
        stderr(&output)
    );
    assert_eq!(sandbox.git_in(&work, &["branch", "--list", "brigade/*"]), "");
    assert_eq!(sandbox.git_in(&work, &["worktree", "list"]).lines().count(), 1);
}

#[test]
fn a_worktree_whose_directory_moved_is_still_the_runs() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    codex_that(&sandbox, "echo new > new.txt; exit 1");
    let id = detach(&sandbox, &["sol", "--write", "--worktree", "go"]).id;
    sandbox.brigade(&["wait", &id]);
    let worktrees = sandbox.root().join("state/brigade/worktrees");
    fs::rename(worktrees.join("work"), worktrees.join("renamed")).unwrap();
    let moved = worktrees.join("renamed").join(&id);

    pruned_runs(&sandbox);
    assert_eq!(
        sandbox
            .git_in(&work, &["branch", "--list", "brigade/*"])
            .lines()
            .count(),
        1
    );
    codex_that(&sandbox, "");
    let again = sandbox.brigade(&["run", "sol", "--write", "--cwd", moved.to_str().unwrap(), "more"]);
    assert!(
        stdout(&again).contains("its changes are committed as"),
        "{}",
        stdout(&again)
    );
    assert_eq!(
        sandbox.git_in(&work, &["show", &format!("brigade/{id}:new.txt")]),
        "new\n"
    );
}

#[test]
fn pruning_a_run_removes_the_worktree_it_left_unchanged() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let unchanged = sandbox.brigade(&["run", "helium", "--write", "--worktree", "look"]);
    assert!(unchanged.status.success(), "{}", stderr(&unchanged));
    let changed = sandbox
        .command(&["run", "helium", "--write", "--worktree", "--json", "build"])
        .env(FAKE_WRITE, "made.txt")
        .output()
        .unwrap();
    let branch = run_from_json(&changed).worktree.unwrap().branch;
    assert_eq!(
        sandbox
            .git_in(&work, &["branch", "--list", "brigade/*"])
            .lines()
            .count(),
        2
    );

    assert_eq!(pruned_runs(&sandbox), 2);
    let left = sandbox.git_in(&work, &["branch", "--list", "brigade/*"]);
    assert_eq!(left.lines().count(), 1, "{left}");
    assert_eq!(
        sandbox
            .git_in(&work, &["log", "--format=%s", &format!("main..{branch}")])
            .trim(),
        "build"
    );
}

/// A finished worktree run that changed nothing, and its worktree.
fn unchanged_worktree_run(sandbox: &Sandbox) -> (String, PathBuf) {
    let output = sandbox.brigade(&["run", "helium", "--write", "--worktree", "--json", "look"]);
    let run = run_from_json(&output);
    let path = run.worktree.unwrap().path;
    assert!(path.is_dir());
    (run.id, path)
}

#[test]
fn pruning_keeps_a_worktree_a_running_run_uses() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let (_, worktree) = unchanged_worktree_run(&sandbox);
    let id = detach_with(
        &sandbox,
        &["helium", "--write", "--cwd", worktree.to_str().unwrap(), "more"],
        &[(FAKE_SLEEP, LONG_SLEEP)],
    )
    .id;
    assert!(
        eventually(|| run_state(&sandbox, &id) == "running"),
        "the follow-up run never started"
    );

    sandbox.brigade(&["runs", "--prune"]);
    assert!(worktree.is_dir(), "prune removed a worktree a running run is in");
    sandbox.brigade(&["cancel", &id]);
}

#[test]
fn continuing_a_run_past_its_week_keeps_the_worktree_it_runs_in() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let (id, worktree) = unchanged_worktree_run(&sandbox);
    age_run(&sandbox, &id, 8);

    let output = sandbox.brigade(&["run", "helium", "--write", "--cwd", worktree.to_str().unwrap(), "more"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(worktree.is_dir());
    assert!(
        !sandbox.root().join("state/brigade/runs").join(&id).exists(),
        "the old run is pruned"
    );
}

#[test]
fn a_worktree_left_unchanged_by_a_run_and_its_follow_up_goes_with_the_last_of_them() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let (id, worktree) = unchanged_worktree_run(&sandbox);
    let follow_up = sandbox.brigade(&["run", "helium", "--write", "--cwd", worktree.to_str().unwrap(), "more"]);
    assert!(follow_up.status.success(), "{}", stderr(&follow_up));
    age_run(&sandbox, &id, 8);
    sandbox.brigade(&["run", "opus", "unrelated"]);
    assert!(worktree.is_dir(), "the follow-up still uses it");

    sandbox.brigade(&["runs", "--prune"]);
    assert!(!worktree.exists());
    assert_eq!(sandbox.git_in(&work, &["branch", "--list", "brigade/*"]), "");
}

#[test]
fn pruning_keeps_a_worktree_whose_first_run_committed() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let first = sandbox
        .command(&["run", "helium", "--write", "--worktree", "--json", "build"])
        .env(FAKE_WRITE, "made.txt")
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    let worktree = PathBuf::from(value["run"]["worktree"]["path"].as_str().unwrap());
    sandbox.brigade(&["run", "helium", "--write", "--cwd", worktree.to_str().unwrap(), "look"]);
    sandbox.brigade(&["runs", "--prune"]);
    assert!(worktree.join("made.txt").exists(), "pruning deleted committed work");
}

#[test]
fn a_symlinked_state_dir_still_knows_its_worktrees() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let real = sandbox.root().join("state");
    fs::create_dir_all(&real).unwrap();
    let link = sandbox.root().join("state-link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let first = sandbox
        .command(&["run", "helium", "--write", "--worktree", "--json", "start"])
        .env("XDG_STATE_HOME", &link)
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    let branch = value["run"]["worktree"]["branch"].as_str().unwrap().to_string();
    let via_link = link
        .join("brigade/worktrees/work")
        .join(branch.trim_start_matches("brigade/"));

    let edit = sandbox
        .command(&["run", "helium", "--write", "--cwd", via_link.to_str().unwrap(), "edit"])
        .env("XDG_STATE_HOME", &link)
        .env(FAKE_WRITE, "edit.txt")
        .output()
        .unwrap();
    assert!(
        stdout(&edit).contains("its changes are committed as "),
        "{}",
        stdout(&edit)
    );
    assert_eq!(
        sandbox.git_in(&work, &["log", "--format=%s", "-1", &branch]).trim(),
        "edit"
    );
}

#[test]
fn a_follow_up_in_an_off_branch_worktree_is_told_so() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let (_, StartedWorktree { path, .. }) = left_after_committing(
        &sandbox,
        "own",
        &[(FAKE_OTHER_COMMIT, "other.txt"), (FAKE_DIRTY, "self.txt")],
    );
    sandbox.brigade(&["run", "opus", "--write", "--cwd", path.to_str().unwrap(), "more"]);
    let prompt = sandbox.call("claude", "stdin");
    assert!(prompt.contains("but not checked out on its branch"), "{prompt}");
}

#[test]
fn a_worktree_whose_start_isnt_known_keeps_its_commits() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["sol", "--write", "--worktree", "go"],
        &[(FAKE_COMMIT, "self.txt")],
    );
    let StartedWorktree { branch, path } = started.worktree.unwrap();
    assert!(sandbox.brigade(&["wait", &started.id]).status.success());
    sandbox.brigade(&["run", "opus", "--write", "--cwd", path.to_str().unwrap(), "look"]);
    sandbox.git_in(&work, &["config", "--unset", &format!("branch.{branch}.brigadeBase")]);
    age_run(&sandbox, &started.id, 8);
    sandbox.brigade(&["run", "opus", "unrelated"]);
    sandbox.brigade(&["runs", "--prune"]);
    assert_eq!(
        sandbox.git_in(&work, &["log", "--format=%s", &format!("main..{branch}")]),
        "agent's own commit\n"
    );
}

#[test]
fn runs_started_at_once_make_their_worktrees_one_at_a_time() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let hook = work.join(".git/hooks/post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    // git runs this partway through making a worktree.
    sandbox.stand_in(
        "slow-hook",
        "mkdir \"$HOME/making\" || exit 1\nsleep 0.2\nrmdir \"$HOME/making\"\n",
    );
    std::os::unix::fs::symlink(sandbox.root().join("bin/slow-hook"), &hook).unwrap();

    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| detach(&sandbox, &["sol", "--write", "--worktree", "go"]));
        }
    });
    assert_eq!(sandbox.git_in(&work, &["worktree", "list"]).lines().count(), 5);
}

#[test]
fn a_listing_says_where_a_run_in_a_worktree_was_started() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo().canonicalize().unwrap();
    let from = work.join("pkg");
    let start = |cwd: &Path, more: &[&str]| {
        let args = [&["neon", "--cwd", cwd.to_str().unwrap()], more, &["go"]].concat();
        let started = detach(&sandbox, &args);
        assert!(sandbox.brigade(&["wait", &started.id]).status.success());
        started
    };
    let listed = |id: &str| {
        let rows = json_of(&sandbox.brigade(&["runs", "--json"]));
        let row = rows.as_array().unwrap().iter().find(|row| row["id"] == id).cloned();
        row.unwrap()
    };

    let first = start(&from, &["--write", "--worktree"]);
    let made = first.worktree.unwrap().path;
    let row = listed(&first.id);
    assert_eq!(row["cwd"], made.join("pkg").to_str().unwrap());
    assert_eq!(row["started_in"], from.to_str().unwrap());

    let plain = listed(&start(&from, &[]).id);
    assert_eq!(plain["started_in"], plain["cwd"]);

    // A follow-up in the worktree, and a run that gets a worktree of its own from there.
    let second = start(&made, &["--write", "--resume", "agy-session"]);
    assert_eq!(listed(&second.id)["cwd"], made.to_str().unwrap());
    assert_eq!(listed(&second.id)["started_in"], from.to_str().unwrap());
    let nested = start(&made.join("pkg"), &["--write", "--worktree"]);
    assert_eq!(listed(&nested.id)["started_in"], from.to_str().unwrap());

    // The first run's record isn't the only one that says.
    std::fs::remove_dir_all(sandbox.root().join("state/brigade/runs").join(&first.id)).unwrap();
    assert_eq!(
        listed(&start(&made, &["--write"]).id)["started_in"],
        from.to_str().unwrap()
    );

    // A worktree whose runs an older brigade recorded doesn't say, so neither does a run in it.
    for run in std::fs::read_dir(sandbox.root().join("state/brigade/runs")).unwrap() {
        let file = run.unwrap().path().join("run.json");
        let mut record: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        record.as_object_mut().unwrap().remove("started_in").unwrap();
        std::fs::write(&file, record.to_string()).unwrap();
    }
    let unknown = start(&made, &["--write"]);
    assert_eq!(listed(&unknown.id).get("started_in"), None);
}
