//! Account and model limits, quotas, backoff, probes, `capacity` and `agents`.

use super::*;

#[test]
fn a_usage_limit_is_its_own_outcome() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "sol", "--json", "go"])
        .env(FAKE_LIMIT, "codex")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    let value = json_of(&output);
    assert_eq!(value["status"], "limited");
    let error = value["error"].as_str().unwrap();
    assert!(error.starts_with("You’ve hit your usage limit."), "{error}");
    assert!(error.ends_with("try again at Nov 14th, 2030 7:50 AM."), "{error}");

    let json = sandbox
        .command(&["run", "neon", "--json", "go"])
        .env(FAKE_LIMIT, "agy")
        .output()
        .unwrap();
    assert_eq!(json.status.code(), Some(4));
    let value: serde_json::Value = serde_json::from_str(&stdout(&json)).unwrap();
    assert_eq!(value["status"], "limited");
    assert_eq!(value["error"], "Your AI credits balance is too low to continue.");
}

fn built_in_account_agents(account: &str) -> String {
    let roster = roster_file::built_in();
    roster
        .routes_on(&roster.find_account(account).unwrap().name)
        .iter()
        .map(|route| route.agent.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
fn a_limited_account_is_remembered_so_the_next_run_spends_no_call() {
    let sandbox = Sandbox::new();
    let limited = sandbox
        .command(&["run", "sol", "--json", "go"])
        .env(FAKE_LIMIT, "codex")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    let limited = json_of(&limited);
    assert_eq!(limited["ran"], true, "{limited}");
    assert_eq!(limited["until"].as_u64(), stored_reset(&sandbox, "codex"));

    // A ChatGPT plan's limit covers every model on it.
    let again = sandbox.brigade(&["run", "astra", "--json", "go"]);
    assert_eq!(again.status.code(), Some(4));
    let again = json_of(&again);
    assert_eq!(again["ran"], false, "{again}");
    assert_eq!(
        (&again["error"], &again["until"]),
        (&limited["error"], &limited["until"]),
        "{again}"
    );
    assert_eq!(calls(&sandbox, "codex"), 1, "the second run never called codex");

    let codex = &account_json(&sandbox, "codex");
    assert_eq!(codex["state"], "limited");
    assert_eq!(codex["limit"]["until"].as_u64(), stored_reset(&sandbox, "codex"));

    let cleared = sandbox.brigade(&["capacity", "--clear", "codex"]);
    assert_eq!(stdout(&cleared), "forgot 1 limit on the codex account\n");
    assert!(sandbox.brigade(&["run", "sol", "go"]).status.success());
    assert_eq!(calls(&sandbox, "codex"), 2);

    let traversal = sandbox.brigade(&["capacity", "--clear", "../../victim"]);
    assert!(
        stderr(&traversal).contains("there's no account `../../victim`"),
        "{}",
        stderr(&traversal)
    );
    assert!(!sandbox.root().join("state/victim.json").exists());
}

#[test]
fn an_agy_limit_is_on_its_model_alone() {
    let sandbox = Sandbox::new();
    let roster = sandbox.roster();
    let model = &roster.find_agent("neon").unwrap().routes.first.model;
    let limited = sandbox
        .command(&["run", "neon", "go"])
        .env(FAKE_LIMIT, "agy")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    assert!(
        stderr(&limited).contains(&format!("lets one run try {model} on the agy account again after")),
        "{}",
        stderr(&limited)
    );
    assert!(
        sandbox.brigade(&["run", "helium", "go"]).status.success(),
        "helium's model isn't limited"
    );

    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    let names: Vec<&str> = roster
        .routes_on(&roster.find_account("agy").unwrap().name)
        .iter()
        .map(|route| route.agent.as_str())
        .collect();
    let names = names.join(", ");
    assert!(
        capacity.contains(&format!("agy ({names}): free, 0 running")),
        "{capacity}"
    );
    assert!(
        capacity.contains(&format!("  neon ({model}): limited, tries again after ")),
        "{capacity}"
    );
    let agy = &account_json(&sandbox, "agy");
    let neon = agy["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "neon")
        .unwrap();
    assert_eq!((&agy["state"], &neon["state"]), (&"free".into(), &"limited".into()));
}

#[test]
fn an_agy_limit_with_no_reset_time_holds_until_the_used_up_quota_covering_its_model_resets() {
    let sandbox = Sandbox::new();
    let model = sandbox.roster().find_agent("neon").unwrap().routes.first.model.clone();
    let limited = sandbox
        .command(&["run", "neon", "--no-fallback", "--json", "go"])
        .env(FAKE_LIMIT, "agy")
        .env(FAKE_USED_UP, "agy")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4), "{}", stderr(&limited));
    let limited = json_of(&limited);
    assert_eq!(
        (&limited["error"], &limited["model"], &limited["until"]),
        (
            &"Your AI credits balance is too low to continue.".into(),
            &model.as_str().into(),
            &1_900_000_000.into()
        ),
        "{limited}"
    );
    assert!(limited.get("retry_at").is_none(), "{limited}");

    // The quota covers helium's model too, so helium is held without a call.
    let held = sandbox.brigade(&["run", "helium", "--no-fallback", "go"]);
    assert_eq!(held.status.code(), Some(4), "{}", stderr(&held));
    assert!(
        stderr(&held).contains("on the agy account is limited until 2030-03-17 13:46 EDT"),
        "{}",
        stderr(&held)
    );
    assert_eq!(calls(&sandbox, "agy"), 1);
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(&format!(
            "  neon ({model}): limited until 2030-03-17 13:46 EDT: Gemini Models, weekly is used up"
        )),
        "{capacity}"
    );

    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 5 }));
    let hit = next["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "limit_hit" && e["data"]["model"] == model.as_str())
        .unwrap_or_else(|| panic!("no limit_hit on {model}: {next}"));
    assert_eq!(hit["data"]["until"], 1_900_000_000, "{hit}");
    assert_eq!(hit["data"]["quota"]["name"], "Gemini Models", "{hit}");
}

#[test]
fn a_run_waiting_on_an_agy_limit_with_no_reset_time_waits_for_the_used_up_quotas_reset() {
    let sandbox = Sandbox::new();
    let run = detach_with(
        &sandbox,
        &["neon", "--no-fallback", "--wait", "go"],
        &[(FAKE_LIMIT, "agy"), (FAKE_USED_UP, "agy")],
    )
    .id;
    assert!(
        eventually(|| { calls(&sandbox, "agy") == 1 && run_state(&sandbox, &run) == "waiting" }),
        "the run never went back to waiting on its limit"
    );
    let view = json_of(&sandbox.brigade(&["wait", &run, "--json", "--timeout", "1"]));
    assert_eq!(view["status"], "waiting", "{view}");
    assert_eq!(view["waiting_for"]["limit"]["until"], 1_900_000_000, "{view}");
    let waited = sandbox.brigade(&["wait", &run, "--timeout", "1"]);
    assert!(
        stdout(&waited).contains("on the agy account, which is limited until 2030-03-17 13:46 EDT;"),
        "{}",
        stdout(&waited)
    );
    assert!(sandbox.brigade(&["cancel", &run]).status.success());
}

/// Has neon's model on an agy limit with no reset time, hit a minute ago,
/// whose used-up quota resets at `resets_at`.
fn back_off_over_a_quota(sandbox: &Sandbox, resets_at: u64) {
    let model = &sandbox.roster().find_agent("neon").unwrap().routes.first.model.clone();
    edit_account(sandbox, "agy", |state| {
        let hit_at = now() - 60;
        state.record_limit(&Scope::Model(model.clone()), "credits too low", None, hit_at);
        let used_up = Quota {
            name: "Gemini Models".into(),
            window: Window::Named("5h".into()),
            used: 1.0,
            resets_at: Some(resets_at),
            covers: Covers::Models(vec![model.clone()]),
        };
        state.record_quotas(vec![used_up], hit_at);
    });
}

/// How many times brigade read agy's usage.
fn agy_usage_reads(sandbox: &Sandbox) -> usize {
    fs::read_to_string(sandbox.root().join("calls/agy/usage-reads"))
        .unwrap_or_default()
        .lines()
        .count()
}

