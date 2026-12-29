//! `brigade open`: an agent's own interactive CLI, in brigade's place.

use crate::*;
use std::process::Stdio;

/// A CLI that notes its process, arguments and environment, then exits as an
/// interactive one might.
const CLI: &str = r#"
log="$FAKE_LOG/${0##*/}"
mkdir -p "$log"
echo "$$" > "$log/pid"
for arg in "$@"; do printf '%s\n' "$arg"; done > "$log/args"
printf '%s\n' "$ANTHROPIC_BASE_URL" "$FROM_CALLER" "$TZ" > "$log/env"
exit 7
"#;

/// The arguments the stand-in for `cli` got, one a line.
fn args_of(sandbox: &Sandbox, cli: &str) -> Vec<String> {
    sandbox.call(cli, "args").lines().map(String::from).collect()
}

/// reader is offered by two accounts, on two servers.
const TWO_ACCOUNTS: &str = r#"
[[account]]
name = "first"
harness = "claude"
env = { ANTHROPIC_BASE_URL = "http://first" }
[[account.agent]]
name = "reader"
model = "example-model-30b"
effort = "low"
description = "A test agent"
args = ["--add-dir", "/data"]

[[account]]
name = "second"
harness = "claude"
env = { ANTHROPIC_BASE_URL = "http://second" }
[[account.agent]]
name = "reader"
model = "example-model-70b"
description = "A test agent"
"#;

#[test]
fn the_agents_cli_takes_brigades_place() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(TWO_ACCOUNTS);
    sandbox.stand_in("claude", CLI);
    let opened = sandbox
        .command(&["open", "reader", "--", "--resume", "s-1", "fix the test", "--", "-x"])
        .env("FROM_CALLER", "a space")
        .env("TZ", "EST5EDT")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let pid = opened.id();
    let output = opened.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(7), "the CLI's own exit code");
    assert_eq!(
        sandbox.call("claude", "pid").trim(),
        pid.to_string(),
        "the same process"
    );
    assert_eq!(
        args_of(&sandbox, "claude"),
        [
            "--add-dir",
            "/data",
            "--model",
            "example-model-30b",
            "--effort",
            "low",
            "--resume",
            "s-1",
            "fix the test",
            "--",
            "-x"
        ],
        "the route's, brigade's, then the caller's, as they were given"
    );
    assert_eq!(
        sandbox.call("claude", "env"),
        "http://first\na space\nEST5EDT\n",
        "the caller's environment with the route's on top"
    );
    assert_eq!(
        json_of(&sandbox.brigade(&["runs", "--json"])),
        serde_json::json!([]),
        "it isn't a run"
    );
}

#[test]
fn each_harness_opens_on_its_agents_model_and_the_effort_asked_for() {
    let sandbox = Sandbox::new();
    for (agent, cli, args) in [
        ("opus", "claude", ["--model", "opus", "--effort", "high"]),
        (
            "sol",
            "codex",
            ["-m", "gpt-6.2-sol", "-c", "model_reasoning_effort=high"],
        ),
        ("neon", "agy", ["--model", "gemini-4-neon", "--effort", "high"]),
    ] {
        sandbox.stand_in(cli, CLI);
        let output = sandbox.brigade(&["open", agent, "--effort", "high"]);
        assert_eq!(output.status.code(), Some(7), "{}", stderr(&output));
        assert_eq!(args_of(&sandbox, cli), args);
    }
}

#[test]
fn a_limited_account_is_passed_over_unless_its_asked_for() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(TWO_ACCOUNTS);
    sandbox.hit_limit("claude", &["reader", "--account", "first", "go"]);
    sandbox.stand_in("claude", CLI);
    let opened_on = |args: &[&str]| {
        let output = sandbox.brigade(args);
        assert_eq!(output.status.code(), Some(7), "{}", stderr(&output));
        sandbox.call("claude", "env").lines().next().unwrap().to_string()
    };
    assert_eq!(opened_on(&["open", "reader"]), "http://second");
    assert_eq!(opened_on(&["open", "reader", "--account", "first"]), "http://first");

    sandbox.user_roster(TWO_ACCOUNTS.split("\n\n").next().unwrap());
    assert_eq!(opened_on(&["open", "reader"]), "http://first", "its only account");
}

#[test]
fn what_cant_open_is_refused_before_anything_starts() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
        [[account]]
        name = "lab"
        harness = "claude"
        [[account.agent]]
        name = "reader"
        model = "example-model-30b"
        description = "A test agent"
        efforts = ["low"]
        [[account.agent]]
        name = "unset"
        model = "$EXAMPLE_UNSET_MODEL"
        description = "A test agent"

        [[harness]]
        name = "muse"
        program = "claude"
        args = ["{model}"]
        output = { format = "text" }

        [[account]]
        name = "muse"
        harness = "muse"
        [[account.agent]]
        name = "headless"
        model = "muse-2"
        description = "A test agent"
        "#,
    );
    sandbox.stand_in("claude", CLI);
    for (args, why) in [
        (&["open", "nobody"][..], "no agent `nobody` in the roster"),
        (&["open", "reader", "--account", "nowhere"], "no account `nowhere`"),
        (
            &["open", "reader", "--account", "codex"],
            "the codex account doesn't offer reader",
        ),
        (
            &["open", "reader", "--effort", "high"],
            "reader takes effort low in Claude Code",
        ),
        (&["open", "unset"], "needs $EXAMPLE_UNSET_MODEL, which isn't set"),
        (
            &["open", "headless"],
            "headless runs in muse, which can't be opened: the roster only says how it runs a task",
        ),
    ] {
        let output = sandbox.brigade(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let said = stderr(&output);
        assert!(said.starts_with("brigade: ") && said.contains(why), "{args:?}: {said}");
    }
    assert!(!sandbox.root().join("calls/claude/pid").exists(), "nothing started");

    std::fs::remove_file(sandbox.root().join("bin/claude")).unwrap();
    let missing = sandbox
        .command(&["open", "reader"])
        .env("PATH", sandbox.root().join("bin"))
        .output()
        .unwrap();
    assert_eq!(stderr(&missing), "brigade: `claude` isn't on PATH\n");
    assert_eq!(missing.status.code(), Some(1));
}

#[test]
fn an_agent_opens_on_the_account_whose_harness_can() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(&format!(
        r#"
        [[harness]]
        name = "muse"
        program = "muse-code"
        args = ["{{model}}"]
        output = {{ format = "text" }}

        [[account]]
        name = "muse"
        harness = "muse"
        [[account.agent]]
        name = "reader"
        model = "muse-2"
        description = "A test agent"
        {TWO_ACCOUNTS}"#
    ));
    sandbox.stand_in("claude", CLI);
    let output = sandbox.brigade(&["open", "reader"]);
    assert_eq!(output.status.code(), Some(7), "{}", stderr(&output));
    assert!(sandbox.call("claude", "env").starts_with("http://first\n"));

    let pinned = sandbox.brigade(&["open", "reader", "--account", "muse"]);
    assert_eq!(pinned.status.code(), Some(1));
    assert!(
        stderr(&pinned).contains("reader runs in muse, which can't be opened"),
        "{}",
        stderr(&pinned)
    );
}
