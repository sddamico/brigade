//! What brigade couldn't do on the way to an answer: a command says it on
//! stderr, a server on its own, and a run's worker in the run's worker.log.

use super::*;

const NOT_JSON: &str = "not json";
const REAPED_TREE: &str = "can't tell all the harness had started: can't read ";
const UNLOGGED: &str = "couldn't log the run's outcome as an event: can't read the event log ";

/// The event log is a directory from now on, so nothing can be read from it
/// or added to it.
fn block_event_log(sandbox: &Sandbox) {
    fs::create_dir_all(sandbox.state().join("events.jsonl")).unwrap();
}

/// Whether one of the lines a command or a server printed is `warning`, as
/// brigade's own.
fn says(stderr: &str, warning: &str) -> bool {
    let line = format!("brigade: {warning}");
    stderr.lines().any(|said| said.starts_with(&line))
}

/// The lines of the run's worker.log, without the local time each starts with.
fn worker_log(sandbox: &Sandbox, run: &str) -> Vec<String> {
    let text = fs::read_to_string(sandbox.run_dir(run).join("worker.log")).unwrap();
    let shape = |stamp: &str| -> String {
        stamp
            .chars()
            .map(|c| if c.is_ascii_digit() { '0' } else { c })
            .collect()
    };
    text.lines()
        .map(|line| {
            let (stamp, said) = line.split_at_checked("0000-00-00 00:00:00 ".len()).expect(line);
            assert_eq!(shape(stamp), "0000-00-00 00:00:00 ", "{text}");
            said.to_string()
        })
        .collect()
}

/// Waits for the run's worker to log each of `lines`, by how it starts.
fn await_logged(sandbox: &Sandbox, run: &str, lines: &[&str]) {
    let mut log = Vec::new();
    for line in lines {
        assert!(
            eventually(Duration::from_secs(20), || {
                log = worker_log(sandbox, run);
                log.iter().any(|logged| logged.starts_with(line))
            }),
            "{line}: {log:#?}"
        );
    }
}

#[test]
fn an_event_log_that_cant_be_added_to_is_said_once() {
    let sandbox = Sandbox::new();
    assert!(sandbox.brigade(&["run", "sol", "first"]).status.success());
    // As if the first run's worker had died before it logged the run's end.
    let log = sandbox.state().join("events.jsonl");
    fs::write(&log, "").unwrap();
    fs::set_permissions(&log, fs::Permissions::from_mode(0o400)).unwrap();

    let ran = sandbox.brigade(&["run", "sol", "second"]);
    assert_eq!(
        stderr(&ran),
        format!(
            "brigade: couldn't log the runs that finished: can't open {}: Permission denied (os error 13)\n",
            log.display()
        )
    );
}

#[test]
fn whoever_reaps_a_lost_run_says_what_it_couldnt_do() {
    for reap in [
        |id: &str| vec!["wait".to_string(), id.to_string()],
        |id: &str| vec!["cancel".to_string(), id.to_string()],
        |_: &str| vec!["runs".to_string(), "--prune".to_string()],
        |_: &str| vec!["run".to_string(), "helium".to_string(), "go".to_string()],
    ] {
        let sandbox = Sandbox::new();
        let (id, _) = lose_worker(&sandbox);
        fs::write(sandbox.run_dir(&id).join("tree.json"), NOT_JSON).unwrap();
        block_event_log(&sandbox);

        let args = reap(&id);
        let output = sandbox.command(&[]).args(&args).output().unwrap();
        let err = stderr(&output);
        assert!(says(&err, REAPED_TREE), "{args:?}: {err}");
        assert!(says(&err, UNLOGGED), "{args:?}: {err}");
    }
}

#[test]
fn a_reap_that_fails_still_says_what_went_wrong_before_it_did() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let id = detach_with(
        &sandbox,
        &["astra", "--write", "--worktree", "job"],
        &[(FAKE_HOLD, "1")],
    )
    .id;
    kill_worker(&sandbox, &id);
    let dir = sandbox.run_dir(&id);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    let waited = sandbox.brigade(&["wait", &id]);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

    let err = stderr(&waited);
    assert!(
        says(&err, "couldn't record what became of the run's worktree: can't write "),
        "{err}"
    );
}

