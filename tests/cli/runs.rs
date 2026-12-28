//! Running agents, options, sessions, detached starts, run views and pruning.

use super::*;

/// `brigade` with `args`, from a shell that closes streams first with `closing`, as in `>&-`.
fn with_closed(sandbox: &Sandbox, closing: &str, args: &[&str]) -> Output {
    sandbox
        .process("sh")
        .args(["-c", &format!("exec \"$@\" {closing}"), "sh", &brigade()])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn a_stream_brigade_was_started_without_is_as_good_as_dev_null() {
    let sandbox = Sandbox::new();
    let run = with_closed(&sandbox, ">&- 2>&-", &["run", "sol", "hi"]);
    assert_eq!(run.status.code(), Some(0));
    let runs = json_of(&sandbox.brigade(&["runs", "--json"]));
    assert_eq!(runs[0]["state"], "done", "{runs}");

    let listed = with_closed(&sandbox, ">&-", &["runs"]);
    assert_eq!((listed.status.code(), stderr(&listed)), (Some(0), String::new()));

    let taskless = with_closed(&sandbox, "<&-", &["run", "sol"]);
    assert_eq!(stderr(&taskless), "brigade: the task is empty\n");
}

#[test]
fn an_argument_that_isnt_text_is_refused_before_anything_starts() {
    use std::os::unix::ffi::OsStrExt;
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "sol"])
        .arg(std::ffi::OsStr::from_bytes(b"caf\xe9"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("invalid UTF-8"), "{}", stderr(&output));
    assert!(!sandbox.runs_dir().exists(), "a run was started");
}

#[test]
fn read_only_codex_run_prints_the_reply_and_how_to_continue() {
    let sandbox = Sandbox::new();
    let roster = roster_file::built_in();
    let model = &roster.find_agent("sol").unwrap().routes.first.model;
    let output = sandbox.brigade(&["run", "sol", "--effort", "high", "find", "the", "bug"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let out = stdout(&output);
    assert!(out.starts_with("codex reply\n"), "{out}");
    assert!(
        out.contains(&format!(
            "[brigade] sol ran in Codex on the codex account ({model}, effort high, read-only)"
        )),
        "{out}"
    );
    let work = sandbox.work();
    assert!(
        out.contains(&format!(
            "brigade run sol --account codex --resume codex-thread --cwd {} --effort high\n",
            work.display()
        )),
        "{out}"
    );

    let args = sandbox.args("codex");
    assert!(args.windows(2).any(|w| w == ["-s", "read-only"]), "{args:?}");
    assert!(args.windows(2).any(|w| w == ["-m", model]), "{args:?}");
    assert!(sandbox.call("codex", "stdin").ends_with("find the bug"));
    assert_eq!(sandbox.env_var("codex", "BRIGADE_DEPTH").as_deref(), Some("1"));
    assert_eq!(sandbox.call("codex", "cwd").trim(), work.to_str().unwrap());
}

#[test]
fn write_run_on_a_resumed_claude_session_takes_the_task_from_stdin() {
    let sandbox = Sandbox::new();
    let output = sandbox.brigade_with_stdin(&["run", "opus", "--write", "--resume", "s-0"], "apply the fix\n");
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("--resume s-0 --cwd"));
    assert!(stdout(&output).contains(" --write\n"));

    let args = sandbox.args("claude");
    assert!(args.windows(2).any(|w| w == ["--resume", "s-0"]), "{args:?}");
    assert!(!args.contains(&"--disallowedTools".to_string()), "{args:?}");
    assert_eq!(sandbox.call("claude", "stdin"), "apply the fix");
}

#[test]
fn a_model_the_call_names_reaches_the_harness_as_written() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "sol", "--json", "--model", "$MODEL", "hello"])
        .env("MODEL", "example-model-30b")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let view: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(view["run"]["model"], "$MODEL");
    let given_model = |sandbox: &Sandbox| sandbox.args("codex").windows(2).any(|w| w == ["-m", "$MODEL"]);
    assert!(given_model(&sandbox), "{:?}", sandbox.args("codex"));

    let mut server = sandbox.command(&[]);
    server.env("MODEL", "example-model-30b");
    let mut mcp = Mcp::start(server);
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "model": "$MODEL", "task": "go" }),
    );
    assert!(!failed, "{started}");
    assert_eq!(
        started["run"]["model"], "$MODEL",
        "the server's environment stays its own"
    );
    let run = started["run"]["id"].as_str().unwrap();
    assert!(sandbox.brigade(&["wait", run]).status.success());
    assert!(given_model(&sandbox), "{:?}", sandbox.args("codex"));
}

