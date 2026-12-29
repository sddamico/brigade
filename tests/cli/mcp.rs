//! `brigade mcp`: server lifecycle, roots, tool options, errors and protocol versions.

use super::*;
use std::os::unix::process::CommandExt;

#[test]
fn an_mcp_server_given_only_the_passed_variables_still_refuses_a_run_at_the_depth_cap() {
    let sandbox = Sandbox::new();
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../../plugin/.codex-plugin/plugin.json")).unwrap();
    let passed = &manifest["mcpServers"]["brigade"]["env_vars"];
    let mut worker = sandbox.command(&[]);
    worker.env("BRIGADE_DEPTH", "2");
    // Codex starts an MCP server with HOME, PATH and the variables the plugin
    // names, from the environment of the run that started Codex.
    let mut server = Command::new(brigade());
    server.current_dir(sandbox.work()).env_clear();
    for (name, value) in worker.get_envs() {
        let name = name.to_str().unwrap();
        let passes = ["HOME", "PATH"].contains(&name)
            || name.starts_with("FAKE_")
            || passed.as_array().unwrap().iter().any(|p| p == name);
        if let (true, Some(value)) = (passes, value) {
            server.env(name, value);
        }
    }

    let mut mcp = Mcp::start(server);
    let (refused, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "nested" }),
    );
    assert!(failed, "a depth-2 worker's server started a run: {refused}");
    assert_eq!(refused["error"]["kind"], "too_deep", "{refused}");
}

#[test]
fn the_mcp_clear_limits_tool_is_the_way_out_of_a_state_file_brigade_cant_read() {
    let sandbox = Sandbox::new();
    let file = sandbox.root().join("state/brigade/accounts/agy.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let break_state = || fs::write(&file, unparseable_state()).unwrap();
    break_state();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.request(
        "initialize",
        serde_json::json!({ "protocolVersion": "2025-06-18", "clientInfo": { "name": "codex-mcp-client", "title": "Codex" } }),
    );

    let (unreadable, failed) = mcp.call("agents", serde_json::json!({}));
    assert!(failed, "{unreadable}");
    assert_eq!(unreadable["error"]["kind"], "state");
    let message = unreadable["error"]["message"].as_str().unwrap();
    assert!(
        message.ends_with(
            "The `clear_limits` tool with `\"account\": \"agy\"` replaces it, forgetting the account's limits"
        ),
        "the error names the way out a tool call can take: {message}"
    );
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "neon", "task": "go", "cwd": sandbox.work() }),
    );
    assert!(!failed, "{started}");
    let run = started["run"]["id"].as_str().unwrap();
    let (ended, failed) = mcp.call("wait", serde_json::json!({ "run": run }));
    assert!(!failed, "{ended}");
    assert_eq!(ended["status"], "failed");
    assert_eq!(ended["error"], message, "so does the error of a run it stopped");
    let by_command = sandbox.brigade(&["wait", run, "--json"]);
    let by_command: serde_json::Value = serde_json::from_slice(&by_command.stdout).unwrap();
    assert_eq!(
        by_command["error"],
        message.replace(
            "The `clear_limits` tool with `\"account\": \"agy\"`",
            "`brigade capacity --clear agy`"
        ),
        "the same run read on the command line names the command"
    );
    assert_eq!(
        by_command["unreadable"],
        serde_json::Value::Null,
        "how the run's directory keeps the cause isn't part of the reply"
    );

    let (unknown, failed) = mcp.call("clear_limits", serde_json::json!({ "account": "nope" }));
    assert!(failed, "{unknown}");
    assert_eq!(unknown["error"]["kind"], "no_such_account");
    assert_eq!(
        format!("brigade: {}\n", unknown["error"]["message"].as_str().unwrap()),
        stderr(&sandbox.brigade(&["capacity", "--clear", "nope"])),
        "the tool refuses an unknown account as the command does"
    );

    let (cleared, failed) = mcp.call("clear_limits", serde_json::json!({ "account": "agy" }));
    assert!(!failed, "{cleared}");
    assert_eq!(cleared["cleared"]["outcome"], "replaced");
    assert_eq!(cleared["cleared"]["file"], file.to_str().unwrap());
    let (agents, failed) = mcp.call("agents", serde_json::json!({}));
    assert!(!failed, "{agents}");

    break_state();
    let by_command = sandbox.brigade(&["capacity", "--clear", "agy", "--json"]);
    assert!(by_command.status.success(), "{}", stderr(&by_command));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&by_command.stdout).unwrap(),
        cleared,
        "the command's --json is what the tool returns"
    );
}

