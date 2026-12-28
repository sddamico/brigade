//! Leases, cancellation, signals, process trees and reaping lost runs.

use super::*;

#[test]
fn a_wait_ends_when_its_run_is_deleted_before_it_sees_the_end() {
    let sandbox = Sandbox::new();
    let id = detach_with(&sandbox, &["neon", "job"], &[(FAKE_SLEEP, LONG_SLEEP)]).id;
    let lease = sandbox.run_dir(&id).join("lease");
    let renewed = || fs::metadata(&lease).unwrap().modified().unwrap();
    let at_first = renewed();
    let mut waiter = sandbox
        .command(&["wait", &id])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(eventually(|| renewed() != at_first), "nobody is waiting on the run");

    let pid = i32::try_from(waiter.id()).unwrap();
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    sandbox.brigade(&["cancel", &id]);
    assert_eq!(pruned_runs(&sandbox), 1);
    unsafe { libc::kill(pid, libc::SIGCONT) };

    let ended = eventually(|| waiter.try_wait().unwrap().is_some());
    waiter.kill().unwrap();
    let waited = waiter.wait_with_output().unwrap();
    assert!(ended, "it still waits for a run that's gone");
    assert_eq!(waited.status.code(), Some(1));
    assert!(stderr(&waited).contains("there's no run"), "{}", stderr(&waited));
}

#[test]
fn cancel_stops_the_harness_and_records_why() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["neon", "--write", "long", "job"],
        &[(FAKE_SLEEP, LONG_SLEEP)],
    )
    .id;
    let harness = sandbox.harness_pid("agy");
    assert!(is_alive(harness));

    let cancelled = sandbox.brigade(&["cancel", &id]);
    assert!(cancelled.status.success(), "{}", stderr(&cancelled));
    assert!(
        stderr(&cancelled).contains("was cancelled with `brigade cancel`"),
        "{}",
        stderr(&cancelled)
    );
    assert!(!is_alive(harness), "the harness outlived its cancel");

    let waited = sandbox.brigade(&["wait", &id]);
    assert_eq!(waited.status.code(), Some(1));
    assert!(stderr(&waited).contains("was cancelled"), "{}", stderr(&waited));
}

#[test]
fn cancel_reaches_commands_the_harness_started_in_their_own_session() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["astra", "job"],
        &[(FAKE_SLEEP, LONG_SLEEP), (FAKE_DETACHED_CHILD, "1")],
    )
    .id;
    let detached = await_pid(&sandbox.root().join("calls/codex/detached-child"));
    assert!(is_alive(detached));

    assert!(sandbox.brigade(&["cancel", &id]).status.success());
    assert!(
        eventually(|| !is_alive(detached)),
        "a command in its own session outlived the cancel"
    );
}

#[test]
fn a_run_nobody_waits_on_says_its_lease_lapsed_as_data() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["sol", "long", "job"],
        &[(FAKE_SLEEP, LONG_SLEEP), ("BRIGADE_LEASE_SECS", "60")],
    )
    .id;
    let harness = sandbox.harness_pid("codex");
    sandbox.lapse_lease(&id);
    assert!(eventually(|| !is_alive(harness)), "the harness outlived its lease");
    let view = json_of(&sandbox.brigade(&["wait", &id, "--json"]));
    assert_eq!(view["status"], "cancelled", "{view}");
    assert_eq!(
        view["reason"],
        serde_json::json!({ "kind": "lease_lapsed", "secs": 60 }),
        "{view}"
    );
    let waited = sandbox.brigade(&["wait", &id]);
    assert!(
        stderr(&waited).contains("was cancelled because nobody waited on it for 60s"),
        "{}",
        stderr(&waited)
    );
}

#[test]
fn waiting_on_a_run_keeps_its_lease() {
    let sandbox = Sandbox::new();
    let id = detach_with(&sandbox, &["sol", "job"], &[(FAKE_HOLD, "1")]).id;
    let waiter = sandbox.command(&["wait", &id]).stdout(Stdio::piped()).spawn().unwrap();
    await_renewals(&sandbox, &id, 3);
    sandbox.release("codex");
    let done = waiter.wait_with_output().unwrap();
    assert!(done.status.success(), "{}", stderr(&done));
    assert!(stdout(&done).starts_with("codex reply\n"));
}

