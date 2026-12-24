//! Route choice across accounts, waiting for slots and switching to fallbacks.

use super::*;

#[test]
fn a_limited_run_switches_to_its_fallback() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[fallbacks]\nsol = \"opus\"\n");

    let output = sandbox
        .command(&["run", "sol", "--json", "go"])
        .env(FAKE_LIMIT, "codex")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(view["message"], "claude reply", "{view}");
    assert_eq!(view["session"], "claude-session", "{view}");
    assert_eq!(ran_on(&view), ("opus", "claude"));
    assert_eq!(left_behind(&view), [("codex", "limited")]);
    assert_eq!(view["run"]["fell_back_from"][0]["agent"], "sol", "{view}");
    let args = sandbox.args("claude");
    assert!(args.windows(2).any(|pair| pair == ["--model", "opus"]), "{args:?}");

    let started = detach_with(&sandbox, &["sol", "go"], &[(FAKE_LIMIT, "codex")]);
    let waited = json_of(&sandbox.brigade(&["wait", &started.id, "--json"]));
    assert_eq!(ran_on(&waited), ("opus", "claude"));

    let both = sandbox
        .command(&["run", "sol", "--json", "go"])
        .env(FAKE_LIMIT, "codex claude")
        .output()
        .unwrap();
    assert_eq!(both.status.code(), Some(4));
    let view = json_of(&both);
    assert_eq!(ran_on(&view), ("opus", "claude"));
    assert_eq!(view["ran"], true, "{view}");
    assert_eq!(
        left_behind(&view),
        [("codex", "limited")],
        "the run ended on the route it last ran on, so it didn't leave that one behind"
    );
}

#[test]
fn a_run_whose_routes_are_only_full_waits_rather_than_falling_back() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(&format!("{ONE_SLOT_CODEX}\n[fallbacks]\nsol = \"opus\"\n"));
    let filler = detach_with(&sandbox, &["astra", "go"], &[(FAKE_HOLD, "1")]).id;
    sandbox.harness_pid("codex");

    let run = detach(&sandbox, &["sol", "go"]).id;
    let view = view_once(&sandbox, &run, |view| view["status"] == "waiting");
    assert_eq!(view["waiting_for"]["account"], "codex", "{view}");
    assert_eq!(view["waiting_for"]["state"], "full", "{view}");

    sandbox.release("codex");
    assert!(sandbox.brigade(&["wait", &filler]).status.success());
    let done = sandbox.brigade(&["wait", &run]);
    assert!(stdout(&done).starts_with("codex reply\n"), "{}", stderr(&done));
    assert_eq!(
        calls(&sandbox, "claude"),
        0,
        "no limit, so nothing went to sol's fallback"
    );
}

#[test]
fn a_run_with_a_full_route_and_a_limited_one_waits_for_the_slot_rather_than_falling_back() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\nmax_runs = 1\n\n\
         [fallbacks]\nopus = \"sol\"\n",
    );
    sandbox.hit_limit("claude", &["sonnet", "go"]);
    let filler = detach_with(&sandbox, &["neon", "go"], &[(FAKE_HOLD, "1")]).id;
    sandbox.harness_pid("agy");

    // opus's route on claude is limited, and its route on agy only full.
    let run = detach(&sandbox, &["opus", "go"]).id;
    let view = view_once(&sandbox, &run, |view| view["status"] == "waiting");
    assert_eq!(view["waiting_for"]["account"], "agy", "{view}");
    assert_eq!(view["waiting_for"]["state"], "full", "{view}");

    sandbox.release("agy");
    assert!(sandbox.brigade(&["wait", &filler]).status.success());
    let done = sandbox.brigade(&["wait", &run]);
    assert!(stdout(&done).starts_with("agy reply\n"), "{}", stderr(&done));
    assert_eq!(
        calls(&sandbox, "codex"),
        0,
        "one of opus's own routes wasn't limited, so nothing went to its fallback"
    );
}