#[test]
fn no_mcp_result_or_event_carries_a_routes_env_or_args() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(SECRET_ROSTER);
    let mut server = sandbox.command(&[]);
    server.env(FAKE_LIMIT, "codex").env(FAKE_HOLD, "1");
    let mut mcp = Mcp::start(server);

    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(!failed, "{started}");
    assert_eq!(
        (&started["run"]["agent"], &started["status"]),
        (&"sol".into(), &"running".into())
    );
    carries_no_secret("the run tool", &started.to_string());
    let fell_back = started["run"]["id"].as_str().unwrap().to_string();
    let cursor = started["cursor"].as_str().unwrap().to_string();

    sandbox.release("codex");
    sandbox.release("claude");
    let (reply, failed) = mcp.call("wait", serde_json::json!({ "run": fell_back, "timeout": 30 }));
    assert!(!failed, "{reply}");
    assert_eq!(
        (&reply["run"]["id"], &reply["status"]),
        (&fell_back.as_str().into(), &"done".into())
    );
    assert_eq!(reply["run"]["agent"], "local-claude", "it took the fallback: {reply}");
    carries_no_secret("the wait tool", &reply.to_string());
    sandbox.hold_again("codex");
    sandbox.hold_again("claude");

    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(!failed, "{started}");
    let stopped = started["run"]["id"].as_str().unwrap().to_string();
    let (cancelled, failed) = mcp.call("cancel", serde_json::json!({ "run": stopped }));
    assert!(!failed, "{cancelled}");
    assert_eq!(cancelled["run"]["id"], stopped.as_str(), "{cancelled}");
    assert_eq!(
        (&cancelled["status"], &cancelled["cancel"]),
        (&"cancelled".into(), &"stopped".into())
    );
    carries_no_secret("the cancel tool", &cancelled.to_string());

    let (rows, failed) = mcp.call("runs", serde_json::json!({}));
    assert!(!failed, "{rows}");
    let ids: BTreeSet<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, BTreeSet::from([fell_back.as_str(), stopped.as_str()]));
    carries_no_secret("the runs tool", &rows.to_string());

    let mut cursor = cursor;
    let mut finished = Vec::new();
    let deadline = Instant::now() + SOON;
    while finished.len() < 2 && Instant::now() < deadline {
        let (next, failed) = mcp.call("next_event", serde_json::json!({ "cursor": cursor, "timeout": 10 }));
        assert!(!failed, "{next}");
        for event in next["events"].as_array().unwrap() {
            if event["name"] == "run_finished" {
                carries_no_secret("a run_finished event", &event.to_string());
                finished.push((event["data"]["run"].clone(), event["data"]["state"].clone()));
            }
        }
        cursor = next["cursor"].as_str().unwrap().to_string();
    }
    assert_eq!(
        finished,
        [
            (fell_back.as_str().into(), "done".into()),
            (stopped.as_str().into(), "cancelled".into())
        ]
    );
}

#[test]
fn a_roster_that_stops_loading_is_logged_by_the_server() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("");
    let log = sandbox.root().join("server.stderr");
    let mut command = sandbox.command(&[]);
    command.stderr(fs::File::create(&log).unwrap());
    let mut mcp = Mcp::start(command);
    let (listed, failed) = mcp.call("agents", serde_json::json!({}));
    assert!(!failed, "{listed}");

    sandbox.user_roster("[[broken");
    // next_event reconciles on each poll until its timeout.
    let (reply, failed) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 2 }));
    assert!(!failed, "{reply}");
    mcp.close();
    let stderr = fs::read_to_string(log).unwrap();
    assert_eq!(stderr.matches("config/brigade/roster.toml").count(), 1, "{stderr}");
}