#[test]
fn ctrl_c_on_a_foreground_run_cancels_it() {
    let sandbox = Sandbox::new();
    let child = sandbox
        .command(&["run", "opus", "job"])
        .env(FAKE_SLEEP, LONG_SLEEP)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let harness = sandbox.harness_pid("claude");
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130));
    assert!(
        stderr(&output).contains("was cancelled because brigade was interrupted (SIGINT)"),
        "{}",
        stderr(&output)
    );
    assert!(!is_alive(harness), "the harness outlived Ctrl-C");
}

#[test]
fn ctrl_c_while_a_run_starts_cancels_it_once_it_has() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    // A git that's slow to add the worktree, and says when it starts to.
    let real_git = Command::new("sh").args(["-c", "command -v git"]).output().unwrap();
    let real_git = String::from_utf8(real_git.stdout).unwrap();
    let adding = sandbox.root().join("adding");
    sandbox.stand_in(
        "git",
        &format!(
            "case \"$*\" in *'worktree add'*) touch '{}'; sleep 2 ;; esac\nexec {} \"$@\"\n",
            adding.display(),
            real_git.trim()
        ),
    );

    let child = sandbox
        .command(&["run", "sol", "--write", "--worktree", "job"])
        .env(FAKE_SLEEP, LONG_SLEEP)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(eventually(|| adding.exists()));
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130), "{}", stderr(&output));
    let rows = run_rows(&sandbox);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["state"], "cancelled", "{rows:?}");
}

/// As a host does that kills its shell command, where nothing can be passed on.
#[test]
fn a_foreground_run_killed_outright_is_cancelled_once_its_lease_lapses() {
    let sandbox = Sandbox::new();
    let mut child = sandbox
        .command(&["run", "opus", "job"])
        .env(FAKE_SLEEP, LONG_SLEEP)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let harness = sandbox.harness_pid("claude");
    let run = run_rows(&sandbox)[0]["id"].as_str().unwrap().to_string();
    await_renewals(&sandbox, &run, 3);
    child.kill().unwrap();
    child.wait().unwrap();
    sandbox.lapse_lease(&run);
    assert!(
        eventually(|| run_state(&sandbox, &run) == "cancelled"),
        "the run outlived the killed command"
    );
    assert!(!is_alive(harness), "the harness outlived the killed command");
}