#[test]
fn a_run_waiting_for_a_slot_falls_back_once_its_route_is_limited() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(&format!("{ONE_SLOT_CODEX}\n[fallbacks]\nsol = \"opus\"\n"));
    // The run holding codex's one slot ends on a usage limit.
    detach_with(&sandbox, &["astra", "go"], &[(FAKE_HOLD, "1"), (FAKE_LIMIT, "codex")]);
    sandbox.harness_pid("codex");

    let run = detach(&sandbox, &["sol", "go"]).id;
    await_look(&sandbox, &run);
    sandbox.release("codex");
    let done = sandbox.brigade(&["wait", &run, "--json"]);
    let view = json_of(&done);
    assert_eq!(view["message"], "claude reply", "{view}");
    assert_eq!(left_behind(&view), [("codex", "limited")], "{view}");
    assert_eq!(view["run"]["waited"]["on"], "slot", "{view}");
    assert_eq!(calls(&sandbox, "codex"), 1, "sol never ran on codex");
}

#[test]
fn a_run_waiting_for_a_slot_falls_back_once_the_roster_turns_its_agent_off() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(ONE_SLOT_CODEX);
    detach_with(&sandbox, &["astra", "go"], &[(FAKE_HOLD, "1")]);
    sandbox.harness_pid("codex");

    let run = detach(&sandbox, &["--fallback", "opus", "sol", "go"]).id;
    view_once(&sandbox, &run, |view| view["waiting_for"]["state"] == "full");
    sandbox.user_roster(&format!("{ONE_SLOT_CODEX}disabled_agents = [\"sol\"]\n"));
    let view = json_of(&sandbox.brigade(&["wait", &run, "--json"]));
    assert_eq!(view["message"], "claude reply", "{view}");
    assert_eq!(left_behind(&view), [("codex", "turned_off")], "{view}");
    let file = sandbox.user_roster_file();
    assert_eq!(view["run"]["fell_back_from"][0]["key"], "disabled_agents", "{view}");
    assert_eq!(
        view["run"]["fell_back_from"][0]["file"],
        file.to_str().unwrap(),
        "{view}"
    );
    assert_eq!(calls(&sandbox, "codex"), 1, "sol never ran on codex");
}

#[test]
fn a_run_falls_back_to_one_agent_and_no_further() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[fallbacks]\nsol = \"opus\"\nopus = \"neon\"\n");

    let output = sandbox
        .command(&["run", "sol", "--json", "go"])
        .env(FAKE_LIMIT, "codex claude")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(left_behind(&view), [("codex", "limited")]);
    assert_eq!(ran_on(&view), ("opus", "claude"));
    assert_eq!(calls(&sandbox, "agy"), 0, "opus's fallback, neon, isn't sol's");

    let opus = sandbox
        .command(&["run", "opus", "go"])
        .env(FAKE_LIMIT, "claude")
        .output()
        .unwrap();
    assert!(
        stdout(&opus).starts_with("agy reply\n"),
        "opus's own runs fall back to neon: {}",
        stderr(&opus)
    );
}

#[test]
fn an_asked_effort_runs_only_on_the_routes_that_take_it() {
    let sandbox = Sandbox::new();
    // The catalog's opus takes low to high in agy, and max in Claude Code.
    sandbox.user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n");

    let max = sandbox
        .command(&["run", "opus", "--effort", "max", "go"])
        .env(FAKE_LIMIT, "claude")
        .output()
        .unwrap();
    assert_eq!(
        max.status.code(),
        Some(4),
        "the agy route doesn't take max, so the run has nowhere else to go: {}",
        stderr(&max)
    );
    assert_eq!(calls(&sandbox, "agy"), 0);

    let high = sandbox
        .command(&["run", "opus", "--effort", "high", "go"])
        .env(FAKE_LIMIT, "claude")
        .output()
        .unwrap();
    assert!(high.status.success(), "{}", stderr(&high));
    assert!(stdout(&high).starts_with("agy reply\n"), "{}", stdout(&high));
    let args = sandbox.args("agy");
    assert!(args.windows(2).any(|pair| pair == ["--effort", "high"]), "{args:?}");

    let ultra = sandbox.brigade(&["run", "opus", "--effort", "ultra", "go"]);
    assert!(
        stderr(&ultra).contains(
            "brigade: opus takes effort low, medium, high, xhigh, max in Claude Code on the claude account, and \
             effort low, medium, high in Antigravity on the agy account"
        ),
        "{}",
        stderr(&ultra)
    );
}