#[test]
fn an_mcp_run_lives_while_its_server_does_and_its_end_comes_as_an_event() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server.env("BRIGADE_LEASE_SECS", MCP_LEASE_SECS).env(FAKE_HOLD, "1");
    let mut mcp = Mcp::start(server);
    let discovered = mcp.request(
        "server/discover",
        serde_json::json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } }),
    );
    assert_eq!(
        discovered["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/events"],
        serde_json::json!({})
    );

    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(!failed, "{started}");
    let run = started["run"]["id"].as_str().unwrap().to_string();
    let cursor = started["cursor"].as_str().unwrap().to_string();
    // Nobody waits on the run, so it's the server that holds it.
    await_renewals(&sandbox, &run, 2);
    sandbox.release("codex");
    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": cursor, "timeout": 50 }));
    let event = &next["events"][0];
    assert_eq!(event["name"], "run_finished", "{next}");
    assert_eq!(event["data"]["run"], run.as_str());
    assert_eq!(event["data"]["state"], "done", "{next}");
    assert!(event["timestamp"].as_str().unwrap().ends_with('Z'), "{event}");
    let (reply, _) = mcp.call("wait", serde_json::json!({ "run": run }));
    assert_eq!(reply["status"], "done");
    assert_eq!(reply["message"], "codex reply");

    sandbox.hold_again("codex");
    let (later, _) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "task": "go", "cwd": sandbox.work().display().to_string() }),
    );
    let later = later["run"]["id"].as_str().unwrap().to_string();
    assert!(
        eventually(|| run_state(&sandbox, &later) == "running"),
        "the second run never started"
    );
    mcp.close();
    sandbox.lapse_lease(&later);
    assert!(
        eventually(|| run_state(&sandbox, &later) == "cancelled"),
        "a run outlived the session that started it"
    );
}

/// As when a host is interrupted or killed, rather than ending its session.
#[test]
fn an_mcp_run_ends_with_its_server_whatever_ended_that() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGKILL] {
        let sandbox = Sandbox::new();
        let mut server = sandbox.command(&[]);
        server.env(FAKE_SLEEP, LONG_SLEEP);
        // A shell has its background jobs ignore SIGINT, and so would a server
        // of tests that run in one.
        unsafe {
            server.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
        let mut mcp = Mcp::start(server);
        let (started, failed) = mcp.call(
            "run",
            serde_json::json!({ "agent": "astra", "cwd": sandbox.work(), "task": "job" }),
        );
        assert!(!failed, "{started}");
        let id = started["run"]["id"].as_str().unwrap();
        let harness = sandbox.harness_pid("codex");
        assert_eq!(unsafe { libc::kill(mcp.child.id() as i32, signal) }, 0);
        assert!(
            eventually(|| mcp.child.try_wait().unwrap().is_some()),
            "the server outlived signal {signal}"
        );
        sandbox.lapse_lease(id);
        assert!(
            eventually(|| run_state(&sandbox, id) == "cancelled"),
            "the run outlived its server's signal {signal}"
        );
        assert!(!is_alive(harness), "the harness outlived its server's signal {signal}");
    }
}

/// As when its worker is killed between recording the outcome and logging it.
#[test]
fn an_mcp_server_logs_the_end_of_a_run_its_worker_didnt_log() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server.env(FAKE_HOLD, "1").env("BRIGADE_LEASE_SECS", MCP_LEASE_SECS);
    let mut mcp = Mcp::start(server);
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "astra", "cwd": sandbox.work(), "task": "job" }),
    );
    assert!(!failed, "{started}");
    let id = started["run"]["id"].as_str().unwrap();
    sandbox.harness_pid("codex");
    let outcome = serde_json::json!({ "status": "done", "message": "all done" });
    write_atomic(&sandbox.run_dir(id).join("result.json"), outcome.to_string().as_bytes()).unwrap();

    let (next, _) = mcp.call(
        "next_event",
        serde_json::json!({ "cursor": started["cursor"], "timeout": 50 }),
    );
    let event = &next["events"][0];
    assert_eq!(
        (&event["name"], &event["data"]["run"], &event["data"]["state"]),
        (&"run_finished".into(), &id.into(), &"done".into()),
        "{next}"
    );
    sandbox.release("codex");
}

#[test]
fn a_cancel_that_cant_reach_the_run_says_why_and_leaves_it_going() {
    let sandbox = Sandbox::new();
    let id = detach_with(&sandbox, &["astra", "job"], &[(FAKE_SLEEP, LONG_SLEEP)]).id;
    let dir = sandbox.run_dir(&id);
    await_pid(&dir.join("harness.pid"));
    let mut mcp = Mcp::start(sandbox.command(&[]));

    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    let (refused, failed) = mcp.call("cancel", serde_json::json!({ "run": id }));
    let output = sandbox.brigade(&["cancel", &id]);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

    assert!(failed, "{refused}");
    assert_eq!(refused["error"]["kind"], "state", "{refused}");
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains(dir.join("cancel").to_str().unwrap()), "{message}");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), format!("brigade: {message}\n"));
    assert_eq!(run_state(&sandbox, &id), "running");
    assert!(sandbox.brigade(&["cancel", &id]).status.success());
}