#[test]
fn a_waiter_whose_caller_was_killed_stops_holding_the_run() {
    // A stand-in for a forwarder's shell: it waits on the run, then is killed
    // outright, leaving its `brigade wait` orphaned.
    a_waiter_stops_once_killed(r#""$BRIGADE" wait "$RUN" > /dev/null 2>&1 & echo $! > "$WAITER_PID"; wait"#);
}

/// As when a host is killed that runs its commands through a process of its
/// own: the shell the waiter was started by lives on, with another parent.
#[test]
fn a_waiter_whose_shell_outlives_its_killed_caller_stops_holding_the_run() {
    a_waiter_stops_once_killed(
        r#"sh -c '"$BRIGADE" wait "$RUN" > /dev/null 2>&1 & echo $! > "$WAITER_PID"; wait' & wait"#,
    );
}

/// Has a shell run `script`, which starts a `brigade wait` for a run, and kills
/// that shell.
fn a_waiter_stops_once_killed(script: &str) {
    let sandbox = Sandbox::new();
    let id = detach_with(&sandbox, &["neon", "job"], &[(FAKE_SLEEP, LONG_SLEEP)]).id;
    let harness = sandbox.harness_pid("agy");

    let waiter_pid = sandbox.root().join("waiter.pid");
    let mut caller = sandbox
        .process("sh")
        .arg("-c")
        .arg(script)
        .env("BRIGADE", brigade())
        .env("RUN", &id)
        .env("WAITER_PID", &waiter_pid)
        .spawn()
        .unwrap();
    let waiter = await_pid(&waiter_pid);
    await_renewals(&sandbox, &id, 1);
    caller.kill().unwrap();
    caller.wait().unwrap();

    assert!(eventually(|| !is_alive(waiter)), "the orphaned waiter kept going");
    sandbox.lapse_lease(&id);
    assert!(eventually(|| !is_alive(harness)), "the run outlived its killed caller");
}

#[test]
fn a_sigterm_or_a_closed_terminal_cancels_a_foreground_run() {
    for (signal, reason) in [
        (libc::SIGTERM, "because brigade was told to stop (SIGTERM)"),
        (libc::SIGHUP, "because its terminal closed (SIGHUP)"),
    ] {
        let sandbox = Sandbox::new();
        let child = sandbox
            .command(&["run", "opus", "job"])
            .env(FAKE_SLEEP, LONG_SLEEP)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let harness = sandbox.harness_pid("claude");
        unsafe {
            libc::kill(child.id() as i32, signal);
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            stderr(&output).contains(&format!("was cancelled {reason}")),
            "{}",
            stderr(&output)
        );
        assert_eq!(output.status.code(), Some(128 + signal));
        assert!(!is_alive(harness), "the harness outlived signal {signal}");
    }
}

#[test]
fn a_run_whose_worker_died_has_what_it_left_running_stopped() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["astra", "job"],
        &[(FAKE_SLEEP, LONG_SLEEP), (FAKE_DETACHED_CHILD, "1")],
    )
    .id;
    let detached = await_pid(&sandbox.root().join("calls/codex/detached-child"));
    await_findable(&sandbox, &id, detached);
    assert!(is_alive(detached));
    assert_eq!(unsafe { libc::kill(sandbox.worker(&id), libc::SIGKILL) }, 0);

    let waited = sandbox.brigade(&["wait", &id]);
    assert!(
        stderr(&waited).contains("brigade's worker process died before the run finished; brigade stopped the "),
        "{}",
        stderr(&waited)
    );
    assert!(
        eventually(|| !is_alive(detached)),
        "a command the harness started outlived its dead worker"
    );
}

/// Waits until brigade can find `pid`, which the run's harness started, without
/// its parent: at once where the run has a minder, which is given whatever loses
/// its parent, and otherwise when the worker has saved it in its tree.
fn await_findable(sandbox: &Sandbox, id: &str, pid: i32) {
    if sandbox.minder(id).is_some() {
        await_pid(&sandbox.run_dir(id).join("harness.pid"));
        return;
    }
    let saved_tree = sandbox.run_dir(id).join("tree.json");
    assert!(
        eventually(|| {
            fs::read(&saved_tree)
                .ok()
                .and_then(|json| serde_json::from_slice::<Vec<(i32, String)>>(&json).ok())
                .is_some_and(|tree| tree.iter().any(|(saved, _)| *saved == pid))
        }),
        "the worker never saved process {pid} in its tree"
    );
}

#[test]
fn a_harness_that_is_killed_has_what_it_started_stopped() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["astra", "job"],
        &[(FAKE_SLEEP, LONG_SLEEP), (FAKE_DETACHED_CHILD, "1")],
    )
    .id;
    let detached = await_pid(&sandbox.root().join("calls/codex/detached-child"));
    await_findable(&sandbox, &id, detached);
    let harness = sandbox.harness_pid("codex");
    assert_eq!(unsafe { libc::kill(harness, libc::SIGKILL) }, 0);

    let waited = sandbox.brigade(&["wait", &id]);
    assert!(
        stderr(&waited).contains("astra failed on the codex account: `codex` was killed by SIGKILL: "),
        "{}",
        stderr(&waited)
    );
    assert!(
        eventually(|| group_is_gone(harness)),
        "the command the harness was running outlived it"
    );
    assert!(
        eventually(|| !is_alive(detached)),
        "a command in its own session outlived the killed harness"
    );
}