#[test]
fn a_worktree_report_that_cant_be_read_is_said_with_the_reply() {
    let sandbox = Sandbox::new();
    let id = detach(&sandbox, &["sol", "job"]).id;
    let reply = sandbox.brigade(&["wait", &id]);
    fs::write(sandbox.run_dir(&id).join("worktree.json"), NOT_JSON).unwrap();
    let unread = format!(
        "can't tell what became of the run's worktree: can't read {}: ",
        sandbox.run_dir(&id).join("worktree.json").display()
    );

    let waited = sandbox.brigade(&["wait", &id]);
    assert_eq!(stdout(&waited), stdout(&reply));
    assert!(says(&stderr(&waited), &unread), "{}", stderr(&waited));
    for command in ["wait", "cancel"] {
        let output = sandbox.brigade(&[command, &id, "--json"]);
        assert_eq!(json_of(&output)["message"], "codex reply");
        assert!(says(&stderr(&output), &unread), "{command}: {}", stderr(&output));
    }
    let cancelled = sandbox.brigade(&["cancel", &id]);
    assert!(says(&stderr(&cancelled), &unread), "{}", stderr(&cancelled));

    let log = sandbox.root().join("server.stderr");
    let mut server = sandbox.command(&[]);
    server.stderr(fs::File::create(&log).unwrap());
    let mut mcp = Mcp::start(server);
    let (view, failed) = mcp.call("wait", serde_json::json!({ "run": id }));
    assert!(!failed, "{view}");
    mcp.close();
    let err = fs::read_to_string(log).unwrap();
    assert!(says(&err, &unread), "{err}");
}

#[test]
fn an_mcp_server_says_what_it_couldnt_do_for_the_runs_it_holds() {
    let sandbox = Sandbox::new();
    block_event_log(&sandbox);
    let log = sandbox.root().join("server.stderr");
    let mut server = sandbox.command(&[]);
    server
        .env("BRIGADE_LEASE_SECS", "3")
        .env(FAKE_HOLD, "1")
        .stderr(fs::File::create(&log).unwrap());
    let mut mcp = Mcp::start(server);
    let mut start = |agent: &str| {
        let (started, failed) = mcp.call(
            "run",
            serde_json::json!({ "agent": agent, "cwd": sandbox.work(), "task": "job" }),
        );
        assert!(!failed, "{started}");
        started["run"]["id"].as_str().unwrap().to_string()
    };
    let await_said = |warning: &str| {
        let said = || fs::read_to_string(&log).unwrap();
        assert!(
            eventually(Duration::from_secs(20), || says(&said(), warning)),
            "{warning}: {}",
            said()
        );
    };

    // Its worker can't log that it ended, and neither can the server.
    start("helium");
    await_said("couldn't log the runs that finished: can't read the event log ");
    sandbox.release("agy");
    await_said(UNLOGGED);

    // The server reaps this one on a thread of its own.
    let lost = start("astra");
    let tree = sandbox.run_dir(&lost).join("tree.json");
    assert!(
        eventually(Duration::from_secs(5), || {
            // Its worker may save the tree again in between.
            let _ = fs::remove_file(&tree);
            fs::create_dir_all(&tree).is_ok()
        }),
        "its worker always saved the tree first"
    );
    kill_worker(&sandbox, &lost);
    await_said(REAPED_TREE);
}

#[test]
fn a_worker_logs_what_it_did_and_couldnt_do() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let id = detach_with(
        &sandbox,
        &["helium", "--write", "--worktree", "job"],
        &[(FAKE_HOLD, "1")],
    )
    .id;
    let harness = sandbox.harness_pid("agy");
    fs::create_dir_all(sandbox.run_dir(&id).join("worktree.json")).unwrap();
    block_event_log(&sandbox);
    sandbox.release("agy");

    await_logged(
        &sandbox,
        &id,
        &[
            &format!("started `agy` as pid {harness}"),
            "it exited with code 0",
            "couldn't record what became of the run's worktree: can't write ",
            UNLOGGED,
        ],
    );
}

#[test]
fn a_worker_logs_a_cancel_whose_reason_it_cant_read() {
    let sandbox = Sandbox::new();
    let id = detach_with(&sandbox, &["astra", "job"], &[(FAKE_HOLD, "1")]).id;
    sandbox.harness_pid("codex");
    let cancel = sandbox.run_dir(&id).join("cancel");
    fs::write(&cancel, NOT_JSON).unwrap();

    await_logged(
        &sandbox,
        &id,
        &[
            &format!(
                "can't tell why the run was cancelled: can't read {}: ",
                cancel.display()
            ),
            "stopping it: ",
        ],
    );
    assert!(eventually(Duration::from_secs(20), || run_state(&sandbox, &id) == "cancelled"));
}

#[test]
fn a_worker_logs_that_it_couldnt_keep_an_earlier_attempts_output() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n");
    let id = detach_with(&sandbox, &["opus", "job"], &[(FAKE_LIMIT, "claude"), (FAKE_HOLD, "1")]).id;
    sandbox.harness_pid("claude");
    // Where the first attempt's stderr would go.
    fs::create_dir_all(sandbox.run_dir(&id).join("stderr.1.log")).unwrap();
    sandbox.release("claude");
    sandbox.release("agy");

    await_logged(&sandbox, &id, &["couldn't keep an earlier attempt's stderr: "]);
    let view = json_of(&sandbox.brigade(&["wait", &id, "--json"]));
    assert_eq!(view["status"], "done", "{view}");
}