#[test]
fn a_call_can_pick_or_refuse_the_fallback() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[fallbacks]\nsol = \"opus\"\n");

    let refused = sandbox
        .command(&["run", "sol", "--no-fallback", "go"])
        .env(FAKE_LIMIT, "codex")
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(4));

    let picked = sandbox
        .command(&["run", "sol", "--fallback", "neon", "--json", "go"])
        .env(FAKE_LIMIT, "codex")
        .output()
        .unwrap();
    assert!(picked.status.success(), "{}", stderr(&picked));
    let view = json_of(&picked);
    assert_eq!(view["message"], "agy reply", "{view}");
    assert_eq!(ran_on(&view), ("neon", "agy"));

    let resumed = sandbox
        .command(&["run", "sol", "--resume", "codex-thread", "go"])
        .env(FAKE_LIMIT, "codex")
        .output()
        .unwrap();
    assert_eq!(
        resumed.status.code(),
        Some(4),
        "a resumed session can't move to another agent"
    );
}

#[test]
fn a_known_limited_account_falls_back_at_once() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[fallbacks]\nsol = \"opus\"\n");
    let first = sandbox
        .command(&["run", "sol", "go"])
        .env(FAKE_LIMIT, "codex")
        .output()
        .unwrap();
    assert!(first.status.success(), "{}", stderr(&first));

    let second = sandbox.brigade(&["run", "sol", "--json", "go"]);
    assert!(second.status.success(), "{}", stderr(&second));
    let view = json_of(&second);
    assert_eq!(view["message"], "claude reply", "{view}");
    assert_eq!(left_behind(&view), [("codex", "limited")]);
    assert_eq!(calls(&sandbox, "codex"), 1, "the known limit skipped codex");
}

#[test]
fn an_agent_on_two_accounts_runs_on_whichever_has_capacity() {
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

    let first = sandbox
        .command(&["run", "opus", "--json", "go"])
        .env(FAKE_LIMIT, "claude")
        .output()
        .unwrap();
    assert!(first.status.success(), "{}", stderr(&first));
    let view = json_of(&first);
    assert_eq!(view["message"], "agy reply", "{view}");
    assert_eq!(view["session"], "agy-conversation", "{view}");
    assert_eq!(ran_on(&view), ("opus", "agy"));
    assert_eq!(left_behind(&view), [("claude", "limited")]);
    let args = sandbox.args("agy");
    assert!(
        args.windows(2).any(|pair| pair == ["--model", "example-agy-model"]),
        "{args:?}"
    );

    let opus = agent_json(&sandbox, "opus");
    assert_eq!(opus["free"], true, "{opus}");
    assert_eq!(opus["routes"][0]["account"], "claude");
    assert_eq!(opus["routes"][0]["state"], "limited");
    assert!(
        opus["routes"][0]["limit"]["message"]
            .as_str()
            .unwrap()
            .contains("limit"),
        "{opus}"
    );
    assert_eq!(opus["routes"][1]["account"], "agy");
    assert_eq!(opus["routes"][1]["state"], "free");

    let second = sandbox.brigade(&["run", "opus", "go"]);
    assert!(stdout(&second).starts_with("agy reply\n"), "{}", stdout(&second));
    assert_eq!(calls(&sandbox, "claude"), 1, "the known limit skipped the claude route");

    let pinned = sandbox.brigade(&["run", "opus", "--account", "claude", "go"]);
    assert_eq!(pinned.status.code(), Some(4), "a pinned route doesn't move");
    let unknown = sandbox.brigade(&["run", "opus", "--account", "codex", "go"]);
    assert!(
        stderr(&unknown).contains("the codex account doesn't offer opus"),
        "{}",
        stderr(&unknown)
    );
}

#[test]
fn every_route_a_run_leaves_behind_is_listed() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        "[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n\n[fallbacks]\nopus = \"sol\"\n",
    );
    let output = sandbox
        .command(&["run", "opus", "--json", "go"])
        .env(FAKE_LIMIT, "claude agy")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(ran_on(&view), ("sol", "codex"));
    assert_eq!(left_behind(&view), [("claude", "limited"), ("agy", "limited")]);
    let said = |hop: usize| view["run"]["fell_back_from"][hop]["message"].as_str().unwrap();
    assert!(said(0).starts_with("You've hit your session limit"), "{view}");
    assert!(said(1).starts_with("Your AI credits"), "{view}");

    let resume = sandbox.brigade(&["run", "opus", "--resume", "s-1", "go"]);
    assert!(
        stderr(&resume)
            .contains("opus is offered by the claude and agy accounts; say which one the session is on with --account"),
        "{}",
        stderr(&resume)
    );
}