/// A run of astra whose harness has started a process whose own parent is gone,
/// in a session of its own, which only a run with a minder keeps track of.
fn with_an_orphan(sandbox: &Sandbox) -> Option<(String, i32)> {
    sandbox.stand_in(
        "codex",
        &format!("({START_AWAY})\necho $$ > \"$HOME/harness\"\nexec sleep 300\n"),
    );
    let id = detach(sandbox, &["astra", "job"]).id;
    let harness = await_pid(&sandbox.root().join("harness"));
    if sandbox.minder(&id).is_none() {
        sandbox.brigade(&["cancel", &id]);
        unsafe { libc::kill(await_pid(&sandbox.root().join("away")), libc::SIGKILL) };
        return None;
    }
    Some((id, harness))
}

#[test]
fn a_process_whose_parent_is_gone_ends_with_the_run() {
    let ends: [fn(&Sandbox, &str, i32); 4] = [
        |sandbox, id, _| assert!(sandbox.brigade(&["cancel", id]).status.success()),
        |_, _, harness| assert_eq!(unsafe { libc::kill(harness, libc::SIGKILL) }, 0),
        |sandbox, id, _| assert_eq!(unsafe { libc::kill(sandbox.worker(id), libc::SIGKILL) }, 0),
        |sandbox, id, _| assert_eq!(unsafe { libc::kill(sandbox.minder(id).unwrap(), libc::SIGKILL) }, 0),
    ];
    for (ended, status) in ends.iter().zip(["cancelled", "failed", "failed", "cancelled"]) {
        let sandbox = Sandbox::new();
        let Some((id, harness)) = with_an_orphan(&sandbox) else {
            return;
        };
        ended(&sandbox, &id, harness);
        let view = json_of(&sandbox.brigade(&["wait", &id, "--json"]));
        assert_eq!(view["status"], status, "{view}");
        // Whoever sees that the run is over finds nothing of it left.
        let away = await_pid(&sandbox.root().join("away"));
        assert!(!is_alive(harness) && !is_alive(away), "{view}");
    }
}

/// It records the outcome before it logs that the run ended, and can die in between.
#[test]
fn a_worker_that_dies_once_its_run_is_over_leaves_what_the_harness_left() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["astra", "job"],
        &[(FAKE_HOLD, "1"), (FAKE_DETACHED_CHILD, "1")],
    )
    .id;
    let detached = await_pid(&sandbox.root().join("calls/codex/detached-child"));
    let worker = sandbox.worker(&id);
    let log = fs::File::create(sandbox.state().join("events.lock")).unwrap();
    log.lock().unwrap();
    sandbox.release("codex");
    assert!(eventually(|| sandbox.run_dir(&id).join("result.json").exists()));
    assert_eq!(unsafe { libc::kill(worker, libc::SIGKILL) }, 0);
    drop(log);

    assert!(sandbox.brigade(&["wait", &id]).status.success());
    let lock = fs::File::open(sandbox.run_dir(&id).join("worker.lock")).unwrap();
    assert!(eventually(|| lock.try_lock().is_ok()), "the run still has a process");
    assert!(is_alive(detached), "the run was over, so it was left on purpose");
    unsafe { libc::kill(detached, libc::SIGKILL) };
}

/// A worker lists the harness's processes every so often, and the harness can
/// be killed right before it does: what the harness started then has no parent
/// to be found by. Only one that runs `ps` for it can be caught at that.
#[test]
fn a_harness_killed_just_before_its_processes_are_listed_has_what_it_started_stopped() {
    let sandbox = Sandbox::new();
    let kill_harness = sandbox.root().join("kill-harness");
    let listed = sandbox.root().join("listed");
    sandbox.stand_in(
        "ps",
        &format!(
            "PATH=${{PATH#*:}}\ntouch '{1}'\n\
             if [ -e '{0}' ]; then kill -9 \"$(cat '{0}')\" && rm '{0}'; fi\nexec ps \"$@\"\n",
            kill_harness.display(),
            listed.display()
        ),
    );
    let id = detach_with(
        &sandbox,
        &["astra", "job"],
        &[(FAKE_SLEEP, LONG_SLEEP), (FAKE_DETACHED_CHILD, "1")],
    )
    .id;
    let detached = await_pid(&sandbox.root().join("calls/codex/detached-child"));
    await_findable(&sandbox, &id, detached);
    if !listed.exists() {
        sandbox.brigade(&["cancel", &id]);
        return;
    }
    let harness = sandbox.harness_pid("codex");
    write_atomic(&kill_harness, harness.to_string().as_bytes()).unwrap();
    // Only the worker runs `ps` until then.
    assert!(
        eventually(|| !kill_harness.exists()),
        "the worker never listed the harness's processes again"
    );

    let waited = sandbox.brigade(&["wait", &id]);
    assert!(stderr(&waited).contains("was killed by SIGKILL"), "{}", stderr(&waited));
    assert!(
        eventually(|| !is_alive(detached)),
        "a command in its own session outlived the killed harness"
    );
}

