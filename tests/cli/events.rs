//! The event log, `limit_hit`/`limit_lifted`, `next_event` and the MCP Events extension.

use super::*;

#[test]
fn limits_come_as_events_when_they_hit_and_when_they_lift() {
    let sandbox = Sandbox::new();
    let limited = sandbox.hit_limit("agy", &["neon", "--model", "example-model", "--json", "go"]);
    let limited: serde_json::Value = serde_json::from_slice(&limited.stdout).unwrap();
    let mut mcp = Mcp::start(sandbox.command(&[]));

    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 5 }));
    let events = next["events"].as_array().unwrap();
    let names: Vec<&str> = events.iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["run_finished", "limit_hit"], "{next}");
    assert_eq!(events[0]["data"]["state"], "limited");
    assert!(limited["retry_at"].is_u64(), "{limited}");
    assert_eq!(
        events[1]["data"],
        serde_json::json!({ "account": "agy", "model": "example-model", "message": limited["error"],
            "retry_at": limited["retry_at"] })
    );
    let cursor = next["cursor"].as_str().unwrap().to_string();

    assert!(sandbox.brigade(&["capacity", "--clear", "agy"]).status.success());
    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": cursor, "timeout": 10 }));
    assert_eq!(next["events"][0]["name"], "limit_lifted", "{next}");
    assert_eq!(
        next["events"][0]["data"],
        serde_json::json!({ "account": "agy", "model": "example-model" })
    );

    let polled = mcp.request("events/poll", serde_json::json!({ "name": "limit_hit", "cursor": "0" }));
    assert_eq!(polled["result"]["events"].as_array().unwrap().len(), 1, "{polled}");
    assert_eq!(
        polled["result"]["cursor"], next["cursor"],
        "the cursor passes the other events too"
    );
    let fresh = mcp.request(
        "events/poll",
        serde_json::json!({ "name": "limit_hit", "cursor": null }),
    );
    assert_eq!(fresh["result"]["events"], serde_json::json!([]));
    let unknown = mcp.request("events/poll", serde_json::json!({ "name": "nope", "cursor": null }));
    assert_eq!(unknown["error"]["code"], -32023);
}

#[test]
fn a_used_up_quota_on_a_model_no_route_uses_comes_as_a_limit_event() {
    let sandbox = Sandbox::new();
    let refreshed = sandbox
        .command(&["capacity", "--refresh"])
        .env(FAKE_USED_UP, "agy")
        .output()
        .unwrap();
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));

    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (next, failed) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 1 }));
    assert!(!failed, "{next}");
    let events = next["events"].as_array().unwrap();
    let opus_hit = events
        .iter()
        .find(|e| e["name"] == "limit_hit" && e["data"]["account"] == "agy" && e["data"]["model"] == "claude-opus-5-5");
    let opus_hit = opus_hit.unwrap_or_else(|| panic!("no limit_hit for claude-opus-5-5 in {next}"));
    assert_eq!(opus_hit["data"]["quota"]["name"], "Claude and GPT models");
    assert_eq!(opus_hit["data"]["until"], 1_900_000_000);

    let cursor = next["cursor"].as_str().unwrap().to_string();
    assert!(sandbox.brigade(&["capacity", "--clear", "agy"]).status.success());
    let (lifted, failed) = mcp.call("next_event", serde_json::json!({ "cursor": cursor, "timeout": 5 }));
    assert!(!failed, "{lifted}");
    assert!(
        lifted["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "limit_lifted"
                && e["data"]["account"] == "agy"
                && e["data"]["model"] == "claude-opus-5-5"),
        "{lifted}"
    );
}

#[test]
fn an_unreadable_account_doesnt_stop_other_accounts_limit_events_and_is_reported() {
    let sandbox = Sandbox::new();
    let claude_state = sandbox.root().join("state/brigade/accounts/claude.json");
    fs::create_dir_all(claude_state.parent().unwrap()).unwrap();
    fs::write(&claude_state, "{broken").unwrap();

    sandbox.hit_limit("codex", &["sol", "--no-fallback", "go"]);

    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (next, failed) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 1 }));
    assert!(!failed, "{next}");
    let events = next["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["name"] == "limit_hit" && e["data"]["account"] == "codex"),
        "codex limit_hit was blocked by unreadable claude state: {next}"
    );
    let unreadable = next["unreadable_accounts"]
        .as_array()
        .unwrap_or_else(|| panic!("expected unreadable_accounts in {next}"));
    assert_eq!(unreadable.len(), 1, "{next}");
    assert_eq!(unreadable[0]["account"], "claude");
    assert!(
        unreadable[0]["message"].as_str().unwrap().contains("clear_limits"),
        "{next}"
    );

    let (cleared, failed) = mcp.call("clear_limits", serde_json::json!({ "account": "claude" }));
    assert!(!failed, "{cleared}");
    let (after, failed) = mcp.call("next_event", serde_json::json!({}));
    assert!(!failed, "{after}");
    assert!(after.get("unreadable_accounts").is_none(), "{after}");
}