/// opus on claude, which takes one run at a time, then on agy.
const OPUS_ON_FULL_CLAUDE_THEN_AGY: &str = r#"
[[account]]
name = "claude"
harness = "claude"
agents = ["fable", "opus", "sonnet"]
max_runs = 1

[[account]]
name = "agy"
harness = "agy"
agents = ["neon", "helium", "opus"]
"#;

/// The agent and account the run took last.
fn ran_on(view: &serde_json::Value) -> (&str, &str) {
    let named = |key: &str| view["run"][key].as_str().unwrap_or_else(|| panic!("{view}"));
    (named("agent"), named("account"))
}

fn left_behind(view: &serde_json::Value) -> Vec<(&str, &str)> {
    view["run"]["fell_back_from"]
        .as_array()
        .map(|left| {
            left.iter()
                .map(|hop| (hop["account"].as_str().unwrap(), hop["why"].as_str().unwrap()))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_run_that_passes_a_limited_and_a_full_route_records_both_and_waits_for_the_full_one() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "agy"
harness = "agy"
agents = ["neon", "helium", "opus"]
max_runs = 1

[[account]]
name = "claude-work"
harness = "claude"
agents = ["opus"]
"#,
    );
    sandbox.hit_limit("claude", &["sonnet", "go"]);
    let filler = detach_with(&sandbox, &["neon", "go"], &[(FAKE_SLEEP, LONG_SLEEP)]).id;
    sandbox.harness_pid("agy");

    // claude is limited and agy full, so opus runs on claude-work, which hits
    // a limit too.
    let run = detach_with(&sandbox, &["opus", "go"], &[(FAKE_LIMIT, "claude")]).id;
    await_calls(&sandbox, "claude", 2);
    let view = view_once(&sandbox, &run, |view| view["status"] == "waiting");
    assert_eq!(
        left_behind(&view),
        [("claude", "limited"), ("agy", "full"), ("claude-work", "limited")],
        "{view}"
    );
    assert_eq!(view["waiting_for"]["account"], "agy", "{view}");
    assert_eq!(view["waiting_for"]["state"], "full", "{view}");
    let text = stdout(&sandbox.brigade(&["wait", &run, "--timeout", "0"]));
    assert!(
        text.contains(&format!(
            "run {run} is still waiting for the agy account, which is already running as many as it takes (1)"
        )),
        "{text}"
    );
    assert_eq!(calls(&sandbox, "claude"), 2, "sonnet's limit, then opus on claude-work");

    // It counts and lists where it waits, not where it ran last.
    let waiting = stdout(&sandbox.brigade(&["runs", "--state", "waiting"]));
    assert!(
        waiting.lines().any(|row| row
            .split_whitespace()
            .take(4)
            .eq([run.as_str(), "opus", "agy", "waiting"])),
        "{waiting}"
    );
    let capacity = stdout(&sandbox.brigade(&["capacity"]));
    assert!(
        capacity.contains("agy (neon, helium, opus): full, 1 of 1 runs going, 1 waiting\n"),
        "{capacity}"
    );
    assert!(
        capacity
            .lines()
            .any(|line| line.starts_with("claude-work (opus): ") && !line.contains("waiting")),
        "{capacity}"
    );

    assert!(sandbox.brigade(&["cancel", &run]).status.success());
    assert!(sandbox.brigade(&["cancel", &filler]).status.success());
}

#[test]
fn a_route_passed_over_while_full_is_taken_once_it_has_a_slot() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(OPUS_ON_FULL_CLAUDE_THEN_AGY);
    let filler = detach_with(&sandbox, &["sonnet", "go"], &[(FAKE_SLEEP, LONG_SLEEP)]).id;
    sandbox.harness_pid("claude");

    // claude is full, so opus runs on agy, hits its limit there, and waits
    // for claude's slot.
    let run = detach_with(&sandbox, &["opus", "go"], &[(FAKE_LIMIT, "agy")]).id;
    await_calls(&sandbox, "agy", 1);
    let view = view_once(&sandbox, &run, |view| view["status"] == "waiting");
    assert_eq!(left_behind(&view), [("claude", "full"), ("agy", "limited")]);

    await_look(&sandbox, &run);
    assert!(sandbox.brigade(&["cancel", &filler]).status.success());
    let output = sandbox.brigade(&["wait", &run, "--json", "--timeout", "30"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(view["message"], "claude reply", "{view}");
    assert_eq!(left_behind(&view), [("claude", "full"), ("agy", "limited")]);
    assert_eq!(view["run"]["waited"]["on"], "slot", "{view}");
    assert_eq!(ran_on(&view), ("opus", "claude"));
    assert_eq!((calls(&sandbox, "claude"), calls(&sandbox, "agy")), (2, 1));
}

#[test]
fn a_route_passed_over_while_limited_is_taken_once_its_limit_resets() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n");
    sandbox.hit_limit("claude", &["sonnet", "go"]);

    // claude is limited, so opus runs on agy, hits its limit there too, and
    // waits them out.
    let run = detach_with(&sandbox, &["opus", "--wait", "go"], &[(FAKE_LIMIT, "agy")]).id;
    await_calls(&sandbox, "agy", 1);
    let view = view_once(&sandbox, &run, |view| view["status"] == "waiting");
    assert_eq!(left_behind(&view), [("claude", "limited"), ("agy", "limited")]);
    assert_eq!(
        (&view["waiting_for"]["account"], &view["waiting_for"]["state"]),
        (&"claude".into(), &"limited".into()),
        "{view}"
    );

    // Its reset time comes, once its worker has looked and found it limited.
    await_look(&sandbox, &run);
    pass_reset(&sandbox, "claude");
    let output = sandbox.brigade(&["wait", &run, "--json", "--timeout", "30"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(view["message"], "claude reply", "{view}");
    assert_eq!(view["run"]["waited"]["on"], "limit_reset", "{view}");
    assert_eq!(ran_on(&view), ("opus", "claude"));
    assert_eq!((calls(&sandbox, "claude"), calls(&sandbox, "agy")), (2, 1));
}

#[test]
fn a_run_that_hits_a_limit_with_every_other_route_limited_names_them() {
    let sandbox = Sandbox::new();
    sandbox.hit_limit("claude", &["sonnet", "go"]);

    let hit = sandbox
        .command(&["run", "sol", "--fallback", "opus", "--json", "go"])
        .env(FAKE_LIMIT, "codex")
        .output()
        .unwrap();
    assert_eq!(hit.status.code(), Some(4), "{}", stderr(&hit));
    let view = json_of(&hit);
    assert_eq!(
        (&view["run"]["account"], &view["ran"]),
        (&"codex".into(), &true.into()),
        "{view}"
    );
    assert_eq!(left_behind(&view), [("claude", "limited")]);
    assert_eq!(view["run"]["fell_back_from"][0]["agent"], "opus", "{view}");

    // Known to be limited now, so it doesn't run at all.
    let known = sandbox.brigade(&["run", "sol", "--fallback", "opus", "--json", "go"]);
    assert_eq!(known.status.code(), Some(4));
    let view = json_of(&known);
    assert_eq!(ran_on(&view), ("sol", "codex"));
    assert_eq!(view["ran"], false, "{view}");
    assert_eq!(left_behind(&view), [("claude", "limited")]);
    assert_eq!(calls(&sandbox, "codex"), 1);
}

#[test]
fn a_run_that_ends_limited_after_waiting_says_how_its_route_stands_then() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(OPUS_ON_FULL_CLAUDE_THEN_AGY);
    let filler = detach_with(&sandbox, &["sonnet", "go"], &[(FAKE_SLEEP, LONG_SLEEP)]).id;
    sandbox.harness_pid("claude");
    let run = detach_with(&sandbox, &["opus", "go"], &[(FAKE_LIMIT, "agy")]).id;
    await_look(&sandbox, &run);

    // Later, agy's backoff has run out and another run is trying it, and
    // claude is limited too, so the run ends.
    run_out_backoffs(&sandbox, "agy", Some(&filler));
    edit_account(&sandbox, "claude", |state| {
        state.limit = Some(Limit {
            since: now(),
            last_hit: now(),
            message: "You've hit your session limit".into(),
            reset: Reset::At(now() + 3600),
        });
    });
    let ended = sandbox.brigade(&["wait", &run, "--json", "--timeout", "30"]);
    let view = json_of(&ended);
    assert_eq!(
        (&view["status"], &view["ran"]),
        (&"limited".into(), &true.into()),
        "{view}"
    );
    assert_eq!(view["probe"], filler.as_str(), "{view}");
    assert!(view.get("retry_at").is_none(), "its backoff ran out: {view}");
    let text = stderr(&sandbox.brigade(&["wait", &run]));
    assert!(text.contains(&format!("[brigade] run {filler} is trying ")), "{text}");
    assert!(sandbox.brigade(&["cancel", &filler]).status.success());
}

#[test]
fn a_route_the_run_hits_a_limit_on_twice_is_listed_once() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "agy"
harness = "agy"
agents = ["neon", "helium", "opus"]

[[account]]
name = "claude-work"
harness = "claude"
agents = ["opus"]
max_runs = 1
"#,
    );
    let filler = detach_with(
        &sandbox,
        &["opus", "--account", "claude-work", "go"],
        &[(FAKE_HOLD, "1")],
    )
    .id;
    sandbox.harness_pid("claude");

    // opus hits a limit on claude, then on agy, and waits for claude-work.
    let run = detach_with(&sandbox, &["opus", "go"], &[(FAKE_LIMIT, "claude agy")]).id;
    await_look(&sandbox, &run);
    // claude's limit resets, and opus hits it there again.
    pass_reset(&sandbox, "claude");
    await_calls(&sandbox, "claude", 3);
    let view = view_once(&sandbox, &run, |view| view["status"] == "waiting");
    assert_eq!(left_behind(&view), [("claude", "limited"), ("agy", "limited")]);
    assert_eq!(view["run"]["waited"]["on"], "limit_reset", "{view}");

    assert!(sandbox.brigade(&["cancel", &run]).status.success());
    let view = json_of(&sandbox.brigade(&["wait", &run, "--json"]));
    assert_eq!(left_behind(&view), [("claude", "limited"), ("agy", "limited")]);
    assert!(sandbox.brigade(&["cancel", &filler]).status.success());
}

