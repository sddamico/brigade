//! What a run's result, from `--json` or a tool, says of it beside its reply:
//! how to follow it up, and what its limit and its worktree leave out.

use super::*;
use serde_json::{Value, json};

/// How a harness was last called.
#[derive(Debug, PartialEq)]
struct Called {
    /// Its arguments but the task, the session and the file for its reply,
    /// which are each run's own.
    args: Vec<String>,
    session: Option<String>,
    cwd: String,
}

fn last_call(sandbox: &Sandbox, cli: &str) -> Called {
    let mut args = Vec::new();
    let mut session = None;
    let mut given = sandbox.args(cli).into_iter();
    while let Some(arg) = given.next() {
        match arg.as_str() {
            "--resume" | "resume" | "--conversation" => session = given.next(),
            "-o" => drop(given.next()),
            task if task.starts_with("--print=") => {}
            _ => args.push(arg),
        }
    }
    Called {
        args,
        session,
        cwd: sandbox.call(cli, "cwd").trim().to_string(),
    }
}

/// The result of the run `call` starts, once it's done.
fn run(mcp: &mut Mcp, call: Value) -> Value {
    let (started, failed) = mcp.call("run", call);
    assert!(!failed, "{started}");
    let (ended, _) = mcp.call("wait", json!({ "run": started["run"]["id"] }));
    assert_eq!(ended["status"], "done", "{ended}");
    ended
}

/// Does the run `call` asks for, which ends in `cli`, and follows it up with
/// what its result says and a task alone. Returns both results, once the
/// harness was seen to go on in the same way.
fn follow_up(sandbox: &Sandbox, mcp: &mut Mcp, cli: &str, call: Value) -> (Value, Value) {
    let first = run(mcp, call);
    let started = last_call(sandbox, cli);
    assert_eq!(started.session, None);

    let mut call = first["follow_up"].clone();
    call["task"] = "go on".into();
    let second = run(mcp, call);
    assert_eq!(
        last_call(sandbox, cli),
        Called {
            session: Some(first["session"].as_str().unwrap().to_string()),
            ..started
        }
    );
    for kept in ["agent", "account", "model", "effort", "access", "cwd", "worktree"] {
        assert_eq!(second["run"][kept], first["run"][kept], "{kept}");
    }
    assert_eq!(second["follow_up"], first["follow_up"], "it can be followed up again");
    (first, second)
}

#[test]
fn a_follow_up_keeps_what_the_run_chose_over_the_roster() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"opus\"]\n");
    let cwd = sandbox.repo().join("pkg");
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (first, _) = follow_up(
        &sandbox,
        &mut mcp,
        "agy",
        json!({
            "agent": "opus",
            "task": "go",
            "account": "agy",
            "model": "example-model-30b",
            "effort": "high",
            "write": true,
            "cwd": cwd,
        }),
    );
    assert_eq!(
        first["follow_up"],
        json!({
            "agent": "opus",
            "account": "agy",
            "resume": "agy-conversation",
            "cwd": cwd,
            "model": "example-model-30b",
            "effort": "high",
            "write": true,
        })
    );
}

#[test]
fn a_follow_up_leaves_out_what_the_roster_gives() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (first, _) = follow_up(
        &sandbox,
        &mut mcp,
        "claude",
        json!({ "agent": "opus", "task": "go", "cwd": sandbox.work() }),
    );
    assert_eq!(
        first["follow_up"],
        json!({
            "agent": "opus",
            "account": "claude",
            "resume": "claude-session",
            "cwd": sandbox.work(),
        })
    );
}

#[test]
fn a_follow_up_of_a_run_that_fell_back_goes_to_the_fallback() {
    let sandbox = Sandbox::new();
    let mut server = sandbox.command(&[]);
    server.env(FAKE_LIMIT, "claude");
    let mut mcp = Mcp::start(server);
    let (first, second) = follow_up(
        &sandbox,
        &mut mcp,
        "codex",
        json!({
            "agent": "opus",
            "task": "go",
            "model": "example-model-30b",
            "effort": "high",
            "write": true,
            "fallback": "sol",
            "cwd": sandbox.work(),
        }),
    );
    assert_eq!(first["run"]["fell_back_from"][0]["agent"], "opus", "{first}");
    assert_eq!(second["run"].get("fell_back_from"), None, "{second}");
    assert_eq!(
        first["follow_up"],
        json!({
            "agent": "sol",
            "account": "codex",
            "resume": "codex-thread",
            "cwd": sandbox.work(),
            "effort": "high",
            "write": true,
        }),
        "the model was opus's"
    );
}