#[test]
fn runs_waiting_out_a_backoff_start_once_the_quota_behind_it_resets_on_one_read_of_the_usage() {
    let sandbox = Sandbox::new();
    back_off_over_a_quota(&sandbox, now() + 1_000);
    let runs: Vec<String> = (0..3)
        .map(|_| detach(&sandbox, &["neon", "--no-fallback", "--wait", "go"]).id)
        .collect();
    for run in &runs {
        await_look(&sandbox, run);
    }
    assert_eq!(agy_usage_reads(&sandbox), 0, "the quota hasn't reset yet");

    // The backoff has most of half an hour to go.
    edit_account(&sandbox, "agy", |state| {
        for quota in &mut state.quotas.as_mut().unwrap().quotas {
            quota.resets_at = Some(now() - 1);
        }
    });
    for run in &runs {
        let waited = sandbox.brigade(&["wait", run, "--json"]);
        assert!(waited.status.success(), "{}", stderr(&waited));
        let view = json_of(&waited);
        assert_eq!(view["run"]["waited"]["on"], "limit_reset", "{view}");
    }
    assert_eq!(agy_usage_reads(&sandbox), 1);
}

#[test]
fn a_run_that_cant_read_the_usage_waits_the_backoff_out_and_doesnt_keep_asking() {
    let sandbox = Sandbox::new();
    back_off_over_a_quota(&sandbox, now() - 1);
    sandbox.stand_in(
        "agy",
        "mkdir -p \"$FAKE_LOG/agy\"; echo read >> \"$FAKE_LOG/agy/usage-reads\"; echo 'not signed in' >&2; exit 1\n",
    );
    let run = detach(&sandbox, &["neon", "--no-fallback", "--wait", "go"]).id;
    let log = sandbox.run_dir(&run).join("worker.log");
    assert!(
        eventually(|| fs::read_to_string(&log)
            .is_ok_and(|text| text.contains("couldn't read the agy account's usage: `agy` failed: not signed in"))),
        "{:?}",
        fs::read_to_string(&log)
    );
    // Longer than it takes to look at its routes again.
    let view = json_of(&sandbox.brigade(&["wait", &run, "--json", "--timeout", "5"]));
    assert_eq!(view["status"], "waiting", "{view}");
    assert!(view["waiting_for"]["limit"]["retry_at"].is_u64(), "{view}");
    assert_eq!(agy_usage_reads(&sandbox), 1);
    assert!(sandbox.brigade(&["cancel", &run]).status.success());
}

#[test]
fn a_claude_limit_with_no_reset_time_it_can_use_holds_until_a_used_up_quota_resets() {
    let sandbox = Sandbox::new();
    // The message's reset names a zone other than the machine's, so brigade can't use it.
    let limited = sandbox
        .command(&["run", "opus", "--no-fallback", "--json", "go"])
        .env("TZ", "Europe/London")
        .env(FAKE_CASE, "message-limited")
        .env(FAKE_USED_UP, "claude")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4), "{}", stderr(&limited));
    let limited = json_of(&limited);
    let claude = account_json(&sandbox, "claude");
    let weekly = &claude["quotas"][0];
    assert_eq!(weekly["name"], "Current week (all models)", "{claude}");
    assert!(weekly["resets_at"].is_u64(), "{claude}");
    assert_eq!(limited["until"], weekly["resets_at"], "{limited}");
    assert!(
        limited.get("model").is_none(),
        "the quota covers every model: {limited}"
    );
    assert_eq!(claude["limit"]["until"], weekly["resets_at"], "{claude}");
}

#[test]
fn an_agy_limit_under_an_effort_suffixed_model_id_holds_the_model_at_every_effort() {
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
    sandbox.hit_limit("agy", &["helium", "--model", &low, "go"]);
    let high = format!("{model}-high");
    for asked in [&[][..], &["--model", high.as_str()][..]] {
        let args = [&["run", "helium", "--no-fallback"][..], asked, &["go"]].concat();
        let held = sandbox.brigade(&args);
        assert_eq!(held.status.code(), Some(4), "{asked:?}: {}", stderr(&held));
    }
    assert_eq!(calls(&sandbox, "agy"), 1, "only the first run called agy");
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(&format!("  helium ({model}): limited, tries again after ")),
        "{capacity}"
    );
    assert!(!capacity.contains(&low), "{capacity}");
}

#[test]
fn a_models_own_limit_outlasts_a_shorter_account_limit_in_capacity_agents_and_the_run() {
    let sandbox = Sandbox::new();
    let roster = roster_file::built_in();
    let model = &roster.find_agent("opus").unwrap().routes.first.model;
    let on_opus = sandbox
        .command(&["run", "opus", "go"])
        .env(FAKE_CASE, "model-limited")
        .output()
        .unwrap();
    assert_eq!(on_opus.status.code(), Some(4), "{}", stderr(&on_opus));
    let account_reset = now() + 3600;
    sandbox.hit_limit_with(
        "claude",
        &["sonnet", "go"],
        &[(FAKE_RESETS_AT, &account_reset.to_string())],
    );
    let Reset::At(opus_reset) = account_state(&sandbox, "claude").models[model].reset else {
        panic!("Claude Code said when the model's limit resets")
    };
    assert!(opus_reset > account_reset);

    let claude = account_json(&sandbox, "claude");
    let limit_on = |agent: &str| {
        let agents = claude["agents"].as_array().unwrap();
        agents.iter().find(|a| a["name"] == agent).unwrap()["limit"].clone()
    };
    assert_eq!(claude["limit"]["until"], account_reset, "{claude}");
    assert_eq!(limit_on("sonnet")["until"], account_reset, "{claude}");
    assert_eq!(limit_on("opus")["until"], opus_reset, "{claude}");
    assert_eq!(limit_on("opus")["model"], model.as_str(), "{claude}");
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(&format!("  opus ({model}): limited until 2030-03-17 13:46 EDT: ")),
        "{capacity}"
    );

    let route = &agent_json(&sandbox, "opus")["routes"][0];
    assert_eq!(route["limit"]["until"], opus_reset, "{route}");
    let run = json_of(&sandbox.brigade(&["run", "opus", "--json", "go"]));
    assert_eq!((&run["status"], &run["ran"]), (&"limited".into(), &false.into()));
    assert_eq!(run["until"], opus_reset, "{run}");
    assert_eq!(run["model"], model.as_str(), "{run}");
}

#[test]
fn a_limited_reply_says_other_models_may_be_free_only_while_the_account_isnt_limited() {
    let sandbox = Sandbox::new();
    let model = roster_file::built_in()
        .find_agent("opus")
        .unwrap()
        .routes
        .first
        .model
        .clone();
    let on_opus = sandbox
        .command(&["run", "opus", "go"])
        .env(FAKE_CASE, "model-limited")
        .output()
        .unwrap();
    assert!(
        stderr(&on_opus).contains(&format!(
            "[brigade] runs on {model} share this limit, though other models on the claude account may not, so "
        )),
        "{}",
        stderr(&on_opus)
    );
    sandbox.hit_limit_with(
        "claude",
        &["sonnet", "go"],
        &[(FAKE_RESETS_AT, &(now() + 3600).to_string())],
    );

    let held = stderr(&sandbox.brigade(&["run", "opus", "go"]));
    assert!(
        held.contains(&format!(
            "[brigade] runs on {model} share this limit, and the whole claude account is limited too, so "
        )),
        "{held}"
    );
}

/// The account's state, as brigade stored it.
/// The reset time stored with the limit on the whole account.
fn stored_reset(sandbox: &Sandbox, account: &str) -> Option<u64> {
    match account_state(sandbox, account).limit?.reset {
        Reset::At(at) => Some(at),
        Reset::Backoff { .. } => None,
    }
}

#[test]
fn a_codex_limit_for_one_model_holds_that_model_alone() {
    let sandbox = Sandbox::new();
    let roster = roster_file::built_in();
    let model = &roster.find_agent("sol").unwrap().routes.first.model;
    let limited = sandbox
        .command(&["run", "sol", "go"])
        .env(FAKE_CASE, "model-limited")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    assert!(
        stderr(&limited).contains(&format!(
            "[brigade] {model} on the codex account is limited until 2030-11-14 07:50"
        )),
        "{}",
        stderr(&limited)
    );

    assert!(
        sandbox.brigade(&["run", "astra", "go"]).status.success(),
        "astra's model isn't limited"
    );
    let again = sandbox.brigade(&["run", "sol", "go"]);
    assert_eq!(again.status.code(), Some(4));
    assert_eq!(calls(&sandbox, "codex"), 2, "sol's second run never called codex");
}