#[test]
fn a_harness_that_exits_by_itself_leaves_what_it_detached() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["astra", "job"],
        &[(FAKE_HOLD, "1"), (FAKE_DETACHED_CHILD, "1")],
    )
    .id;
    let detached = await_pid(&sandbox.root().join("calls/codex/detached-child"));
    await_findable(&sandbox, &id, detached);

    sandbox.release("codex");
    assert!(sandbox.brigade(&["wait", &id]).status.success());
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        is_alive(detached),
        "such as a server the task asked the agent to leave running"
    );
    unsafe { libc::kill(detached, libc::SIGKILL) };
}

#[test]
fn reaping_a_lost_run_stops_its_harnesss_whole_process_group() {
    let sandbox = Sandbox::new();
    let (id, harness) = lose_worker(&sandbox);
    sandbox.brigade(&["wait", &id]);
    assert!(
        eventually(|| group_is_gone(harness)),
        "a process in the harness's group outlived the reaping"
    );
}

/// As after a reboot, when pids are handed out again from the start.
#[test]
fn a_lost_run_whose_workers_pid_went_to_another_process_is_reaped() {
    let sandbox = Sandbox::new();
    let (id, _) = lose_worker(&sandbox);
    fs::write(sandbox.run_dir(&id).join("pid"), std::process::id().to_string()).unwrap();
    let waited = sandbox.brigade(&["wait", &id, "--timeout", "5"]);
    assert!(
        stderr(&waited).contains("brigade's worker process died before the run finished"),
        "{}",
        stderr(&waited)
    );
}

#[test]
fn concurrent_reapers_of_a_lost_worktree_run_record_one_outcome() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["astra", "--write", "--worktree", "job"],
        &[(FAKE_SLEEP, LONG_SLEEP)],
    );
    let worktree = started.worktree.unwrap().path;
    let harness = sandbox.harness_pid("codex");
    // The harness itself dies with the worker, so what's left to stop is its child.
    await_pid(&sandbox.root().join("calls/codex/sleep"));
    kill_worker(&sandbox, &started.id);

    let reapers: Vec<Child> = (0..6)
        .map(|n| match n {
            0 => sandbox.command(&["cancel", &started.id]),
            _ => sandbox.command(&["wait", &started.id]),
        })
        .map(|mut reaper| reaper.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap())
        .collect();
    for mut reaper in reapers {
        reaper.wait().unwrap();
    }

    let view = json_of(&sandbox.brigade(&["wait", &started.id, "--json"]));
    assert_eq!(view["worktree"]["state"], "removed", "{view}");
    assert!(!worktree.exists());
    let error = view["error"].as_str().unwrap();
    assert!(error.contains("brigade stopped the"), "a later reaper's count: {error}");
    assert!(eventually(|| group_is_gone(harness)));
}

#[test]
fn a_lost_run_whose_directory_cant_be_written_still_has_its_harness_stopped() {
    let sandbox = Sandbox::new();
    let (id, harness) = lose_worker(&sandbox);
    let dir = sandbox.run_dir(&id);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    let waited = sandbox.brigade(&["wait", &id]);
    let stopped = eventually(|| group_is_gone(harness));
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(stopped, "the harness outlived the reaping: {}", stderr(&waited));
}

#[test]
fn pruning_reaps_a_lost_run_nobody_waits_on() {
    let sandbox = Sandbox::new();
    let (_, harness) = lose_worker(&sandbox);
    assert_eq!(pruned_runs(&sandbox), 1);
    assert!(
        eventually(|| group_is_gone(harness)),
        "a process in the harness's group outlived pruning"
    );
}