#[test]
fn a_session_left_on_a_route_the_run_moved_on_from_names_that_route() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(&format!("{MUSE_ROSTER}\n[fallbacks]\nsol = \"muse\"\n"));
    // sol's limit leaves a Codex session; muse then fails without one.
    let output = sandbox
        .command(&["run", "sol", "--json", "job"])
        .env(FAKE_LIMIT, "codex")
        .env(FAKE_CASE, "no-such-case")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let view = json_of(&output);
    assert_eq!(
        (&view["status"], &view["run"]["account"]),
        (&"failed".into(), &"muse".into()),
        "{view}"
    );
    assert_eq!(
        view["run"]["harness_session"],
        serde_json::json!({ "id": "codex-thread", "agent": "sol", "account": "codex" }),
        "{view}"
    );
    let id = view["run"]["id"].as_str().unwrap();
    let text = stderr(&sandbox.brigade(&["wait", id]));
    assert!(
        text.contains("[brigade] its Codex session on the codex account is codex-thread\n"),
        "{text}"
    );
}

#[test]
fn a_run_that_falls_back_keeps_each_harnesss_logs() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\n");
    let output = sandbox
        .command(&["run", "opus", "--json", "job"])
        .env(FAKE_LIMIT, "claude")
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "done", "{value}");
    let dir = sandbox
        .root()
        .join("state/brigade/runs")
        .join(value["run"]["id"].as_str().unwrap());
    assert!(
        fs::read_to_string(dir.join("stdout.1.log"))
            .unwrap()
            .contains("rate_limit")
    );
    assert!(
        fs::read_to_string(dir.join("stdout.log"))
            .unwrap()
            .contains("agy reply")
    );
}