#[test]
fn an_mcp_run_without_a_cwd_starts_in_the_one_root_its_host_offers() {
    for offer in [RootsOffer::Initialize, RootsOffer::Meta] {
        let sandbox = Sandbox::new();
        let plugin = sandbox.root().join("plugin");
        fs::create_dir_all(&plugin).unwrap();
        let mut server = sandbox.command(&[]);
        server.current_dir(&plugin);
        let mut mcp = Mcp::start(server);
        mcp.offer_roots(offer);

        let go = serde_json::json!({ "agent": "sol", "task": "go" });
        let work = sandbox.work();
        let (started, failed, asked) = mcp.run_in_roots(go.clone(), RootsAnswer::Roots(&[&work]));
        assert!(!failed && asked, "{started}");
        let (ended, _) = mcp.call("wait", serde_json::json!({ "run": started["run"]["id"] }));
        assert_eq!(ended["status"], "done", "{ended}");
        assert_eq!(sandbox.call("codex", "cwd").trim(), work.to_str().unwrap());

        let other = sandbox.root().join("other");
        let (refused, failed, _) = mcp.run_in_roots(go, RootsAnswer::Roots(&[&work, &other]));
        assert!(failed, "{refused}");
        assert_eq!(refused["error"]["kind"], "invalid_arguments", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("`cwd`: ") && message.contains(other.to_str().unwrap()),
            "{message}"
        );
    }
}

#[test]
fn an_absolute_cwd_wins_over_the_hosts_roots_and_a_relative_one_is_refused() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.offer_roots(RootsOffer::Meta);
    let (elsewhere, work) = (sandbox.root().join("elsewhere"), sandbox.work());
    fs::create_dir_all(&elsewhere).unwrap();

    let given = serde_json::json!({ "agent": "sol", "task": "go", "cwd": elsewhere });
    let (started, failed, asked) = mcp.run_in_roots(given, RootsAnswer::Roots(&[&work]));
    assert!(!failed, "{started}");
    assert!(!asked, "the server asked for roots it didn't need");
    let (ended, _) = mcp.call("wait", serde_json::json!({ "run": started["run"]["id"] }));
    assert_eq!(ended["status"], "done", "{ended}");
    assert_eq!(sandbox.call("codex", "cwd").trim(), elsewhere.to_str().unwrap());

    let relative = serde_json::json!({ "agent": "sol", "task": "go", "cwd": "work" });
    let (refused, failed, asked) = mcp.run_in_roots(relative, RootsAnswer::Roots(&[&work]));
    assert!(failed && !asked, "{refused}");
    assert_eq!(refused["error"]["kind"], "invalid_arguments", "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("`cwd`: `work` isn't an absolute path"),
        "{refused}"
    );
}

#[test]
fn an_mcp_run_without_a_cwd_is_refused_when_its_host_offers_no_roots() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    for cwd in [None, Some("")] {
        let mut arguments = serde_json::json!({ "agent": "sol", "task": "go" });
        if let Some(cwd) = cwd {
            arguments["cwd"] = serde_json::json!(cwd);
        }
        let (refused, failed) = mcp.call("run", arguments);
        assert!(failed, "a run started in the server's own directory: {refused}");
        assert_eq!(refused["error"]["kind"], "invalid_arguments", "{refused}");
        assert_eq!(
            refused["error"]["message"],
            "`cwd`: give the absolute path of the directory to run in; without one, brigade runs in the one \
             directory the MCP host names as an MCP root, and it doesn't offer roots"
        );
    }
    assert_eq!(run_rows(&sandbox).len(), 0);
}

#[test]
fn a_host_that_offers_roots_and_doesnt_list_them_is_told_to_pass_a_cwd() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.offer_roots(RootsOffer::Meta);
    for answer in [RootsAnswer::Error, RootsAnswer::Silence] {
        let go = serde_json::json!({ "agent": "sol", "task": "go" });
        let (refused, failed, asked) = mcp.run_in_roots(go, answer);
        assert!(failed && asked, "{refused}");
        assert_eq!(
            refused["error"]["message"],
            "`cwd`: give the absolute path of the directory to run in; without one, brigade runs in the one \
             directory example-host names as an MCP root, and it didn't list them when asked"
        );
    }
    assert_eq!(run_rows(&sandbox).len(), 0);
}