#[test]
fn claude_reports_usage_and_the_reset_in_its_stream() {
    let sandbox = Sandbox::new();
    assert!(sandbox.brigade(&["run", "opus", "go"]).status.success());
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    let names = built_in_account_agents("claude");
    assert!(
        capacity.contains(&format!("claude ({names}): free, 0 running")),
        "{capacity}"
    );
    assert!(
        capacity.contains("  weekly window: 82% used, resets 2030-03-17"),
        "{capacity}"
    );

    let limited = sandbox.hit_limit_with("claude", &["opus", "go"], &[(FAKE_RESETS_AT, "1900000000")]);
    assert!(
        stderr(&limited).contains("[brigade] the claude account is limited until 2030-03-17"),
        "{}",
        stderr(&limited)
    );
}

#[test]
fn a_run_that_started_before_a_limit_leaves_the_limit_and_its_usage_reading() {
    let sandbox = Sandbox::new();
    let early = detach_with(&sandbox, &["opus", "go"], &[(FAKE_HOLD, "1")]).id;
    sandbox.harness_pid("claude");
    sandbox.hit_limit("claude", &["sonnet", "go"]);
    let hit = account_state(&sandbox, "claude");
    assert!(hit.limit.is_some(), "{hit:?}");

    // The opus run was let through before the limit hit, and gets through.
    sandbox.release("claude");
    let done = sandbox.brigade(&["wait", &early]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(
        account_state(&sandbox, "claude"),
        hit,
        "it says nothing about a limit that hit after it started, and its usage reading is the older one"
    );
}

#[test]
fn wait_holds_a_run_until_its_accounts_limit_resets() {
    let sandbox = Sandbox::new();
    let in_an_hour = (now() + 3600).to_string();
    sandbox.hit_limit_with("claude", &["opus", "go"], &[(FAKE_RESETS_AT, &in_an_hour)]);

    let refused = sandbox.brigade(&["run", "opus", "go"]);
    assert_eq!(refused.status.code(), Some(4), "without --wait it ends at once");

    let run = detach(&sandbox, &["opus", "--wait", "go"]).id;
    await_look(&sandbox, &run);
    let view = json_of(&sandbox.brigade(&["wait", &run, "--json", "--timeout", "0"]));
    assert_eq!(view["waiting_for"]["state"], "limited", "{view}");
    assert_eq!(calls(&sandbox, "claude"), 1, "it waits for the reset");
    pass_reset(&sandbox, "claude");
    let waited = sandbox.brigade(&["wait", &run, "--json"]);
    assert!(waited.status.success(), "{}", stderr(&waited));
    let view = json_of(&waited);
    assert_eq!(view["run"]["waited"]["on"], "limit_reset", "{view}");
    assert_eq!(calls(&sandbox, "claude"), 2);
}

#[test]
fn a_full_account_holds_runs_until_a_slot_frees() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(ONE_SLOT_CODEX);
    let first = detach_with(&sandbox, &["sol", "go"], &[(FAKE_HOLD, "1")]).id;
    sandbox.harness_pid("codex");
    let second = detach(&sandbox, &["astra", "go"]).id;

    let early = sandbox.brigade(&["wait", &second, "--timeout", "1"]);
    assert_eq!(early.status.code(), Some(3));
    assert!(
        stdout(&early).contains(&format!(
            "run {second} is still waiting for the codex account, which is already running as many as it takes (1)"
        )),
        "{}",
        stdout(&early)
    );
    let waiting = stdout(&sandbox.brigade(&["runs", "--state", "waiting"]));
    assert!(
        waiting.lines().any(|row| row
            .split_whitespace()
            .take(4)
            .eq([second.as_str(), "astra", "codex", "waiting"])),
        "{waiting}"
    );
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains("codex (sol, astra): full, 1 of 1 runs going, 1 waiting"),
        "{capacity}"
    );
    let agents = stdout(&sandbox.brigade(&["agents"]));
    let roster = roster_file::built_in();
    let sol = roster.find_agent("sol").unwrap();
    let route = &sol.routes.first;
    assert!(
        agents.contains(&format!(
            "sol (standard): {}. Best for {}.",
            sol.description,
            sol.best_for.as_deref().unwrap()
        )) && agents.contains(&format!(
            "  codex account: Codex ({}, the harness's default effort, from ",
            route.model
        )),
        "{agents}"
    );
    assert!(agents.contains("): full, 1 of 1 runs going\n"), "{agents}");
    let sol = agent_json(&sandbox, "sol");
    assert_eq!(sol["free"], false);
    assert_eq!(sol["routes"][0]["state"], "full");
    assert_eq!(sol["routes"][0]["running"], 1);

    sandbox.release("codex");
    assert!(sandbox.brigade(&["wait", &first]).status.success());
    let done = sandbox.brigade(&["wait", &second]);
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(calls(&sandbox, "codex"), 2);
}

#[test]
fn a_run_waiting_for_a_slot_is_cancelled_once_the_roster_turns_off_all_it_could_run_on() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(ONE_SLOT_CODEX);
    let first = detach_with(&sandbox, &["sol", "go"], &[(FAKE_HOLD, "1")]).id;
    sandbox.harness_pid("codex");
    let second = detach(&sandbox, &["astra", "go"]).id;
    view_once(&sandbox, &second, |view| view["waiting_for"]["state"] == "full");
    sandbox.user_roster(&format!("{ONE_SLOT_CODEX}disabled_agents = [\"astra\"]\n"));

    let view = json_of(&sandbox.brigade(&["wait", &second, "--json"]));
    let file = sandbox.user_roster_file();
    assert_eq!(view["status"], "cancelled", "{view}");
    assert_eq!(
        view["reason"],
        serde_json::json!({
            "kind": "turned_off",
            "routes": [{ "agent": "astra", "account": "codex", "key": "disabled_agents", "file": file }],
        }),
        "{view}"
    );
    let waited = stderr(&sandbox.brigade(&["wait", &second]));
    assert!(
        waited.contains(&format!(
            "[brigade] run {second} was cancelled because the roster turned off astra on the codex account, all it \
             could run on, by `disabled_agents` on account `codex` in {}\n",
            file.display()
        )),
        "{waited}"
    );
    sandbox.release("codex");
    let done = sandbox.brigade(&["wait", &first]);
    assert!(
        done.status.success(),
        "a run already going carries on: {}",
        stderr(&done)
    );
    assert_eq!(calls(&sandbox, "codex"), 1, "astra never ran");
}

#[test]
fn a_foreground_run_that_waits_says_what_holds_it() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(ONE_SLOT_CODEX);
    // sol takes the only slot, then hits a limit on the account.
    detach_with(&sandbox, &["sol", "go"], &[(FAKE_HOLD, "1"), (FAKE_LIMIT, "codex")]);
    sandbox.harness_pid("codex");
    let mut child = sandbox
        .command(&["run", "astra", "--wait", "go"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (send, lines) = mpsc::channel();
    let err = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        use std::io::BufRead;
        let mut all = Vec::new();
        for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
            let _ = send.send(line.clone());
            all.push(line);
        }
        all
    });
    for _ in 0..2 {
        lines.recv_timeout(SOON).expect("a line on what holds the run");
        sandbox.release("codex");
    }
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    assert_eq!(child.wait().unwrap().code(), Some(130));
    let said = reader.join().unwrap();
    let id = said[0].split(' ').nth(2).unwrap();
    assert_eq!(
        said[..2],
        [
            format!(
                "[brigade] run {id} is waiting for the codex account, which is already running as many as it takes (1)"
            ),
            format!("[brigade] run {id} is waiting for the codex account, which is limited until 2030-11-14 07:50 EST"),
        ],
        "once for what holds it, and again when that changes: {said:?}"
    );
    assert!(
        said[2].starts_with(&format!("[brigade] run {id} was cancelled")),
        "{said:?}"
    );
}

#[test]
fn agents_json_has_the_description_on_the_agent_and_the_product_on_the_route() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[catalog]]
name = "opus"
description = "Test agent offered through two harnesses"
models = { claude = "example-claude-model", agy = "example-agy-model" }

[[account]]
name = "agy"
harness = "agy"
agents = ["neon", "helium", "opus"]
"#,
    );

    let opus = agent_json(&sandbox, "opus");
    assert_eq!(opus["description"], "Test agent offered through two harnesses");
    let routes = opus["routes"].as_array().unwrap();
    let products: Vec<_> = routes
        .iter()
        .map(|route| (route["account"].as_str().unwrap(), route["product"].as_str().unwrap()))
        .collect();
    assert_eq!(products, [("claude", "Claude Code"), ("agy", "Antigravity")]);
    assert!(
        routes.iter().all(|route| route.get("description").is_none()),
        "a route has no description of its own: {opus}"
    );

    let listed = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        listed.contains(
            "opus: Test agent offered through two harnesses.\n  claude account: Claude Code (example-claude-model, "
        ) && listed.contains("\n  agy account: Antigravity (example-agy-model, "),
        "{listed}"
    );
}