#[test]
fn a_request_for_events_sees_a_limit_that_changed_since_the_servers_last_look() {
    let sandbox = Sandbox::new();
    let used_up = |minutes: u64, resets_at: u64| Quota {
        name: "codex".into(),
        window: Window::Minutes(minutes),
        used: 1.0,
        resets_at: Some(resets_at),
        covers: Covers::All,
    };
    let (five_hour, weekly) = (used_up(300, now() + 3_600), used_up(10_080, now() + 86_400));
    let read = |quotas: &[&Quota]| {
        edit_account(&sandbox, "codex", |state| {
            state.record_quotas(quotas.iter().copied().cloned().collect(), now())
        });
    };
    let mut mcp = Mcp::start(sandbox.command(&[]));

    read(&[&five_hour]);
    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 0 }));
    assert_eq!(
        next["events"][0]["data"]["until"].as_u64(),
        five_hour.resets_at,
        "{next}"
    );
    // At once, before the server would look again for a request that waits.
    read(&[&five_hour, &weekly]);
    let (next, _) = mcp.call(
        "next_event",
        serde_json::json!({ "cursor": next["cursor"], "timeout": 0 }),
    );
    assert_eq!(next["events"][0]["name"], "limit_hit", "{next}");
    assert_eq!(
        next["events"][0]["data"]["until"].as_u64(),
        weekly.resets_at,
        "the weekly quota now holds the account longest: {next}"
    );

    read(&[]);
    let polled = mcp.request(
        "events/poll",
        serde_json::json!({ "name": "limit_lifted", "cursor": next["cursor"] }),
    );
    assert_eq!(polled["result"]["events"][0]["data"]["account"], "codex", "{polled}");
}

#[test]
fn an_event_stream_pushes_each_event_until_it_is_cancelled() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "events/stream",
        "params": { "name": "run_finished", "cursor": null, "heartbeatMs": 5000 },
    }));
    let active = mcp
        .notification("notifications/events/active", SOON)
        .expect("the stream opened");
    assert_eq!(active["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], 99);

    let run = detach(&sandbox, &["sol", "go"]).id;
    assert!(sandbox.brigade(&["wait", &run]).status.success());
    let event = mcp
        .notification("notifications/events/event", SOON)
        .expect("the run's end was pushed");
    assert_eq!(event["params"]["data"]["run"], run.as_str());
    assert_eq!(event["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], 99);

    mcp.send(serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 99 },
    }));
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(!failed, "{started}");
    let run = started["run"]["id"].as_str().unwrap();
    assert!(sandbox.brigade(&["wait", run]).status.success());
    assert!(
        mcp.notification("notifications/events/event", Duration::from_secs(3))
            .is_none(),
        "a cancelled stream kept pushing"
    );
    assert!(
        mcp.next(Duration::ZERO, |m| m["id"] == 99).is_none(),
        "a cancelled request got a reply"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_cancelled_next_event_stops_waiting() {
    let sandbox = Sandbox::new();
    assert!(sandbox.brigade(&["run", "sol", "go"]).status.success());
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": "0" }));
    let server = PathBuf::from(format!("/proc/{}/io", mcp.child.id()));
    // What the server has read so far. A call that waits reads the event log again every second, and a
    // server nobody asks anything reads nothing.
    let read = || {
        let io = fs::read_to_string(&server).unwrap();
        io.lines().next().unwrap().to_string()
    };

    let waiting = mcp.ask(
        "tools/call",
        serde_json::json!({ "name": "next_event", "arguments": { "cursor": next["cursor"], "timeout": 50 } }),
    );
    mcp.request("ping", serde_json::json!({}));
    let asked = read();
    assert!(eventually(|| read() != asked), "the call doesn't look for events");
    mcp.send(serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": waiting },
    }));
    let is_quiet = || {
        let before = read();
        std::thread::sleep(Duration::from_millis(2500));
        read() == before
    };
    assert!(eventually(is_quiet), "the cancelled call still waits");
    assert!(
        mcp.next(Duration::ZERO, |m| m["id"] == waiting).is_none(),
        "a cancelled request got a reply"
    );
}

#[test]
fn starting_a_run_prunes_week_old_events() {
    let sandbox = Sandbox::new();
    let log = sandbox.root().join("state/brigade/events.jsonl");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let line =
        |id: u32| format!("{{\"id\":{id},\"at\":1000,\"name\":\"limit_lifted\",\"data\":{{\"account\":\"agy\"}}}}\n");
    fs::write(&log, line(1) + &line(2)).unwrap();
    sandbox.brigade(&["run", "sol", "job"]);
    assert!(!fs::read_to_string(&log).unwrap().contains("\"id\":1,"));
}

#[test]
fn runs_prune_drops_week_old_events_and_keeps_younger_ones() {
    let sandbox = Sandbox::new();
    let log = sandbox.root().join("state/brigade/events.jsonl");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let line = |id: u32, at: u64| {
        format!("{{\"id\":{id},\"at\":{at},\"name\":\"limit_lifted\",\"data\":{{\"account\":\"agy\"}}}}\n")
    };
    let day_old = now() - 24 * 60 * 60;
    let young = line(2, day_old) + &line(3, day_old);
    fs::write(&log, line(1, 1000) + &young).unwrap();
    assert!(sandbox.brigade(&["runs", "--prune"]).status.success());
    assert_eq!(fs::read_to_string(&log).unwrap(), young);
}