#[test]
fn a_variable_an_mcp_host_held_back_is_named_as_missing_from_its_environment() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"lab\"\nmodels_url = \"$LAB_SERVER/v1/models\"\n\n[[account.agent]]\nname = \"lab-codex\"\nharness = \"codex\"\nmodel = \"$LAB_MODEL\"\ndescription = \"Codex on a lab model\"\n",
    );
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.request(
        "initialize",
        serde_json::json!({ "protocolVersion": "2025-06-18", "clientInfo": { "name": "codex-mcp-client", "title": "Codex" } }),
    );
    let (refused, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "lab-codex", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(failed);
    assert_eq!(
        refused["error"],
        serde_json::json!({
            "kind": "unset_var",
            "message": "`lab-codex` on the lab account needs $LAB_MODEL, which isn't set in the environment Codex \
                        gave brigade's MCP server, so write the value into the roster",
        })
    );
    let (agents, failed) = mcp.call("agents", serde_json::json!({ "refresh": true }));
    assert!(!failed, "{agents}");
    assert_eq!(
        agents["refresh_failures"],
        serde_json::json!([{
            "account": "lab",
            "what": "served_models",
            "kind": "unset_var",
            "message": "couldn't read which models the lab account serves: the lab account's models_url needs \
                        $LAB_SERVER, which isn't set in the environment Codex gave brigade's MCP server, so write \
                        the value into the roster",
        }])
    );
}

#[test]
fn an_mcp_run_takes_every_option_the_command_does() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n\n[fallbacks]\nopus = \"neon\"\n",
    );
    let repo = sandbox.repo();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let record = |started: &serde_json::Value| -> serde_json::Value {
        let dir = sandbox.run_dir(started["run"]["id"].as_str().unwrap());
        serde_json::from_str(&fs::read_to_string(dir.join("run.json")).unwrap()).unwrap()
    };
    let routes = |kept: &serde_json::Value| -> Vec<(String, String)> {
        let route = |route: &serde_json::Value| {
            let name = |key: &str| route[key].as_str().unwrap().to_string();
            (name("agent"), name("account"))
        };
        kept["routes"].as_array().unwrap().iter().map(route).collect()
    };
    let on = |agent: &str, account: &str| (agent.to_string(), account.to_string());

    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({
            "agent": "opus",
            "task": "  apply the fix\n",
            "cwd": repo.display().to_string(),
            "write": true,
            "worktree": true,
            "model": "example-model-30b",
            "effort": "high",
            "account": "agy",
            "fallback": "sol",
            "wait": true,
        }),
    );
    assert!(!failed, "{started}");
    let id = started["run"]["id"].as_str().unwrap();
    let kept = record(&started);
    assert_eq!(
        (
            &kept["asked_model"],
            &kept["asked_effort"],
            &kept["access"],
            &kept["wait"]
        ),
        (
            &"example-model-30b".into(),
            &"high".into(),
            &"write".into(),
            &true.into()
        ),
        "{kept}"
    );
    assert_eq!(kept["worktree"]["branch"], format!("brigade/{id}"), "{kept}");
    assert!(
        kept["cwd"].as_str().unwrap().ends_with(&format!("/{id}")),
        "the run is in its worktree: {kept}"
    );
    assert_eq!(
        routes(&kept),
        [on("opus", "agy"), on("sol", "codex")],
        "the account the call named, not opus's first, then the call's fallback, not the roster's"
    );
    assert_eq!(
        fs::read_to_string(sandbox.run_dir(id).join("task.txt")).unwrap(),
        "apply the fix"
    );

    // The options that can't go with the ones above.
    let (resumed, failed) = mcp.call(
        "run",
        serde_json::json!({
            "agent": "opus",
            "task": "go on",
            "cwd": sandbox.work(),
            "account": "claude",
            "resume": "claude-session",
            "no_fallback": true,
        }),
    );
    assert!(!failed, "{resumed}");
    let kept = record(&resumed);
    assert_eq!(kept["resume"], "claude-session", "{kept}");
    assert_eq!(routes(&kept), [on("opus", "claude")], "no fallback");
    assert_eq!(kept["cwd"], sandbox.work().display().to_string());

    for started in [&started, &resumed] {
        let (ended, _) = mcp.call("wait", serde_json::json!({ "run": started["run"]["id"] }));
        assert_eq!(ended["status"], "done", "{ended}");
    }
}