#[test]
fn capacity_and_agents_show_a_probed_route_as_probing() {
    let sandbox = Sandbox::new();
    let roster = sandbox.roster();
    let model = &roster.find_agent("neon").unwrap().routes.first.model;
    sandbox.hit_limit("agy", &["neon", "go"]);
    run_out_backoffs(&sandbox, "agy", None);

    let probe = detach_with(&sandbox, &["neon", "go"], &[(FAKE_SLEEP, LONG_SLEEP)]).id;
    // It reads as running from just before the limit names it as the probe.
    await_calls(&sandbox, "agy", 2);

    let neon = agent_json(&sandbox, "neon");
    let route = &neon["routes"][0];
    assert_eq!(route["account"], "agy");
    assert_eq!(route["state"], "probing", "{neon}");
    assert_eq!(
        (&route["limit"]["probe"], &route["limit"]["model"]),
        (&probe.as_str().into(), &model.as_str().into()),
        "{neon}"
    );
    assert_eq!(neon["free"], false, "{neon}");
    let agents = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        agents.contains(&format!("): probing, run {probe} is trying it now: ")),
        "{agents}"
    );
    let agy = &account_json(&sandbox, "agy");
    let agent = agy["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "neon")
        .unwrap();
    assert_eq!(
        (&agent["state"], &agent["limit"]["probe"]),
        (&"probing".into(), &probe.as_str().into()),
        "{agy}"
    );
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(&format!("  neon ({model}): probing, run {probe} is trying it now: ")),
        "{capacity}"
    );

    let held = sandbox.brigade(&["run", "neon", "--json", "go"]);
    assert_eq!(held.status.code(), Some(4));
    let held: serde_json::Value = serde_json::from_slice(&held.stdout).unwrap();
    assert_eq!(
        (&held["status"], &held["ran"]),
        (&"limited".into(), &false.into()),
        "{held}"
    );
    assert_eq!(held["probe"], probe.as_str(), "{held}");
    assert_eq!(
        held["retry_at"],
        serde_json::Value::Null,
        "its retry time is already past: {held}"
    );
    let held = sandbox.brigade(&["run", "neon", "go"]);
    assert!(
        stderr(&held).contains(&format!(
            "[brigade] run {probe} is trying {model} on the agy account now, and brigade holds other runs until it \
             ends\n"
        )),
        "{}",
        stderr(&held)
    );

    let waiting = detach(&sandbox, &["neon", "--wait", "go"]).id;
    let waited = sandbox.brigade(&["wait", &waiting, "--timeout", "0"]);
    assert_eq!(waited.status.code(), Some(3));
    assert!(
        stdout(&waited).contains(&format!(
            "is still waiting for {model} on the agy account, which is probing while run {probe} tries its limit"
        )),
        "{}",
        stdout(&waited)
    );
    assert_eq!(calls(&sandbox, "agy"), 2, "only the probe called agy");
    assert!(sandbox.brigade(&["cancel", &waiting]).status.success());
    assert!(sandbox.brigade(&["cancel", &probe]).status.success());
}

#[test]
fn capacity_json_has_no_backoff_internals() {
    let sandbox = Sandbox::new();
    let roster = sandbox.roster();
    let model = &roster.find_agent("neon").unwrap().routes.first.model;
    sandbox.hit_limit("agy", &["neon", "go"]);
    let Reset::Backoff { retry_at, .. } = account_state(&sandbox, "agy").models[model].reset else {
        panic!("agy gives no reset time, so brigade backs off")
    };

    let agy = &account_json(&sandbox, "agy");
    assert_eq!(agy["state"], "free", "its other models take runs: {agy}");
    assert!(agy.get("limit").is_none(), "{agy}");
    let agent = agy["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "neon")
        .unwrap();
    let route = &agent_json(&sandbox, "neon")["routes"][0];
    for held in [agent, route] {
        assert_eq!(held["state"], "limited", "{held}");
        assert_eq!(
            keys(&held["limit"]),
            BTreeSet::from(["model", "since", "message", "retry_at"]),
            "{held}"
        );
        assert_eq!(
            (&held["limit"]["model"], &held["limit"]["retry_at"]),
            (&model.as_str().into(), &retry_at.into()),
            "{held}"
        );
    }
}

#[test]
fn capacity_lists_the_rosters_accounts_in_account_order() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "a-second-claude"
harness = "claude"
agents = ["opus"]
"#,
    );
    let order = ["claude", "codex", "agy", "a-second-claude"];
    let report = json_of(&sandbox.brigade(&["capacity", "--json"]));
    let listed: Vec<&str> = report["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|account| account["account"].as_str().unwrap())
        .collect();
    assert_eq!(listed, order, "the order runs try them, the user's own last");

    let text = stdout(&sandbox.brigade(&["capacity"]));
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with(' '))
        .map(|line| line.split(' ').next().unwrap())
        .collect();
    assert_eq!(lines, order, "{text}");
}

#[test]
fn an_account_the_roster_turned_off_is_listed_as_turned_off_while_runs_are_going_on_it() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(ONE_SLOT_CODEX);
    let running = detach_with(&sandbox, &["sol", "go"], &[(FAKE_HOLD, "1")]).id;
    sandbox.harness_pid("codex");
    sandbox.user_roster(&format!("{ONE_SLOT_CODEX}enabled = false\n"));

    let file = sandbox.user_roster_file();
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(&format!(
            "codex: turned off by `enabled = false` in {}, 1 running\n",
            file.display()
        )),
        "{capacity}"
    );
    let codex = account_json(&sandbox, "codex");
    assert_eq!(codex["state"], "turned_off", "{codex}");
    assert_eq!(codex["file"], file.to_str().unwrap(), "{codex}");
    assert_eq!(codex["running"], 1, "{codex}");

    sandbox.release("codex");
    assert!(sandbox.brigade(&["wait", &running]).status.success());
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(!capacity.contains("codex"), "gone once nothing is on it: {capacity}");
}

#[test]
fn an_account_the_roster_dropped_is_not_listed_and_logs_no_limit_events() {
    let sandbox = Sandbox::new();
    let second = r#"
[[account]]
name = "a-second-claude"
harness = "claude"
agents = ["opus"]
"#;
    sandbox.user_roster(second);
    sandbox.hit_limit_with(
        "claude",
        &["opus", "--account", "a-second-claude", "go"],
        &[(FAKE_RESETS_AT, "1900000000")],
    );
    assert_eq!(account_json(&sandbox, "a-second-claude")["state"], "limited");

    sandbox.user_roster("");
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(!capacity.contains("a-second-claude"), "{capacity}");
    let cleared = sandbox.brigade(&["capacity", "--clear", "a-second-claude"]);
    assert!(
        stderr(&cleared).contains("there's no account `a-second-claude`"),
        "{}",
        stderr(&cleared)
    );

    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (next, _) = mcp.call("next_event", serde_json::json!({ "cursor": "0", "timeout": 3 }));
    let names: Vec<&str> = next["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["run_finished"],
        "no limit_hit for an account runs can't take: {next}"
    );
    mcp.close();

    sandbox.user_roster(second);
    assert_eq!(
        account_json(&sandbox, "a-second-claude")["state"],
        "limited",
        "its state is kept for when the roster has it again"
    );
}

#[test]
fn clearing_an_unknown_account_names_the_accounts_there_are() {
    let sandbox = Sandbox::new();
    let cleared = sandbox.brigade(&["capacity", "--clear", ""]);
    assert!(!cleared.status.success());
    assert_eq!(
        stderr(&cleared),
        "brigade: there's no account ``; the accounts are claude, codex and agy\n"
    );
}