#[test]
fn events_go_on_after_a_log_line_cut_inside_a_character() {
    let sandbox = Sandbox::new();
    assert!(sandbox.brigade(&["run", "sol", "first"]).status.success());
    let log = sandbox.root().join("state/brigade/events.jsonl");
    let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
    file.write_all(b"{\"id\":2,\"at\":1000,\"name\":\"limit_hit\",\"data\":{\"message\":\"You\xe2\x80")
        .unwrap();

    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "second" }),
    );
    assert!(!failed, "{started}");
    assert_eq!(started["cursor"], "1", "{started}");
    let (next, _) = mcp.call(
        "next_event",
        serde_json::json!({ "cursor": started["cursor"], "timeout": 50 }),
    );
    let events = next["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "the first run's end was logged again: {next}");
    assert_eq!(events[0]["data"]["run"], started["run"]["id"], "{next}");
}

/// Whoever writes to the log has its lock, for as long as pruning takes.
#[test]
fn a_poll_is_answered_while_a_next_event_waits_for_the_logs_lock() {
    let sandbox = Sandbox::new();
    assert!(sandbox.brigade(&["run", "sol", "go"]).status.success());
    let lock = fs::File::open(sandbox.root().join("state/brigade/events.lock")).unwrap();
    let mut mcp = Mcp::start(sandbox.command(&[]));

    lock.lock().unwrap();
    let waiting = mcp.ask(
        "tools/call",
        serde_json::json!({ "name": "next_event", "arguments": { "cursor": "0" } }),
    );
    // The two are answered at once, so more than one poll finds the other waiting.
    for _ in 0..50 {
        let polled = mcp.request(
            "events/poll",
            serde_json::json!({ "name": "run_finished", "cursor": null }),
        );
        assert_eq!(polled["result"]["cursor"], "1", "{polled}");
    }
    assert!(
        mcp.next(Duration::ZERO, |m| m["id"] == waiting).is_none(),
        "it didn't wait for the lock"
    );
    lock.unlock().unwrap();
    let next = mcp
        .next(SOON, |m| m["id"] == waiting)
        .expect("no reply once the lock is free");
    let (next, _) = Mcp::tool_result(&next);
    assert_eq!(next["events"][0]["name"], "run_finished", "{next}");
}

#[test]
fn a_run_starts_while_the_event_log_cant_be_read_and_next_event_says_why() {
    let sandbox = Sandbox::new();
    let log = sandbox.root().join("state/brigade/events.jsonl");
    fs::create_dir_all(&log).unwrap();
    let ran = sandbox.brigade(&["run", "sol", "job"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    let warnings = stderr(&ran);
    let warnings: Vec<&str> = warnings.lines().collect();
    let unread = format!("can't read the event log {}: ", log.display());
    for (warning, what) in warnings
        .iter()
        .zip(["log the runs that finished", "prune the event log"])
    {
        assert!(
            warning.starts_with(&format!("brigade: couldn't {what}: {unread}")),
            "{warnings:?}"
        );
    }
    assert_eq!(warnings.len(), 2, "{warnings:?}");

    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (started, failed) = mcp.call(
        "run",
        serde_json::json!({ "agent": "sol", "cwd": sandbox.work(), "task": "go" }),
    );
    assert!(!failed, "{started}");
    assert!(started.get("cursor").is_none(), "no cursor is right: {started}");
    for arguments in [serde_json::json!({}), serde_json::json!({ "cursor": "0" })] {
        let (refused, failed) = mcp.call("next_event", arguments);
        assert!(failed, "{refused}");
        assert_eq!(refused["error"]["kind"], "state", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(log.to_str().unwrap()), "{message}");
    }
    let polled = mcp.request("events/poll", serde_json::json!({ "name": "limit_hit", "cursor": "0" }));
    assert_eq!(polled["error"]["code"], -32603, "{polled}");
}

#[test]
fn events_list_names_each_event() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let reply = mcp.request("events/list", serde_json::json!({}));
    let names: Vec<&str> = reply["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["run_finished", "limit_hit", "limit_lifted"]);
}

#[test]
fn a_poll_leaves_out_old_events_only_when_asked() {
    let sandbox = Sandbox::new();
    let log = sandbox.root().join("state/brigade/events.jsonl");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let at = now() - 60;
    fs::write(
        &log,
        format!("{{\"id\":1,\"at\":{at},\"name\":\"limit_lifted\",\"data\":{{\"account\":\"agy\"}}}}\n"),
    )
    .unwrap();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let mut found = |params| {
        mcp.request("events/poll", params)["result"]["events"]
            .as_array()
            .unwrap()
            .len()
    };
    assert_eq!(found(serde_json::json!({ "name": "limit_lifted", "cursor": "0" })), 1);
    assert_eq!(
        found(serde_json::json!({ "name": "limit_lifted", "cursor": "0", "maxAgeMs": 1000 })),
        0
    );
}