#[test]
fn a_tool_argument_the_tool_cant_take_is_refused_in_its_result() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let run_with = |extra: serde_json::Value| {
        let mut arguments = serde_json::json!({ "agent": "sol", "task": "go", "cwd": sandbox.work() });
        arguments
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        arguments
    };
    for (extra, named) in [
        (
            serde_json::json!({ "write": "yes" }),
            "invalid type: string \"yes\", expected a boolean",
        ),
        (serde_json::json!({ "bogus_key": 1 }), "unknown field `bogus_key`"),
        (serde_json::json!({ "effort": "extreme" }), "unknown variant `extreme`"),
    ] {
        let (refused, failed) = mcp.call("run", run_with(extra));
        assert!(failed, "{refused}");
        assert_eq!(refused["error"]["kind"], "invalid_arguments", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(named), "{message}");
    }
    let (refused, failed) = mcp.call("next_event", serde_json::json!({ "cursor": "soon" }));
    assert!(failed, "{refused}");
    assert_eq!(refused["error"]["kind"], "invalid_arguments", "{refused}");

    // Arguments that aren't an object aren't a tool call.
    for arguments in [serde_json::json!(["sol", "go", null, true]), serde_json::json!("sol")] {
        let refused = mcp.request(
            "tools/call",
            serde_json::json!({ "name": "run", "arguments": arguments }),
        );
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
    }
    assert_eq!(run_rows(&sandbox).len(), 0, "a refused call started a run");

    let (started, failed) = mcp.call("run", run_with(serde_json::json!({ "model": "", "effort": "" })));
    assert!(!failed, "an empty string is an option left out: {started}");
    let kept = fs::read_to_string(sandbox.run_dir(started["run"]["id"].as_str().unwrap()).join("run.json")).unwrap();
    let kept: serde_json::Value = serde_json::from_str(&kept).unwrap();
    assert_eq!(
        (kept.get("asked_model"), kept.get("asked_effort")),
        (None, None),
        "{kept}"
    );
    let (ended, _) = mcp.call("wait", serde_json::json!({ "run": started["run"]["id"] }));
    assert_eq!(ended["status"], "done", "{ended}");
}

#[test]
fn a_worker_the_mcp_server_started_reads_as_gone_once_it_dies() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server.env(FAKE_SLEEP, LONG_SLEEP);
    let mut mcp = Mcp::start(server);
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "astra", "cwd": sandbox.work(), "task": "job" }),
    );
    assert!(!failed, "{started}");
    let id = started["run"]["id"].as_str().unwrap();
    let harness = sandbox.harness_pid("codex");
    let worker = await_pid(&sandbox.run_dir(id).join("pid"));
    await_pid(&sandbox.run_dir(id).join("harness.pid"));
    assert_eq!(unsafe { libc::killpg(worker, libc::SIGKILL) }, 0);

    // The server is the worker's parent, so it's the one to reap it.
    let (ended, _) = mcp.call("wait", serde_json::json!({ "run": id, "timeout": 10 }));
    assert_eq!(
        ended["status"], "failed",
        "a killed worker still reads as going: {ended}"
    );
    assert!(
        ended["error"]
            .as_str()
            .unwrap()
            .contains("brigade's worker process died before the run finished"),
        "{ended}"
    );
    assert!(
        eventually(|| group_is_gone(harness)),
        "the harness outlived the reaping"
    );
}

#[test]
fn a_cancelled_runs_worker_leaves_no_zombie_in_a_long_session() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server
        .env(FAKE_SLEEP, LONG_SLEEP)
        .env("BRIGADE_LEASE_SECS", MCP_LEASE_SECS);
    let mut mcp = Mcp::start(server);
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "astra", "cwd": sandbox.work(), "task": "job" }),
    );
    assert!(!failed, "{started}");
    let id = started["run"]["id"].as_str().unwrap();
    let worker = await_pid(&sandbox.run_dir(id).join("pid"));
    let (cancelled, failed) = mcp.call("cancel", serde_json::json!({ "run": id }));
    assert!(!failed, "{cancelled}");

    // A zombie can still be signalled, so this tells that its parent has reaped it.
    assert!(
        eventually(|| unsafe { libc::kill(worker, 0) } == -1),
        "the worker is still the server's child"
    );
}