#[test]
fn a_blank_model_or_session_is_refused_on_the_call() {
    let sandbox = Sandbox::new();
    for blank in ["", " "] {
        let refused = sandbox.brigade(&["run", "sol", "--model", blank, "hello"]);
        assert_eq!(
            stderr(&refused),
            "brigade: --model is blank; leave it out to run the agent's own model\n"
        );
        let refused = sandbox.brigade(&["run", "neon", "--resume", blank, "hello"]);
        assert_eq!(
            stderr(&refused),
            "brigade: --resume is blank; leave it out to start a new session\n"
        );
    }
    assert_eq!(calls(&sandbox, "codex") + calls(&sandbox, "agy"), 0);
}

#[test]
fn detached_runs_report_running_until_they_finish() {
    let sandbox = Sandbox::new();
    let id = detach_with(&sandbox, &["neon", "research", "it"], &[(FAKE_HOLD, "1")]).id;
    sandbox.harness_pid("agy");

    let early = sandbox.brigade(&["wait", &id, "--timeout", "0"]);
    assert_eq!(early.status.code(), Some(3));
    assert!(stdout(&early).contains("is still running"), "{}", stdout(&early));

    sandbox.release("agy");
    let done = sandbox.brigade(&["wait", &id]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert!(stdout(&done).starts_with("agy reply\n"), "{}", stdout(&done));
    assert!(sandbox.args("agy")[0].starts_with("--print=This is a read-only run"));
}

#[test]
fn a_detached_run_a_full_account_holds_starts_out_waiting_with_what_holds_it() {
    let sandbox = Sandbox::new();
    sandbox
        .user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"helium\"]\nmax_runs = 1\n");
    let start = |agent: &str| {
        let output = sandbox
            .command(&["run", agent, "--detach", "--json", "go"])
            .env(FAKE_SLEEP, LONG_SLEEP)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        json_of(&output)
    };
    let first = start("neon");
    assert_eq!(first["status"], "running", "{first}");
    assert!(first.get("waiting_for").is_none(), "{first}");
    sandbox.harness_pid("agy");

    let second = start("helium");
    assert_eq!(second["status"], "waiting", "{second}");
    let id = second["run"]["id"].as_str().unwrap();
    let waited = json_of(&sandbox.brigade(&["wait", id, "--timeout", "0", "--json"]));
    assert_eq!(second["waiting_for"], waited["waiting_for"], "as wait shows it");
    assert_eq!(second["waiting_for"]["state"], "full", "{second}");

    let text = stdout(&sandbox.brigade(&["run", "helium", "--detach", "go"]));
    let third = text.split(' ').nth(3).unwrap();
    assert!(
        text.starts_with(&format!(
            "[brigade] started run {third} (helium in Antigravity); it is waiting for the agy account, which is \
             already running as many as it takes (1). Wait for it with: "
        )),
        "{text}"
    );
    for run in [first["run"]["id"].as_str().unwrap(), id, third] {
        sandbox.brigade(&["cancel", run]);
    }
}

#[test]
fn a_detached_run_reports_waiting_on_a_limit_only_when_it_will_wait_it_out() {
    let sandbox = Sandbox::new();
    sandbox.hit_limit_with(
        "claude",
        &["sonnet", "go"],
        &[(FAKE_RESETS_AT, &(now() + 3600).to_string())],
    );
    let start = |wait: &[&str]| {
        let output = sandbox
            .command(&["run", "sonnet", "--no-fallback", "--detach", "--json"])
            .args(wait)
            .arg("go")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        json_of(&output)
    };

    let ends = start(&[]);
    assert_eq!(ends["status"], "running", "{ends}");
    assert!(ends.get("waiting_for").is_none(), "{ends}");
    let id = ends["run"]["id"].as_str().unwrap();
    assert_eq!(sandbox.brigade(&["wait", id]).status.code(), Some(4));

    let waits = start(&["--wait"]);
    assert_eq!(waits["status"], "waiting", "{waits}");
    assert_eq!(waits["waiting_for"]["state"], "limited", "{waits}");
    sandbox.brigade(&["cancel", waits["run"]["id"].as_str().unwrap()]);
}