#[test]
fn a_follow_up_of_a_worktree_run_goes_on_in_its_worktree() {
    let sandbox = Sandbox::new();
    let cwd = sandbox.repo().join("pkg");
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let (first, _) = follow_up(
        &sandbox,
        &mut mcp,
        "claude",
        json!({ "agent": "opus", "task": "go", "write": true, "worktree": true, "cwd": cwd }),
    );
    let worktree = Path::new(first["run"]["worktree"]["path"].as_str().unwrap());
    assert_eq!(
        first["follow_up"],
        json!({
            "agent": "opus",
            "account": "claude",
            "resume": "claude-session",
            "cwd": worktree.join("pkg"),
            "write": true,
        })
    );
}

#[test]
fn a_result_has_a_follow_up_when_the_text_says_how_to_continue() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[harness]]
name = "parrot"
program = "echo"
args = ["{model}"]
output = { format = "text" }

[[account]]
name = "parrot"
harness = "parrot"

[[account.agent]]
name = "parrot"
model = "example-model-30b"
description = "Reports no session"
"#,
    );
    let ran = |agent: &str, env: &[(&str, &str)]| {
        let id = detach_with(&sandbox, &[agent, "go"], env).id;
        let text = stdout(&sandbox.brigade(&["wait", &id]));
        let result = json_of(&sandbox.brigade(&["wait", &id, "--json"]));
        let status = result["status"].as_str().unwrap().to_string();
        let continues = text.contains("continue it with: ");
        assert_eq!(result.get("follow_up").is_some(), continues, "{text}\n{result}");
        (status, result["run"]["harness_session"].is_object(), continues)
    };
    let (done, failed) = ("done".to_string(), "failed".to_string());
    assert_eq!(ran("opus", &[]), (done.clone(), false, true));
    assert_eq!(ran("parrot", &[]), (done, false, false));
    assert_eq!(
        ran("opus", &[(FAKE_FIRST, "cut-short"), (FAKE_FAIL, "disk full")]),
        (failed, true, false),
        "a failed run's session is one to look at"
    );
}

#[test]
fn a_result_says_when_the_whole_account_is_limited_too() {
    let sandbox = Sandbox::new();
    let limited = |agent: &str, cli: &str| {
        let id = detach_with(&sandbox, &[agent, "go"], &[(FAKE_LIMIT, cli)]).id;
        let result = json_of(&sandbox.brigade(&["wait", &id, "--json"]));
        assert_eq!(result["status"], "limited", "{result}");
        (id, result)
    };
    let (id, result) = limited("helium", "agy");
    assert!(result["model"].is_string(), "the limit is on a model: {result}");
    assert_eq!(result.get("account_limited"), None);
    edit_account(&sandbox, "agy", |state| {
        state.limit = Some(Limit {
            since: 0,
            last_hit: 0,
            message: "out of credits".into(),
            reset: Reset::At(4_000_000_000),
        });
    });
    let result = json_of(&sandbox.brigade(&["wait", &id, "--json"]));
    assert_eq!(result["account_limited"], true, "{result}");

    let (_, result) = limited("sol", "codex");
    assert_eq!(result.get("model"), None, "the limit is the account's: {result}");
    assert_eq!(result.get("account_limited"), None);
}

#[test]
fn a_result_says_when_its_worktree_started_without_uncommitted_changes() {
    let sandbox = Sandbox::new();
    let work = sandbox.repo();
    let left_out = || {
        let output = sandbox.brigade(&["run", "opus", "--write", "--worktree", "--json", "go"]);
        json_of(&output)["run"]["worktree"].get("left_out_uncommitted").cloned()
    };
    assert_eq!(left_out(), None);
    fs::write(work.join("pkg/inner.txt"), "v2 in progress\n").unwrap();
    assert_eq!(left_out(), Some(true.into()));
}