#[test]
fn an_mcp_server_reaps_a_lost_run_and_logs_its_end_without_a_wait() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server
        .env(FAKE_SLEEP, LONG_SLEEP)
        .env("BRIGADE_LEASE_SECS", MCP_LEASE_SECS);
    let mut mcp = Mcp::start(server);
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "astra", "cwd": sandbox.work(), "task": "job" }),
    );
    assert!(!failed, "{started}");
    let (id, cursor) = (started["run"]["id"].clone(), started["cursor"].clone());
    let harness = sandbox.harness_pid("codex");
    kill_worker(&sandbox, id.as_str().unwrap());

    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": cursor, "timeout": 50 }));
    let finished = next["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["name"] == "run_finished")
        .unwrap_or_else(|| panic!("no run_finished: {next}"));
    assert_eq!(
        (&finished["data"]["run"], &finished["data"]["state"]),
        (&id, &"failed".into())
    );
    assert!(
        eventually(|| group_is_gone(harness)),
        "the harness outlived the server's reaping"
    );
}

#[test]
fn an_mcp_server_keeps_a_run_whose_lease_it_couldnt_write_once() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server
        .env(FAKE_SLEEP, LONG_SLEEP)
        .env("BRIGADE_LEASE_SECS", MCP_LEASE_SECS);
    let log = sandbox.root().join("server.stderr");
    server.stderr(fs::File::create(&log).unwrap());
    let mut mcp = Mcp::start(server);
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "astra", "cwd": sandbox.work(), "task": "job" }),
    );
    assert!(!failed, "{started}");
    let id = started["run"]["id"].as_str().unwrap();
    let dir = sandbox.run_dir(id);
    await_pid(&dir.join("harness.pid"));

    // Just renewed, so the lease outlasts the renewal that fails.
    await_renewals(&sandbox, id, 1);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    let failed_to_renew = eventually(|| fs::read_to_string(&log).unwrap().contains("couldn't renew run"));
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(failed_to_renew, "the server never tried to renew the lease");
    await_renewals(&sandbox, id, 1);
    let (view, _) = mcp.call("wait", serde_json::json!({ "run": id, "timeout": 1 }));
    assert_eq!(view["status"], "running", "{view}");
}

#[test]
fn a_slow_reap_doesnt_keep_the_server_from_renewing_its_other_runs() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server
        .env(FAKE_SLEEP, LONG_SLEEP)
        .env("BRIGADE_LEASE_SECS", MCP_LEASE_SECS);
    let mut mcp = Mcp::start(server);
    let mut start = |agent: &str| {
        let (started, failed) = mcp.call(
            "run",
            serde_json::json!({ "agent": agent, "cwd": sandbox.work(), "task": "job" }),
        );
        assert!(!failed, "{started}");
        started["run"]["id"].as_str().unwrap().to_string()
    };
    let (lost, kept) = (start("sol"), start("astra"));
    for run in [&lost, &kept] {
        await_pid(&sandbox.run_dir(run).join("harness.pid"));
    }

    // Another reaper holds the lost run's lock meanwhile.
    let reaping = fs::File::open(sandbox.run_dir(&lost)).unwrap();
    assert_eq!(
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&reaping), libc::LOCK_EX) },
        0
    );
    kill_worker(&sandbox, &lost);
    // The first may come before the server finds the other run lost.
    await_renewals(&sandbox, &kept, 2);
    drop(reaping);
    assert!(
        eventually(|| run_state(&sandbox, &lost) == "failed"),
        "the lost run was never reaped"
    );
    mcp.call("cancel", serde_json::json!({ "run": kept }));
}

#[test]
fn a_run_outlives_its_lease_however_many_calls_wait_on_its_server() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server.env("BRIGADE_LEASE_SECS", MCP_LEASE_SECS).env(FAKE_HOLD, "1");
    let mut mcp = Mcp::start(server);
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(!failed, "{started}");
    let run = started["run"]["id"].as_str().unwrap();
    // More than the Blood port has threads for.
    for _ in 0..300 {
        mcp.ask(
            "tools/call",
            serde_json::json!({ "name": "next_event", "arguments": { "cursor": started["cursor"], "timeout": 50 } }),
        );
    }
    await_renewals(&sandbox, run, 2);
}