#[test]
fn a_detached_run_whose_hold_cant_be_read_still_returns_its_id() {
    let sandbox = Sandbox::new();
    let state = sandbox.root().join("state/brigade/accounts/claude.json");
    fs::create_dir_all(state.parent().unwrap()).unwrap();
    fs::write(&state, "not json").unwrap();

    let output = sandbox.brigade(&["run", "sonnet", "--detach", "--json", "go"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let id = json_of(&output)["run"]["id"].as_str().unwrap().to_string();
    // Not `runs`: while the run waits, listing it reads the account's state
    // for its hold, and fails as every command that needs that state does.
    let waited = sandbox.brigade(&["wait", &id]);
    assert_eq!(waited.status.code(), Some(1), "{}", stderr(&waited));
    assert!(
        stderr(&waited).contains("can't read the claude account's state"),
        "the run it started ended on the state it couldn't read: {}",
        stderr(&waited)
    );
}

#[test]
fn a_failing_harness_reports_its_error_and_logs() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "astra", "go"])
        .env(FAKE_FAIL, "disk full")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(
        err.contains("[brigade] astra failed on the codex account: `codex` exited with code 1: "),
        "{err}"
    );
    assert!(err.contains("fake codex: disk full"), "{err}");
    assert!(err.contains("[brigade] logs: "), "{err}");
}

#[test]
fn a_failure_reason_that_isnt_all_utf8_is_still_reported() {
    let sandbox = Sandbox::new();
    sandbox.stand_in("claude", "printf 'fake claude: disk \\377 full\\n' >&2\nexit 1\n");
    let output = sandbox.brigade(&["run", "opus", "go"]);
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains("fake claude: disk \u{fffd} full"), "{err}");
}