#[test]
fn a_usage_report_is_gone_once_its_window_resets_or_the_account_is_cleared() {
    let sandbox = Sandbox::new();
    let limit = |resets_at: u64| {
        sandbox.hit_limit_with("claude", &["opus", "go"], &[(FAKE_RESETS_AT, &resets_at.to_string())]);
    };
    limit(1_900_000_000);
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(capacity.contains(" window: used up, resets 2030-03-17"), "{capacity}");
    let cleared = sandbox.brigade(&["capacity", "--clear", "claude"]);
    assert_eq!(
        stdout(&cleared),
        "forgot 1 limit and the used-up usage window on the claude account\n"
    );
    let claude = account_json(&sandbox, "claude");
    assert_eq!(claude["state"], "free");
    assert!(claude.get("usage").is_none(), "{claude}");

    limit(1_900_000_000);
    edit_account(&sandbox, "claude", |state| {
        state.usage.as_mut().expect("the usage the run reported").resets_at = Some(now() - 1);
    });
    pass_reset(&sandbox, "claude");
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(!capacity.contains("used up"), "{capacity}");
    assert!(account_json(&sandbox, "claude").get("usage").is_none());
    let cleared = sandbox.brigade(&["capacity", "--clear", "claude"]);
    assert_eq!(
        stdout(&cleared),
        "the claude account had no limit or used-up quota to forget\n",
        "its limit and its usage window had both reset"
    );
}

#[test]
fn a_route_that_needs_an_unset_variable_is_listed_as_unable_to_start() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "lab"

[[account.agent]]
name = "lab-codex"
harness = "codex"
model = "$LAB_MODEL"
description = "Codex on a lab model"

[[account]]
name = "a-second-codex"
harness = "codex"
agents = ["sol"]
env = { CODEX_HOME = "$SECOND_CODEX_HOME" }
"#,
    );
    let unset = |var: &str| serde_json::json!({ "state": "unset_var", "var": var });
    let state = |view: &serde_json::Value| {
        let mut state = serde_json::json!({ "state": view["state"] });
        if let Some(var) = view.get("var") {
            state["var"] = var.clone();
        }
        state
    };

    let lab_codex = agent_json(&sandbox, "lab-codex");
    assert_eq!(state(&lab_codex["routes"][0]), unset("LAB_MODEL"), "{lab_codex}");
    assert_eq!(lab_codex["free"], false);
    let sol = agent_json(&sandbox, "sol");
    assert_eq!(sol["routes"][0]["state"], "free", "{sol}");
    assert_eq!(state(&sol["routes"][1]), unset("SECOND_CODEX_HOME"), "{sol}");
    assert_eq!(sol["free"], false, "a run on sol plans both routes: {sol}");
    let refused = sandbox.brigade(&["run", "sol", "go"]);
    assert!(
        stderr(&refused).contains("`sol` on the a-second-codex account needs $SECOND_CODEX_HOME, which isn't set"),
        "{}",
        stderr(&refused)
    );

    let lab = account_json(&sandbox, "lab");
    assert_eq!(lab["state"], "every_agent_unset_var", "{lab}");
    assert_eq!(state(&lab["agents"][0]), unset("LAB_MODEL"), "{lab}");

    let agents = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        agents.contains(
            "  lab account: Codex ($LAB_MODEL, the harness's default effort, from your roster): needs $LAB_MODEL, \
             which isn't set\n"
        ),
        "{agents}"
    );
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(
            "lab (lab-codex): every agent needs a variable that isn't set or is blank, 0 running\n  lab-codex ($LAB_MODEL): \
             needs $LAB_MODEL, which isn't set\n"
        ),
        "{capacity}"
    );

    let set = sandbox
        .command(&["agents", "--json"])
        .env("LAB_MODEL", "example-model-30b")
        .env("SECOND_CODEX_HOME", "/tmp")
        .output()
        .unwrap();
    let free: Vec<bool> = json_of(&set)["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|agent| agent["name"] == "sol" || agent["name"] == "lab-codex")
        .map(|agent| agent["free"].as_bool().unwrap())
        .collect();
    assert_eq!(free, [true, true]);
}

#[test]
fn a_model_its_variable_leaves_blank_is_listed_and_refused_as_unable_to_start() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "lab"

[[account.agent]]
name = "lab-codex"
harness = "codex"
model = "$LAB_MODEL"
description = "Codex on a lab model"
"#,
    );
    let blank = |args: &[&str]| sandbox.command(args).env("LAB_MODEL", "").output().unwrap();
    let listed = json_of(&blank(&["agents", "--json"]));
    let route = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["name"] == "lab-codex")
        .unwrap()["routes"][0]
        .clone();
    assert_eq!(route["state"], "unset_var", "{route}");
    assert_eq!(route["var"], "LAB_MODEL", "{route}");
    let agents = stdout(&blank(&["agents"]));
    assert!(
        agents.contains("lab account: Codex ($LAB_MODEL, the harness's default effort, from your roster): needs $LAB_MODEL, which is blank\n"),
        "{agents}"
    );

    let refused = blank(&["run", "lab-codex", "go"]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("`lab-codex` on the lab account needs $LAB_MODEL, which is blank"),
        "{}",
        stderr(&refused)
    );
    assert!(!sandbox.root().join("calls/codex").exists(), "codex never ran");
}

#[test]
fn a_limit_on_a_model_no_route_uses_is_listed_under_its_account() {
    let sandbox = Sandbox::new();
    sandbox.hit_limit("agy", &["neon", "--model", "example-model", "go"]);

    let agy = account_json(&sandbox, "agy");
    assert_eq!(agy["state"], "free", "its agents' own models take runs: {agy}");
    let other = agy["other_limits"].as_array().expect("the limit on example-model");
    assert_eq!(other.len(), 1, "{agy}");
    assert_eq!(
        (&other[0]["state"], &other[0]["limit"]["model"]),
        (&"limited".into(), &"example-model".into()),
        "{agy}"
    );
    assert_eq!(
        keys(&other[0]["limit"]),
        BTreeSet::from(["model", "since", "message", "retry_at"]),
        "as an agent's limit reads: {agy}"
    );
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains("\n  example-model (no agent on this account uses it): limited, tries again after "),
        "{capacity}"
    );

    assert!(sandbox.brigade(&["capacity", "--clear", "agy"]).status.success());
    assert!(account_json(&sandbox, "agy").get("other_limits").is_none());
}

#[test]
fn a_used_up_quota_on_a_model_no_route_uses_is_listed_under_its_account() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[[account]]\nname = \"agy\"\ndisabled_agents = [\"carbon\"]\n");
    let refreshed = sandbox
        .command(&["capacity", "--refresh"])
        .env(FAKE_USED_UP, "agy")
        .output()
        .unwrap();
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    // agy's Gemini group, used up, names a model none of its agents run on.
    let held = sandbox.brigade(&["run", "neon", "--model", "gemini-4-carbon", "--no-fallback", "go"]);
    assert_eq!(held.status.code(), Some(4));
    assert!(
        stderr(&held).contains("gemini-4-carbon on the agy account is still limited"),
        "{}",
        stderr(&held)
    );

    let agy = account_json(&sandbox, "agy");
    let other: Vec<_> = agy["other_limits"]
        .as_array()
        .expect("what holds the models no agent uses")
        .iter()
        .filter(|held| held["limit"]["model"] == "gemini-4-carbon")
        .collect();
    assert_eq!(other.len(), 1, "{agy}");
    assert_eq!(
        (&other[0]["state"], &other[0]["limit"]["quota"]["name"]),
        (&"limited".into(), &"Gemini Models".into()),
        "{agy}"
    );
    assert!(
        !agy["other_limits"].to_string().contains("gemini-4-neon"),
        "neon's model is neon's to show: {agy}"
    );
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains(
            "
  gemini-4-carbon (no agent on this account uses it): limited until 2030-03-17"
        ),
        "{capacity}"
    );
}

#[test]
fn a_used_up_quota_names_a_model_no_route_uses_as_a_run_on_it_does() {
    let sandbox = Sandbox::new();
    let refreshed = sandbox
        .command(&["capacity", "--refresh"])
        .env(FAKE_USED_UP, "agy")
        .output()
        .unwrap();
    assert!(stderr(&refreshed).is_empty(), "{}", stderr(&refreshed));
    // agy's usage lists "Claude Opus 5.5", the model runs name claude-opus-5-5.
    let held = sandbox.brigade(&["run", "neon", "--model", "claude-opus-5-5", "--no-fallback", "go"]);
    assert!(
        stderr(&held).contains("claude-opus-5-5 on the agy account is still limited"),
        "{}",
        stderr(&held)
    );

    let agy = account_json(&sandbox, "agy");
    let other: Vec<_> = agy["other_limits"]
        .as_array()
        .expect("what holds the models no agent uses")
        .iter()
        .map(|held| held["limit"]["model"].clone())
        .collect();
    assert_eq!(other, ["claude-opus-5-5"], "{agy}");
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains("\n  claude-opus-5-5 (no agent on this account uses it): limited until 2030-03-17"),
        "{capacity}"
    );
}