#[test]
fn an_mcp_run_a_full_account_holds_starts_out_waiting_with_what_holds_it() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(ONE_SLOT_CODEX);
    let mut server = sandbox.command(&[]);
    server.env(FAKE_SLEEP, LONG_SLEEP);
    let mut mcp = Mcp::start(server);
    let (first, _) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert_eq!(first["status"], "running", "{first}");
    sandbox.harness_pid("codex");

    let (second, _) = mcp.call(
        "run",
        serde_json::json!({ "agent": "astra", "cwd": sandbox.work(), "task": "go" }),
    );
    assert_eq!(second["status"], "waiting", "{second}");
    assert_eq!(
        second["waiting_for"],
        serde_json::json!({ "agent": "astra", "account": "codex", "model": second["run"]["model"], "state": "full", "max_runs": 1 })
    );
    for run in [&first, &second] {
        mcp.call("cancel", serde_json::json!({ "run": run["run"]["id"] }));
    }
}

#[test]
fn every_request_read_before_stdin_closes_is_answered() {
    let sandbox = Sandbox::new();
    let requests = [
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
        serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
        // Would wait 50 seconds, but a closed session ends the wait.
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "next_event", "arguments": { "cursor": "0", "timeout": 50 } },
        }),
    ];
    let input: String = requests.iter().map(|request| format!("{request}\n")).collect();
    let started = Instant::now();
    let output = sandbox.brigade_with_stdin(&["mcp"], &input);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the wait outlived the session"
    );
    let answered: BTreeSet<u64> = stdout(&output)
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["id"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(answered, BTreeSet::from([1, 2, 3]), "{}", stdout(&output));
}

#[test]
fn a_request_for_another_protocol_version_is_refused_with_the_one_supported() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let refused = mcp.request(
        "tools/list",
        serde_json::json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2027-01-01" } }),
    );
    assert_eq!(refused["error"]["code"], -32022, "{refused}");
    assert_eq!(
        refused["error"]["data"],
        serde_json::json!({ "supported": ["2026-07-28"], "requested": "2027-01-01" })
    );
    let listed = mcp.request(
        "tools/list",
        serde_json::json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } }),
    );
    assert!(listed["result"]["tools"].is_array(), "{listed}");
}

#[test]
fn a_tool_error_names_its_kind() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
        [[catalog]]
        name = "spare"
        description = "A test agent"
        models = { claude = "example-model-30b" }
        "#,
    );
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.request(
        "initialize",
        serde_json::json!({ "protocolVersion": "2025-06-18", "clientInfo": { "name": "example-host" } }),
    );
    let (not_offered, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "spare", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(failed, "{not_offered}");
    assert_eq!(
        not_offered["error"],
        serde_json::json!({
            "kind": "not_offered",
            "message": "no account offers `spare`; the catalog has it for claude, so declare an account in your \
                        roster with `harness = \"claude\"` and `agents = [\"spare\"]`",
        })
    );
    let (unknown, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "gpt", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(failed, "{unknown}");
    assert_eq!(unknown["error"]["kind"], "no_such_agent");
    let built_in = roster_file::built_in();
    let names: Vec<&str> = built_in.names().into_iter().map(|name| name.as_str()).collect();
    let names = names.join(", ");
    assert_eq!(
        unknown["error"]["message"],
        format!("no agent `gpt` in the roster; try one of: {names}")
    );

    let (no_run, failed) = mcp.call("wait", serde_json::json!({ "run": "sol-000000" }));
    assert!(failed, "{no_run}");
    assert_eq!(
        no_run["error"],
        serde_json::json!({
            "kind": "no_such_run",
            "message": "there's no run `sol-000000`; the `runs` tool lists them, and finished runs are deleted after 7 days",
        })
    );
    assert_eq!(
        stderr(&sandbox.brigade(&["wait", "sol-000000"])),
        "brigade: there's no run `sol-000000`; `brigade runs` lists them, and finished runs are deleted after 7 days\n"
    );

    sandbox.user_roster("[[account]]\nname = \"agy\"\ndisabled_agents = [\"carbon\"]\n");
    let (turned_off, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "carbon", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(failed, "{turned_off}");
    assert_eq!(
        turned_off["error"]["kind"], "turned_off",
        "not one an account could offer: {turned_off}"
    );

    sandbox.user_roster("[[broken");
    let (broken, failed) = mcp.call("agents", serde_json::json!({}));
    assert!(failed, "{broken}");
    assert_eq!(broken["error"]["kind"], "roster_not_toml");
}

#[test]
fn the_server_speaks_the_version_its_host_asked_for() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let reply = mcp.request("initialize", serde_json::json!({ "protocolVersion": "2025-06-18" }));
    assert_eq!(reply["result"]["protocolVersion"], "2025-06-18", "{reply}");
}