#[test]
fn runs_refuse_to_nest_past_the_depth_cap() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "sol", "x"])
        .env("BRIGADE_DEPTH", "2")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("runs nest at most 2 deep; do the task yourself"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_refused_run_doesnt_wait_for_its_task() {
    let sandbox = Sandbox::new();
    let mut refused = sandbox
        .command(&["run", "gpt"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Held open: the task would only end when this closes.
    let stdin = refused.stdin.take().unwrap();
    assert!(
        eventually(|| refused.try_wait().unwrap().is_some()),
        "the refusal waited for the task on stdin"
    );
    drop(stdin);
    let output = refused.wait_with_output().unwrap();
    assert!(
        stderr(&output).contains("no agent `gpt` in the roster"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn the_call_can_choose_the_model_and_otherwise_leaves_effort_to_the_harness() {
    let sandbox = Sandbox::new();
    let output = sandbox.brigade(&["run", "sol", "--model", "example-model", "go"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        out.contains("(example-model, the harness's default effort, read-only)"),
        "{out}"
    );
    assert!(out.contains(" --model example-model\n"), "{out}");
    let args = sandbox.args("codex");
    assert!(args.windows(2).any(|w| w == ["-m", "example-model"]), "{args:?}");
    assert!(
        !args.iter().any(|a| a.starts_with("model_reasoning_effort")),
        "{args:?}"
    );
}

#[test]
fn an_agy_model_id_with_an_effort_suffix_runs_at_that_effort() {
    let sandbox = Sandbox::new();
    let model = sandbox
        .roster()
        .find_agent("helium")
        .unwrap()
        .routes
        .first
        .model
        .clone();
    let low = format!("{model}-low");
    let output = sandbox.brigade(&["run", "helium", "--model", &low, "go"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains(&format!("({low}, effort low, read-only)")), "{out}");
    let args = sandbox.args("agy");
    assert!(args.windows(2).any(|w| w == ["--model", low.as_str()]), "{args:?}");
    assert!(!args.contains(&"--effort".to_string()), "the id picks it: {args:?}");
}

#[test]
fn a_reply_that_isnt_all_utf8_still_comes_back() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[harness]]
name = "plain"
program = "muse-code"
args = ["--model", "{model}"]

[harness.output]
format = "text"

[[account]]
name = "plain"
harness = "plain"

[[account.agent]]
name = "plain"
model = "muse-2"
description = "Plain text"
"#,
    );
    let output = sandbox
        .command(&["run", "plain", "go"])
        .env(FAKE_CASE, "not-utf8-reply")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.starts_with("caf\u{fffd} reply\n"), "{out}");
}

#[test]
fn wait_and_cancel_refuse_an_id_that_points_outside_the_runs_directory() {
    let sandbox = Sandbox::new();
    let done = sandbox.brigade(&["run", "neon", "--json", "go"]);
    let id = json_of(&done)["run"]["id"].as_str().unwrap().to_string();
    // A run directory outside the runs directory, that a reaper would write to.
    let elsewhere = sandbox.root().join("elsewhere/copy");
    fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
    let copied = Command::new("cp")
        .arg("-r")
        .arg(sandbox.run_dir(&id))
        .arg(&elsewhere)
        .status()
        .unwrap();
    assert!(copied.success());
    fs::remove_file(elsewhere.join("result.json")).unwrap();
    let relative = "../../../elsewhere/copy".to_string();
    let absolute = elsewhere.display().to_string();

    for args in [
        ["wait", relative.as_str()],
        ["wait", absolute.as_str()],
        ["cancel", relative.as_str()],
    ] {
        let refused = sandbox.brigade(&args);
        assert_eq!(refused.status.code(), Some(2), "{args:?}");
        assert!(stderr(&refused).contains("isn't a run id"), "{}", stderr(&refused));
    }
    let mut mcp = Mcp::start(sandbox.command(&[]));
    for tool in ["wait", "cancel"] {
        let (refused, failed) = mcp.call(tool, serde_json::json!({ "run": relative }));
        assert!(failed, "{refused}");
        assert_eq!(refused["error"]["kind"], "invalid_arguments", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("`run`: "), "{message}");
        assert!(
            message.ends_with(
                "isn't a run id: one is an agent's name, a hyphen and 6 hex digits, as `run` or `runs` gave it"
            ),
            "{message}"
        );
    }
    assert!(!elsewhere.join("result.json").exists(), "nothing reaped the copy");
    assert!(!elsewhere.join("cancel").exists());
}

#[test]
fn a_run_whose_harness_succeeds_without_a_reply_fails() {
    let sandbox = Sandbox::new();
    for (agent, says) in [
        ("opus", "Claude Code's result had no reply"),
        ("sol", "Codex finished the turn without a final message"),
        ("neon", "Antigravity's result had no response"),
    ] {
        let output = sandbox
            .command(&["run", agent, "go"])
            .env(FAKE_CASE, "no-reply")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{agent}: {}", stderr(&output));
        assert!(stderr(&output).contains(says), "{agent}: {}", stderr(&output));
    }
}

#[test]
fn a_cancelled_run_keeps_the_session_its_harness_reported() {
    let sandbox = Sandbox::new();
    let id = detach_with(
        &sandbox,
        &["opus", "job"],
        &[(FAKE_FIRST, "cut-short"), (FAKE_SLEEP, LONG_SLEEP)],
    )
    .id;
    let log = sandbox.run_dir(&id).join("stdout.log");
    assert!(
        eventually(|| fs::read_to_string(&log).is_ok_and(|text| text.contains("session_id"))),
        "the harness never named its session"
    );
    assert!(sandbox.brigade(&["cancel", &id]).status.success());

    let view = json_of(&sandbox.brigade(&["wait", &id, "--json"]));
    assert_eq!(view["status"], "cancelled", "{view}");
    assert_eq!(
        view["run"]["harness_session"],
        serde_json::json!({ "id": "claude-session", "agent": "opus", "account": "claude" }),
        "{view}"
    );
    let text = stderr(&sandbox.brigade(&["wait", &id]));
    assert!(
        text.contains("[brigade] its Claude Code session is claude-session\n"),
        "{text}"
    );
}

#[test]
fn json_is_refused_with_prune() {
    let sandbox = Sandbox::new();
    assert!(sandbox.brigade(&["run", "sol", "go"]).status.success());
    let refused = sandbox.brigade(&["runs", "--prune", "--json"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        stderr(&refused).contains("cannot be used with '--json'"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(run_rows(&sandbox).len(), 1, "the refused prune deleted nothing");
    assert_eq!(
        stdout(&sandbox.brigade(&["runs", "--prune"])),
        "deleted 1 finished run\n"
    );
}

#[test]
fn words_in_the_task_that_look_like_options_stay_words() {
    let sandbox = Sandbox::new();
    let output = sandbox.brigade(&["run", "sol", "explain", "the", "--write", "flag"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let args = sandbox.args("codex");
    assert!(args.windows(2).any(|w| w == ["-s", "read-only"]), "{args:?}");
    assert!(sandbox.call("codex", "stdin").ends_with("explain the --write flag"));
}

#[test]
fn resuming_a_run_keeps_the_requested_session() {
    for agent in ["opus", "sol", "neon"] {
        let sandbox = Sandbox::new();
        let output = sandbox.brigade(&["run", agent, "--resume", "prior-session", "--json", "carry on"]);
        assert!(output.status.success(), "{agent}: {}", stderr(&output));
        let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["session"], "prior-session", "{agent}: {reply}");
    }
}

#[test]
fn a_resume_that_comes_back_as_a_new_session_fails() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "neon", "--resume", "conv-gone", "carry", "on"])
        .env(FAKE_NEW_SESSION, "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("didn't continue session conv-gone; it started session new-agy-session instead"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn the_continue_line_quotes_a_cwd_with_spaces() {
    let sandbox = Sandbox::new();
    let dir = sandbox.work().join("my project");
    fs::create_dir_all(&dir).unwrap();
    let output = sandbox.brigade(&["run", "opus", "--cwd", dir.to_str().unwrap(), "look"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains(&format!("--cwd '{}'", dir.display())),
        "{}",
        stdout(&output)
    );
}

#[test]
fn a_cwd_that_is_a_file_is_refused_before_anything_runs() {
    let sandbox = Sandbox::new();
    let file = sandbox.work().join("notes.txt");
    fs::write(&file, "x").unwrap();
    let output = sandbox.brigade(&["run", "opus", "--cwd", file.to_str().unwrap(), "look"]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("it isn't a directory"), "{}", stderr(&output));
    assert!(!sandbox.root().join("calls/claude").exists());
}

#[test]
fn a_failed_run_still_names_the_session_its_harness_started() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "sol", "job"])
        .env(FAKE_LIMIT, "codex")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert!(
        stderr(&output).contains("[brigade] its Codex session is codex-thread"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn cancelling_a_finished_run_says_so_and_exits_with_its_outcome() {
    let sandbox = Sandbox::new();
    let done = sandbox.brigade(&["run", "opus", "--json", "job"]);
    let id = json_of(&done)["run"]["id"].as_str().unwrap().to_string();
    let output = sandbox.brigade(&["cancel", &id]);
    assert_eq!(output.status.code(), Some(0));
    assert!(
        stderr(&output).contains("had already finished, so there was nothing to cancel"),
        "{}",
        stderr(&output)
    );
    assert!(stdout(&output).starts_with("claude reply"));

    let limited = sandbox.hit_limit("agy", &["neon", "--json", "job"]);
    let id = json_of(&limited)["run"]["id"].as_str().unwrap().to_string();
    let output = sandbox.brigade(&["cancel", &id]);
    assert_eq!(output.status.code(), Some(4), "a limited run's own exit code");
    let view = json_of(&sandbox.brigade(&["cancel", &id, "--json"]));
    assert_eq!(
        (&view["cancel"], &view["status"]),
        (&"already_finished".into(), &"limited".into()),
        "{view}"
    );
}

#[test]
fn prune_deletes_finished_runs_and_run_dirs_are_private() {
    let sandbox = Sandbox::new();
    assert!(sandbox.brigade(&["run", "opus", "job"]).status.success());
    let runs = sandbox.root().join("state/brigade/runs");
    let dir = fs::read_dir(&runs).unwrap().next().unwrap().unwrap().path();
    assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);

    assert_eq!(pruned_runs(&sandbox), 1);
    assert_eq!(fs::read_dir(&runs).unwrap().count(), 0);
}

#[test]
fn prune_says_how_many_runs_it_deleted() {
    let sandbox = Sandbox::new();
    let pruned = || stdout(&sandbox.brigade(&["runs", "--prune"]));
    assert_eq!(pruned(), "deleted 0 finished runs\n");
    for _ in 0..2 {
        assert!(sandbox.brigade(&["run", "opus", "job"]).status.success());
    }
    assert_eq!(pruned(), "deleted 2 finished runs\n");
}

#[test]
fn a_run_inside_codexs_sandbox_is_refused_with_how_to_get_out() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "opus", "job"])
        .env("CODEX_SANDBOX", "seatbelt")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("require_escalated"), "{}", stderr(&output));
    assert!(!sandbox.root().join("calls/claude").exists());

    // Codex keeps this one for a command the user approved to run outside the sandbox.
    let escalated = sandbox
        .command(&["run", "opus", "job"])
        .env("CODEX_SANDBOX_NETWORK_DISABLED", "1")
        .output()
        .unwrap();
    assert!(escalated.status.success(), "{}", stderr(&escalated));
}

#[test]
fn the_continue_line_quotes_a_model_the_shell_would_expand() {
    let sandbox = Sandbox::new();
    let output = sandbox.brigade(&["run", "opus", "--model", "sonnet[1m]", "look"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains(" --model 'sonnet[1m]'"), "{}", stdout(&output));
}

#[test]
fn a_misspelled_option_is_refused_rather_than_taken_as_the_task() {
    let sandbox = Sandbox::new();
    let output = sandbox.brigade_with_stdin(&["run", "sol", "--write", "--worktre"], "Fix the race.\n");
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("unexpected argument '--worktre'"),
        "{}",
        stderr(&output)
    );
    assert!(!sandbox.root().join("calls/codex").exists());
}

#[test]
fn an_outcome_that_cant_be_written_is_logged_and_the_reply_still_names_the_commit() {
    let sandbox = Sandbox::new();
    sandbox.repo();
    let started = detach_with(
        &sandbox,
        &["helium", "--write", "--worktree", "job"],
        &[(FAKE_HOLD, "1"), (FAKE_WRITE, "made.txt")],
    );
    let run_dir = sandbox.run_dir(&started.id);
    sandbox.harness_pid("agy");
    fs::create_dir_all(run_dir.join("result.json")).unwrap();
    sandbox.release("agy");

    let log = || fs::read_to_string(run_dir.join("worker.log")).unwrap();
    assert!(
        eventually(|| log().contains("couldn't record the run's outcome: can't write")),
        "{}",
        log()
    );
    let waited = sandbox.brigade(&["wait", &started.id]);
    let err = stderr(&waited);
    let result = run_dir.join("result.json");
    assert!(err.contains(&format!("can't read {}: ", result.display())), "{err}");
    assert!(err.contains("[brigade] its changes are committed as "), "{err}");
}

#[test]
fn no_run_output_carries_a_routes_env_or_args() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(SECRET_ROSTER);

    let fell_back = sandbox
        .command(&["run", "sol", "--json", "go"])
        .env(FAKE_LIMIT, "codex")
        .output()
        .unwrap();
    assert!(fell_back.status.success(), "{}", stderr(&fell_back));
    let view = json_of(&fell_back);
    assert_eq!(view["status"], "done", "{view}");
    assert_eq!(view["run"]["agent"], "local-claude", "it took the fallback: {view}");
    assert_eq!(view["run"]["fell_back_from"][0]["agent"], "sol", "{view}");
    carries_no_secret("run --json on the fallback", &stdout(&fell_back));
    let finished = view["run"]["id"].as_str().unwrap().to_string();

    let waited = sandbox.brigade(&["wait", &finished, "--json"]);
    assert!(waited.status.success(), "{}", stderr(&waited));
    let view = json_of(&waited);
    assert_eq!(
        (&view["run"]["id"], &view["status"]),
        (&finished.as_str().into(), &"done".into())
    );
    carries_no_secret("wait --json", &stdout(&waited));

    let cancelled = sandbox.brigade(&["cancel", &finished, "--json"]);
    assert!(cancelled.status.success(), "{}", stderr(&cancelled));
    let view = json_of(&cancelled);
    assert_eq!(view["run"]["id"], finished.as_str(), "{view}");
    assert_eq!(
        (&view["status"], &view["cancel"]),
        (&"done".into(), &"already_finished".into())
    );
    carries_no_secret("cancel --json on a finished run", &stdout(&cancelled));

    // A run going on sol still has its fallback among its routes.
    let detached = sandbox
        .command(&["run", "--detach", "--json", "sol", "go"])
        .env(FAKE_SLEEP, LONG_SLEEP)
        .output()
        .unwrap();
    assert!(detached.status.success(), "{}", stderr(&detached));
    let view = json_of(&detached);
    assert_eq!(
        (&view["run"]["agent"], &view["status"]),
        (&"sol".into(), &"running".into())
    );
    carries_no_secret("run --detach --json", &stdout(&detached));
    let going = view["run"]["id"].as_str().unwrap().to_string();

    let waited = sandbox.brigade(&["wait", &going, "--json", "--timeout", "0"]);
    assert_eq!(waited.status.code(), Some(3), "{}", stderr(&waited));
    let view = json_of(&waited);
    assert_eq!(view["run"]["id"], going.as_str(), "{view}");
    assert!(
        ["running", "waiting"].contains(&view["status"].as_str().unwrap()),
        "{view}"
    );
    carries_no_secret("wait --json on a run going", &stdout(&waited));

    let cancelled = sandbox.brigade(&["cancel", &going, "--json"]);
    assert!(cancelled.status.success(), "{}", stderr(&cancelled));
    let view = json_of(&cancelled);
    assert_eq!(view["run"]["id"], going.as_str(), "{view}");
    assert_eq!(
        (&view["status"], &view["cancel"]),
        (&"cancelled".into(), &"stopped".into())
    );
    carries_no_secret("cancel --json", &stdout(&cancelled));

    let listed = sandbox.brigade(&["runs", "--json"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let rows = json_of(&listed);
    let ids: BTreeSet<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, BTreeSet::from([finished.as_str(), going.as_str()]));
    carries_no_secret("runs --json", &stdout(&listed));
}

#[test]
fn a_run_view_has_exactly_its_documented_fields() {
    let documented = BTreeSet::from([
        "id",
        "agent",
        "account",
        "harness",
        "model",
        "effort",
        "access",
        "cwd",
        "worktree",
        "started_at",
        "fell_back_from",
        "waited",
        "harness_session",
    ]);
    let sandbox = Sandbox::new();
    let started = sandbox.brigade(&["run", "--detach", "--json", "sol", "--effort", "high", "go"]);
    assert!(started.status.success(), "{}", stderr(&started));
    let started: serde_json::Value = serde_json::from_slice(&started.stdout).unwrap();
    assert_eq!(keys(&started), BTreeSet::from(["run", "status", "logs"]));
    assert_eq!(
        keys(&started["run"]),
        BTreeSet::from([
            "id",
            "agent",
            "account",
            "harness",
            "model",
            "effort",
            "access",
            "cwd",
            "started_at"
        ])
    );

    // A run in a worktree that moved to another route has the rest.
    sandbox.repo();
    sandbox.user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n");
    let moved = sandbox
        .command(&["run", "opus", "--write", "--worktree", "--json", "build"])
        .env(FAKE_LIMIT, "claude")
        .output()
        .unwrap();
    assert!(moved.status.success(), "{}", stderr(&moved));
    let moved: serde_json::Value = serde_json::from_slice(&moved.stdout).unwrap();
    let run = keys(&moved["run"]);
    assert!(run.is_subset(&documented), "{run:?}");
    assert_eq!(keys(&moved["run"]["worktree"]), BTreeSet::from(["path", "branch"]));
    assert_eq!(
        keys(&moved["run"]["fell_back_from"][0]),
        BTreeSet::from(["agent", "account", "harness", "why", "message"])
    );
    assert_eq!(moved["run"]["fell_back_from"][0]["harness"], "claude");
    assert_eq!(
        keys(&moved),
        BTreeSet::from(["run", "status", "session", "message", "follow_up", "logs", "worktree"])
    );
}

#[test]
fn a_limited_run_says_what_the_limit_is_on_and_when_brigade_tries_it_again() {
    let sandbox = Sandbox::new();
    let view = json_of(&sandbox.hit_limit("agy", &["neon", "--json", "go"]));
    assert_eq!(
        keys(&view),
        BTreeSet::from(["run", "status", "ran", "error", "model", "retry_at", "logs"]),
        "agy gave no reset time, so there's no `until`: {view}"
    );
    assert_eq!(view["status"], "limited", "{view}");
    assert_eq!(view["ran"], true, "{view}");
    assert_eq!(view["model"], view["run"]["model"], "{view}");
    assert!(view["error"].as_str().unwrap().contains("credits"), "{view}");
    assert!(view["retry_at"].is_u64(), "{view}");
    let run_dir = sandbox.run_dir(view["run"]["id"].as_str().unwrap());
    assert_eq!(view["logs"], run_dir.to_str().unwrap());
}

#[test]
fn a_reply_without_a_session_leaves_the_session_out() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
        [[harness]]
        name = "plain"
        program = "muse-code"
        args = ["--model", "{model}"]

        [harness.output]
        format = "text"

        [[account]]
        name = "plain"
        harness = "plain"

        [[account.agent]]
        name = "plain"
        model = "plain-1"
        description = "A CLI that prints only its reply"
        "#,
    );
    let output = sandbox.brigade(&["run", "plain", "--json", "go"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(view["status"], "done", "{view}");
    assert_eq!(keys(&view), BTreeSet::from(["run", "status", "message", "logs"]));
}

#[test]
fn a_reader_that_stops_early_is_no_failure() {
    let sandbox = Sandbox::new();
    for args in [&["agents"][..], &["agents", "--json"], &["runs"], &["capacity"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = sandbox.command(args).stdout(writer).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert_eq!(stderr(&output), "", "{args:?}");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn an_answer_that_cant_be_written_is_a_failure_that_says_so() {
    let sandbox = Sandbox::new();
    let full = fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
    let output = sandbox.command(&["agents"]).stdout(full).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("brigade: can't write to stdout: "),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_harness_that_isnt_installed_is_named() {
    let sandbox = Sandbox::new();
    fs::remove_file(sandbox.root().join("bin/codex")).unwrap();
    // Only the sandbox's, or the machine's own codex would run.
    let output = sandbox
        .command(&["run", "sol", "job"])
        .env("PATH", sandbox.root().join("bin"))
        .output()
        .unwrap();
    assert!(stderr(&output).contains("`codex` isn't on PATH"), "{}", stderr(&output));
}

/// macOS has no such names.
#[cfg(target_os = "linux")]
#[test]
fn a_directory_whose_name_isnt_utf8_is_refused() {
    use std::os::unix::ffi::OsStrExt;
    let sandbox = Sandbox::new();
    let odd = sandbox.root().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    fs::create_dir_all(&odd).unwrap();
    let link = sandbox.root().join("cafe");
    std::os::unix::fs::symlink(&odd, &link).unwrap();

    let there = sandbox
        .command(&["run", "sol", "go"])
        .current_dir(&odd)
        .output()
        .unwrap();
    let led_there = sandbox.brigade(&["run", "sol", "--cwd", link.to_str().unwrap(), "go"]);
    for refused in [there, led_there] {
        assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
        assert!(
            stderr(&refused).ends_with(": its path isn't valid UTF-8\n"),
            "{}",
            stderr(&refused)
        );
    }
    assert_eq!(
        fs::read_dir(sandbox.state().join("runs")).into_iter().flatten().count(),
        0
    );
}