#[test]
fn a_quota_on_an_own_agent_with_a_variable_model_names_the_expanded_model_id() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[catalog]]
name = "opus"
description = "Claude Opus"
models = { claude = "opus" }

[[account]]
name = "agy"
harness = "agy"
agents = ["neon"]
[[account.agent]]
name = "custom"
model = "$LAB_MODEL"
description = "Custom Opus"
"#,
    );
    let refreshed = sandbox
        .command(&["capacity", "--refresh", "--json"])
        .env("LAB_MODEL", "claude-opus-5-5")
        .output()
        .unwrap();
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    let report = json_of(&refreshed);
    let agy = report["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["account"] == "agy")
        .unwrap();
    let claude_quota = agy["quotas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|quota| quota["name"] == "Claude and GPT models")
        .unwrap();
    assert_eq!(claude_quota["models"], serde_json::json!(["claude-opus-5-5"]), "{agy}");
}

#[test]
fn a_run_held_by_a_probe_says_it_waited_for_that_run() {
    let sandbox = Sandbox::new();
    sandbox.hit_limit("agy", &["neon", "go"]);
    run_out_backoffs(&sandbox, "agy", None);
    let probe = detach_with(&sandbox, &["neon", "go"], &[(FAKE_SLEEP, LONG_SLEEP)]).id;
    // It reads as running from just before the limit names it as the probe.
    await_calls(&sandbox, "agy", 2);

    let held = detach(&sandbox, &["neon", "--wait", "go"]).id;
    let view = json_of(&sandbox.brigade(&["wait", &held, "--json", "--timeout", "1"]));
    assert_eq!(view["status"], "waiting", "{view}");
    assert_eq!(view["waiting_for"]["state"], "probing", "{view}");
    assert_eq!(view["waiting_for"]["limit"]["probe"], probe.as_str(), "{view}");

    await_look(&sandbox, &held);
    assert!(sandbox.brigade(&["cancel", &probe]).status.success());
    let ran = sandbox.brigade(&["wait", &held]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    assert!(
        stdout(&ran).contains(&format!("for run {probe} to try a usage limit before it ran\n")),
        "{}",
        stdout(&ran)
    );
}

#[test]
fn a_probe_that_hits_a_model_limit_lets_the_next_run_try_the_account_limit() {
    let sandbox = Sandbox::new();
    // An account-wide limit whose backoff has run out, so the next run probes it.
    edit_account(&sandbox, "agy", |state| {
        state.limit = Some(Limit {
            since: now() - 3600,
            last_hit: now() - 3600,
            message: "credits too low".into(),
            reset: Reset::Backoff {
                retry_at: now() - 1,
                secs: 1800,
                probe: None,
            },
        });
    });

    // agy's limits are on the model alone, so neon's attempt doesn't settle the account's.
    let neon = detach_with(&sandbox, &["neon", "--wait", "go"], &[(FAKE_LIMIT, "agy")]).id;
    assert!(
        eventually(|| { calls(&sandbox, "agy") == 1 && run_state(&sandbox, &neon) == "waiting" }),
        "neon never went back to waiting on its model's limit"
    );
    let helium = agent_json(&sandbox, "helium");
    assert_eq!(
        helium["routes"][0]["state"], "free",
        "nothing is trying the account's limit: {helium}"
    );
    let ran = sandbox.brigade(&["run", "helium", "go"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    assert!(sandbox.brigade(&["cancel", &neon]).status.success());
}

#[test]
fn agys_quotas_are_read_with_its_usage_command_or_in_print_mode_before_it_had_one() {
    let usage_reads =
        |sandbox: &Sandbox| fs::read_to_string(sandbox.root().join("calls/agy/usage-reads")).unwrap_or_default();
    for (without_usage, reads) in [
        (false, "usage --output-format json\n"),
        (
            true,
            "usage --output-format json\n--print=/usage --output-format json\n",
        ),
    ] {
        let sandbox = Sandbox::new();
        let mut command = sandbox.command(&["capacity", "--refresh"]);
        command.env(FAKE_USED_UP, "agy");
        if without_usage {
            command.env(FAKE_AGY_WITHOUT_USAGE, "1");
        }
        let refreshed = command.output().unwrap();
        assert!(refreshed.status.success(), "{}", stderr(&refreshed));
        assert!(
            stdout(&refreshed).contains("  neon (gemini-4-neon): limited until 2030-03-17"),
            "{}",
            stdout(&refreshed)
        );
        assert_eq!(
            usage_reads(&sandbox),
            reads,
            "agy without a usage command: {without_usage}"
        );
        assert_eq!(calls(&sandbox, "agy"), 0, "a usage read isn't a run");
    }
}

#[test]
fn an_interrupted_refresh_stops_what_it_started_and_changes_nothing() {
    for (command, signal, code) in [
        ("capacity", libc::SIGINT, 130),
        ("capacity", libc::SIGTERM, 143),
        ("agents", libc::SIGHUP, 129),
    ] {
        let sandbox = Sandbox::new();
        assert!(sandbox.brigade(&["capacity", "--refresh"]).status.success());
        let read = json_of(&sandbox.brigade(&["capacity", "--json"]));
        // A harness that hangs, and a command of its own.
        let (harness, started) = (sandbox.root().join("harness"), sandbox.root().join("started"));
        sandbox.stand_in(
            "claude",
            &format!(
                "sleep {LONG_SLEEP} &\necho $! > '{}'\necho $$ > '{}'\nwait\n",
                started.display(),
                harness.display()
            ),
        );
        let refresh = sandbox
            .command(&[command, "--refresh"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pids = [await_pid(&harness), await_pid(&started)];
        unsafe { libc::kill(refresh.id() as i32, signal) };
        let output = refresh.wait_with_output().unwrap();
        // One that's killed is there until the system has reaped it.
        let gone = eventually(|| !pids.into_iter().any(is_alive));
        if !gone {
            for pid in pids {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        assert!(gone, "{command} left them running after signal {signal}");
        assert_eq!(output.status.code(), Some(code), "{command}: {}", stderr(&output));
        assert_eq!((stdout(&output), stderr(&output)), Default::default());
        assert_eq!(json_of(&sandbox.brigade(&["capacity", "--json"])), read);
    }
}

#[test]
fn refresh_reads_quotas_and_a_used_up_one_holds_runs_back() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[catalog]]
name = "neon"
description = "Test agent covered by the Gemini Models quota"
models = { agy = "gemini-4-neon" }
"#,
    );
    let refreshed = sandbox
        .command(&["capacity", "--refresh"])
        .env(FAKE_USED_UP, "agy")
        .output()
        .unwrap();
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    let out = stdout(&refreshed);
    let names = built_in_account_agents("codex");
    assert!(
        out.contains(&format!("codex ({names}): limited until 2030-03-17")),
        "{out}"
    );
    assert!(out.contains("  codex, 5-hour: 100% used, resets 2030-03-17"), "{out}");
    assert!(out.contains("  Current week (all models): 37% used, resets "), "{out}");
    assert!(
        out.contains("  neon (gemini-4-neon): limited until 2030-03-17"),
        "{out}"
    );

    let codex_calls = calls(&sandbox, "codex");
    let held = sandbox.brigade(&["run", "sol", "go"]);
    assert_eq!(held.status.code(), Some(4));
    assert_eq!(calls(&sandbox, "codex"), codex_calls, "the used-up quota spent no call");

    let agents = stdout(&sandbox.brigade(&["agents"]));
    let roster = roster_file::built_in();
    let sol_model = &roster.find_agent("sol").unwrap().routes.first.model;
    let opus_model = &roster.find_agent("opus").unwrap().routes.first.model;
    assert!(
        agents.contains(&format!(
            "({sol_model}, the harness's default effort): limited until 2030-03-17"
        )),
        "{agents}"
    );
    let opus_route = agents
        .lines()
        .find(|line| line.contains(&format!("({opus_model}, ")))
        .expect("opus's route");
    let (listed, read) = opus_route.rsplit_once(" (read ").expect("when the quotas were read");
    assert!(
        listed.ends_with("the harness's default effort): free; Current week (all models): 37% used"),
        "only the quotas covering opus: {agents}"
    );
    assert!(read.ends_with("s ago)"), "{agents}");
    let sol = agent_json(&sandbox, "sol");
    assert_eq!(sol["routes"][0]["state"], "limited");
    let quota = &sol["routes"][0]["quotas"][0];
    assert_eq!(
        (&quota["name"], &quota["window"]["minutes"]),
        (&"codex".into(), &300.into()),
        "{sol}"
    );
    let window = r#""minutes":300}"#;
    assert!(sol.to_string().contains(window), "{sol}");
    // What holds the route and the run is that quota, as data rather than words.
    let five_hour = serde_json::json!({"name": "codex", "window": {"minutes": 300}});
    let limit = &sol["routes"][0]["limit"];
    assert_eq!(limit["quota"], five_hour, "{sol}");
    assert!(limit.get("message").is_none(), "{sol}");
    let held = json_of(&sandbox.brigade(&["run", "sol", "--json", "go"]));
    assert_eq!(
        (&held["status"], &held["ran"], &held["quota"]),
        (&"limited".into(), &false.into(), &five_hour),
        "{held}"
    );
    assert!(held.get("error").is_none(), "{held}");

    // Once a quota resets, what was read before says nothing about now.
    edit_account(&sandbox, "codex", |state| {
        let read = &mut state.quotas.as_mut().expect("the quotas the refresh read").quotas;
        let five_hour = read.iter_mut().find(|q| q.window == Window::Minutes(300));
        five_hour.expect("codex's five-hour quota").resets_at = Some(now() - 1);
    });
    let sol = agent_json(&sandbox, "sol");
    assert_eq!(sol["routes"][0]["state"], "free", "{sol}");
    assert!(!sol.to_string().contains(window), "{sol}");
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(!capacity.contains("codex, 5-hour"), "{capacity}");
}

#[test]
fn clear_after_a_refresh_lets_the_run_start() {
    let sandbox = Sandbox::new();
    let refreshed = sandbox
        .command(&["capacity", "--refresh"])
        .env(FAKE_USED_UP, "agy")
        .output()
        .unwrap();
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    let held = sandbox.brigade(&["run", "neon", "go"]);
    assert_eq!(held.status.code(), Some(4), "agy's Gemini group is used up");

    let cleared = sandbox.brigade(&["capacity", "--clear", "agy"]);
    assert_eq!(stdout(&cleared), "forgot 2 used-up quotas on the agy account\n");
    let ran = sandbox.brigade(&["run", "neon", "go"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    assert!(stdout(&ran).starts_with("agy reply\n"), "{}", stdout(&ran));
}

#[test]
fn clear_replaces_a_state_file_brigade_cant_read() {
    let sandbox = Sandbox::new();
    let file = sandbox.root().join("state/brigade/accounts/agy.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, unparseable_state()).unwrap();

    let unreadable = format!("can't read the agy account's state in {}: ", file.display());
    let capacity = sandbox.brigade(&["capacity"]);
    assert!(!capacity.status.success());
    assert!(stderr(&capacity).contains(&unreadable), "{}", stderr(&capacity));
    assert!(
        stderr(&capacity).contains("`brigade capacity --clear agy` replaces it"),
        "the error names the way out: {}",
        stderr(&capacity)
    );
    let held = sandbox.brigade(&["run", "neon", "go"]);
    assert!(stderr(&held).contains(&unreadable), "{}", stderr(&held));
    assert_eq!(
        calls(&sandbox, "agy"),
        0,
        "a run doesn't start on state brigade can't read"
    );

    let cleared = sandbox.brigade(&["capacity", "--clear", "agy"]);
    assert!(cleared.status.success(), "{}", stderr(&cleared));
    let said = stdout(&cleared);
    assert!(
        said.starts_with(&format!(
            "replaced the agy account's state in {}, which brigade couldn't read (",
            file.display()
        )),
        "{said}"
    );
    let ran = sandbox.brigade(&["run", "neon", "go"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    assert!(sandbox.brigade(&["capacity"]).status.success());
}

fn account_json(sandbox: &Sandbox, name: &str) -> serde_json::Value {
    let report = json_of(&sandbox.brigade(&["capacity", "--json"]));
    let accounts = report["accounts"].as_array().unwrap();
    accounts
        .iter()
        .find(|a| a["account"] == name)
        .unwrap_or_else(|| panic!("no {name} in {report}"))
        .clone()
}

#[test]
fn a_local_agent_takes_what_the_roster_says_of_the_model_its_server_serves() {
    let sandbox = Sandbox::new();
    let models = sandbox.root().join("models.json");
    fs::write(&models, r#"{"data":[{"id":"lab-model-a","object":"model"}]}"#).unwrap();
    sandbox.user_roster(&format!(
        r#"
[benchmark_sources.aa-local]
name = "Artificial Analysis, full-precision weights"
url = "https://artificialanalysis.ai/models/lab-model-a"
read = "2026-11-27"

[[served_model]]
id = "lab-model-a"
description = "Lab Model A"
best_for = "private, simple or high-volume work"
benchmark = {{ source = "aa-local", intelligence = 28 }}

[[account]]
name = "local"
models_url = "file://{}"

[[account.agent]]
name = "lab-claude"
harness = "claude"
model = "local"
description = "The local model"
"#,
        models.display()
    ));

    let before = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        before.contains("lab-claude: The local model.\n  local account:"),
        "nothing known before a refresh: {before}"
    );

    let refreshed = sandbox.brigade(&["capacity", "--refresh"]);
    assert!(
        stdout(&refreshed).contains("local (lab-claude): free, 0 running, serving lab-model-a"),
        "{}",
        stdout(&refreshed)
    );
    let listed = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        listed.contains("Scores (aa-local): Artificial Analysis, full-precision weights (https://"),
        "{listed}"
    );
    assert!(
        listed
            .contains("lab-claude: Lab Model A. Best for private, simple or high-volume work. Scores 28 (aa-local).\n"),
        "{listed}"
    );
    assert!(
        listed.contains("(local, the harness's default effort, from your roster, serving lab-model-a): free\n"),
        "{listed}"
    );
    let local = agent_json(&sandbox, "lab-claude");
    assert_eq!(local["served_model"], "lab-model-a");
    assert_eq!(local["description"], "Lab Model A");
    assert_eq!(local["benchmark"]["intelligence"], 28.0);
    assert_eq!(local["benchmark"]["source"]["key"], "aa-local");
    assert_eq!(local["routes"][0]["serving"][0], "lab-model-a");

    fs::write(&models, r#"{"data":[{"id":"lab-model-b"}]}"#).unwrap();
    sandbox.brigade(&["capacity", "--refresh"]);
    let switched = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        switched.contains("lab-claude: The local model.\n"),
        "a model with no entry leaves the agent as the roster has it: {switched}"
    );
    assert!(switched.contains(", serving lab-model-b)"), "{switched}");

    // A server listing several models doesn't say which one runs.
    fs::write(&models, r#"{"data":[{"id":"lab-model-b"},{"id":"lab-model-a"}]}"#).unwrap();
    sandbox.brigade(&["capacity", "--refresh"]);
    let several = stdout(&sandbox.brigade(&["agents"]));
    assert!(several.contains("lab-claude: The local model.\n"), "{several}");
    assert!(several.contains(", serving lab-model-b, lab-model-a)"), "{several}");

    // A failed read forgets what the server served before.
    fs::write(&models, r#"{"data":[{"id":"lab-model-a"}]}"#).unwrap();
    sandbox.brigade(&["capacity", "--refresh"]);
    fs::remove_file(&models).unwrap();
    let failed = sandbox.brigade(&["capacity", "--refresh"]);
    assert!(
        stderr(&failed).contains("couldn't read which models the local account serves"),
        "{}",
        stderr(&failed)
    );
    let forgotten = stdout(&sandbox.brigade(&["agents"]));
    assert!(forgotten.contains("lab-claude: The local model.\n"), "{forgotten}");
    assert!(!forgotten.contains("serving"), "{forgotten}");
}

#[test]
fn a_refresh_names_the_account_an_unset_variable_stops_once() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
        [[account]]
        name = "lab"
        harness = "claude"
        models_url = "${LAB_SERVER}/v1/models"
        env = { ANTHROPIC_BASE_URL = "$LAB_SERVER" }
        "#,
    );
    let refreshed = stderr(&sandbox.brigade(&["capacity", "--refresh"]));
    let failures: Vec<&str> = refreshed.lines().filter(|line| line.contains("lab account")).collect();
    assert_eq!(
        failures,
        [
            "brigade: couldn't read which models the lab account serves: the lab account's models_url needs \
             $LAB_SERVER, which isn't set",
            "brigade: couldn't read the lab account's usage: the lab account needs $LAB_SERVER, which isn't set",
        ],
        "each line says what the refresh left unread"
    );
}

#[test]
fn refresh_reads_only_accounts_whose_harness_reports_usage() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(MUSE_ROSTER);
    let refreshed = sandbox.brigade(&["capacity", "--refresh"]);
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    assert_eq!(stderr(&refreshed), "", "a custom harness has no usage to read");
    assert_eq!(calls(&sandbox, "muse-code"), 0);
    assert!(
        stdout(&refreshed).contains("  Current week (all models): 37% used"),
        "the built-in accounts are still read: {}",
        stdout(&refreshed)
    );
}

/// What `capacity --refresh` couldn't read: each account, with its message.
fn refresh_failures(sandbox: &Sandbox) -> Vec<(String, String)> {
    let report = json_of(&sandbox.brigade(&["capacity", "--refresh", "--json"]));
    let text = |value: &serde_json::Value| value.as_str().unwrap().to_string();
    report["refresh_failures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|failure| (text(&failure["account"]), text(&failure["message"])))
        .collect()
}

#[test]
fn a_usage_read_that_fails_says_what_the_harness_said() {
    let sandbox = Sandbox::new();
    for harness in ["claude", "codex", "agy"] {
        sandbox.stand_in(
            harness,
            &format!("echo 'Error: not logged in, run {harness} login' >&2; exit 1\n"),
        );
    }
    let said = |harness: &str| {
        (
            harness.to_string(),
            format!(
                "couldn't read the {harness} account's usage: `{harness}` failed: Error: not logged in, run \
                 {harness} login"
            ),
        )
    };
    assert_eq!(refresh_failures(&sandbox), ["claude", "codex", "agy"].map(said));
}

#[test]
fn an_agy_group_that_doesnt_say_its_models_is_a_refresh_failure_and_holds_no_run() {
    let sandbox = Sandbox::new();
    let used_up = include_str!("../fixtures/agy/used-up-usage.stdout");
    let unnamed = used_up.replace(
        "Models within this group: Claude Opus 5.5",
        "Models within this group - Claude Opus 5.5",
    );
    assert_ne!(unnamed, used_up);
    fs::write(sandbox.root().join("usage"), unnamed).unwrap();
    sandbox.stand_in("agy", "cat \"$HOME/usage\"\n");

    let failures = refresh_failures(&sandbox);
    let agy = account_json(&sandbox, "agy");
    assert_eq!(agy["state"], "free", "{agy}");
    let failed: Vec<&str> = failures.iter().map(|(account, _)| account.as_str()).collect();
    assert_eq!(failed, ["agy"]);
    assert!(failures[0].1.contains("Claude and GPT models"), "{failures:?}");
}

#[test]
fn a_refresh_reads_usage_and_model_servers_at_the_same_time() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"claude\"\nharness = \"claude\"\nagents = [\"opus\"]\n\
         models_url = \"http://models.invalid/v1/models\"\n",
    );
    // Each read finishes only once the other has started, and gives up on it
    // in the end.
    let meet = |own: &str, other: &str, print: &str| {
        format!(
            "touch \"$HOME/{own}\"\n\
             left=400\n\
             until [ -e \"$HOME/{other}\" ]; do\n\
             left=$((left - 1))\n\
             if [ $left = 0 ]; then echo 'no {other}' >&2; exit 1; fi\n\
             sleep 0.05\n\
             done\n\
             echo '{print}'\n"
        )
    };
    let usage = "Current week (all models): 37% used · resets Dec 2, 2am";
    sandbox.stand_in("claude", &meet("usage-read", "models-read", usage));
    let models = r#"{"data":[{"id":"example-model-30b"}]}"#;
    sandbox.stand_in("curl", &meet("models-read", "usage-read", models));

    assert_eq!(refresh_failures(&sandbox), []);
}

#[test]
fn a_usage_read_stops_a_child_its_harness_started_in_a_session_of_its_own() {
    let sandbox = Sandbox::new();
    // An app server goes on running after its reply.
    sandbox.stand_in(
        "codex",
        &format!(
            "{START_AWAY}head -n 3 > /dev/null\necho '{{\"id\":2,\"result\":{{\"rateLimitsByLimitId\":{{}}}}}}'\nwait\n"
        ),
    );
    assert_eq!(refresh_failures(&sandbox), []);
    assert!(away_is_gone(&sandbox), "it outlived the read");
}

#[test]
fn a_usage_read_stops_a_child_left_in_its_own_session_by_a_harness_that_exits() {
    let sandbox = Sandbox::new();
    // Only claude is read, so every listing is of its processes.
    sandbox.user_roster(
        "[[account]]\nname = \"codex\"\nenabled = false\n\n[[account]]\nname = \"agy\"\nenabled = false\n",
    );
    sandbox.stand_in(
        "ps",
        "PATH=${PATH#*:} ps \"$@\"\ncode=$?\necho >> \"$HOME/listed\"\nexit $code\n",
    );
    // The first listing to finish from here on may have begun before the child
    // was there; the one after it didn't. Nothing shows when a brigade that
    // doesn't run `ps` lists them, so for one the harness stays its 20 seconds.
    sandbox.stand_in(
        "claude",
        &format!(
            "touch \"$HOME/listed\"\n{START_AWAY}\
             listed() {{ wc -l < \"$HOME/listed\"; }}\n\
             enough=$(($(listed) + 2))\n\
             end=$(($(date +%s) + 20))\n\
             while [ $(listed) -lt $enough ] && [ $(date +%s) -lt $end ]; do sleep 0.05; done\n\
             echo 'Current week (all models): 37% used · resets Dec 2, 2am'\n"
        ),
    );
    assert_eq!(refresh_failures(&sandbox), []);
    assert!(away_is_gone(&sandbox), "it outlived the read");
}

#[test]
fn an_agy_transport_error_naming_resource_exhausted_is_a_limit() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["run", "neon", "job"])
        .env(FAKE_CASE, "transport-error")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
}

#[test]
fn what_a_refresh_couldnt_read_comes_back_in_the_result() {
    let sandbox = Sandbox::new();
    let gone = sandbox.root().join("no-models.json");
    sandbox.user_roster(&format!(
        "[[account]]\nname = \"local\"\nmodels_url = \"file://{}\"\n",
        gone.display()
    ));

    let refreshed = sandbox.brigade(&["capacity", "--refresh", "--json"]);
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    let failures = json_of(&refreshed)["refresh_failures"].clone();
    let [failure] = failures.as_array().unwrap().as_slice() else {
        panic!("one failure: {failures}")
    };
    assert_eq!(
        (&failure["account"], &failure["what"], &failure["kind"]),
        (&"local".into(), &"served_models".into(), &"unread".into())
    );
    let message = failure["message"].as_str().unwrap();
    assert!(
        message.starts_with("couldn't read which models the local account serves: "),
        "{message}"
    );
    assert_eq!(stderr(&refreshed), "", "with --json the failures are in the data alone");
    assert_eq!(
        json_of(&sandbox.brigade(&["agents", "--refresh", "--json"]))["refresh_failures"],
        failures
    );
    assert_eq!(
        json_of(&sandbox.brigade(&["capacity", "--json"]))["refresh_failures"],
        serde_json::json!([]),
        "nothing was refreshed"
    );
    let text = sandbox.brigade(&["capacity", "--refresh"]);
    assert_eq!(stderr(&text), format!("brigade: {message}\n"));

    let mut mcp = Mcp::start(sandbox.command(&[]));
    for tool in ["capacity", "agents"] {
        let (report, failed) = mcp.call(tool, serde_json::json!({ "refresh": true }));
        assert!(!failed, "{report}");
        assert_eq!(report["refresh_failures"], failures, "the {tool} tool");
    }
}

#[test]
fn a_zone_that_leaves_out_when_summer_time_starts_still_has_a_winter() {
    let sandbox = Sandbox::new();
    let zone = [("TZ", "CET-1CEST")];
    for (until, shown) in [
        (1894708800, "2030-01-15 13:00 CET"),
        (1910347200, "2030-07-15 14:00 CEST"),
    ] {
        edit_account(&sandbox, "claude", |state| {
            state.limit = None;
            state.record_limit(&Scope::Account, "usage limit", Some(until), now());
        });
        let capacity = sandbox.command(&["capacity"]).envs(zone).output().unwrap();
        assert!(stdout(&capacity).contains(shown), "{}", stdout(&capacity));
    }

    // The harness reads the zone as the user set it.
    let run = sandbox.command(&["run", "sol", "go"]).envs(zone).output().unwrap();
    assert!(run.status.success(), "{}", stderr(&run));
    assert_eq!(sandbox.env_var("codex", "TZ").as_deref(), Some("CET-1CEST"));
}
