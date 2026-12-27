//! Why a run failed, as brigade words what it found itself: whole, since the
//! user has nothing else to go by, and with the advice its reader can follow.

use super::*;
use serde_json::{Value, json};

/// `lab`, on an account of its own that takes one run and needs $LAB_TOKEN.
const LAB: &str = r#"
[[account]]
name = "lab"
harness = "codex"
max_runs = 1
env = { TOKEN = "$LAB_TOKEN" }

[[account.agent]]
name = "lab"
model = "example-model-30b"
description = "Needs a token"
"#;

/// Why the run failed, once it has: what `wait` says and its `--json` has.
fn why(sandbox: &Sandbox, id: &str) -> String {
    let view = json_of(&sandbox.brigade(&["wait", id, "--json"]));
    assert_eq!(view["status"], "failed", "{view}");
    let error = view["error"].as_str().unwrap().to_string();
    let text = stderr(&sandbox.brigade(&["wait", id]));
    let run = &view["run"];
    let line = format!(
        "[brigade] {} failed on the {} account: {error}\n[brigade] ",
        run["agent"].as_str().unwrap(),
        run["account"].as_str().unwrap()
    );
    assert!(text.contains(&line), "{text}\n{line}");
    error
}

/// Has a run of `agent` wait behind one that has its account's only slot, and
/// lets the first one finish once `meddle` has done what it does to the
/// waiting run. Returns the waiting run's id.
fn meddled_while_waiting(sandbox: &Sandbox, agent: &str, args: &[&str], meddle: impl FnOnce(&str)) -> String {
    let token = ("LAB_TOKEN", "a-token");
    let holder = detach_with(sandbox, &[agent, "hold"], &[(FAKE_HOLD, "1"), token]).id;
    sandbox.harness_pid("codex");
    let waiting = detach_with(sandbox, &[&[agent], args, &["go"]].concat(), &[token]).id;
    assert!(eventually(|| run_state(sandbox, &waiting) == "waiting"));
    meddle(&waiting);
    sandbox.release("codex");
    assert!(sandbox.brigade(&["wait", &holder]).status.success());
    waiting
}

/// Kills the worker of a waiting run, which has no harness yet.
fn kill_waiting_worker(sandbox: &Sandbox, id: &str) {
    let worker = await_pid(&sandbox.run_dir(id).join("pid"));
    assert_eq!(unsafe { libc::killpg(worker, libc::SIGKILL) }, 0);
    assert!(eventually(|| group_is_gone(worker)), "worker {worker} survived");
}

/// A run of `lab` whose worker has no $LAB_TOKEN, though its start had.
fn run_without_its_token(sandbox: &Sandbox) -> String {
    sandbox.user_roster(LAB);
    let id = meddled_while_waiting(sandbox, "lab", &[], |id| kill_waiting_worker(sandbox, id));
    assert!(sandbox.brigade(&["__exec", &id]).status.success());
    id
}

/// A run of helium whose task is too long to be an argument.
fn run_with_a_task_too_long(sandbox: &Sandbox) -> String {
    let long = "a".repeat(128 * 1024);
    let output = sandbox.brigade_with_stdin(&["run", "helium", "--json"], &long);
    json_of(&output)["run"]["id"].as_str().unwrap().to_string()
}

/// A roster whose one agent, `lab`, runs `program`.
fn runs_program(program: &str) -> String {
    format!(
        r#"
[[harness]]
name = "lab"
program = "{program}"
args = ["{{model}}"]
output = {{ format = "text" }}

[[account]]
name = "lab"
harness = "lab"

[[account.agent]]
name = "lab"
model = "example-model-30b"
description = "Runs {program}"
"#
    )
}

const TOO_LONG: &str = "`agy` takes the task as a command-line argument, and this one is 131175 bytes, where the \
                        system takes fewer than 131072";
const NO_TOKEN: &str = "`lab` on the lab account needs $LAB_TOKEN, which isn't set";

#[test]
fn a_task_too_long_for_an_argument_is_told_to_go_in_a_file() {
    let sandbox = Sandbox::new();
    let id = run_with_a_task_too_long(&sandbox);
    assert_eq!(
        why(&sandbox, &id),
        format!("{TOO_LONG}; put the long part in a file and point the task at it")
    );
}

#[test]
fn a_variable_the_worker_lacks_is_named() {
    let sandbox = Sandbox::new();
    let id = run_without_its_token(&sandbox);
    assert_eq!(why(&sandbox, &id), NO_TOKEN);
}

#[test]
fn an_mcp_host_reads_a_failures_advice_in_its_own_terms_and_the_file_has_none() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.request(
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "clientInfo": { "name": "codex-mcp-client", "title": "Codex" } }),
    );
    let mut reads = |id: &str| {
        let result = fs::read_to_string(sandbox.run_dir(id).join("result.json")).unwrap();
        let stored: Value = serde_json::from_str(&result).unwrap();
        let (ended, _) = mcp.call("wait", json!({ "run": id }));
        let text = |value: &Value| value["error"].as_str().unwrap().to_string();
        (text(&stored), text(&ended))
    };

    assert_eq!(
        reads(&run_with_a_task_too_long(&sandbox)),
        (
            TOO_LONG.to_string(),
            format!("{TOO_LONG}; put the long part in a file and point the task at it")
        )
    );
    assert_eq!(
        reads(&run_without_its_token(&sandbox)),
        (
            NO_TOKEN.to_string(),
            format!(
                "{NO_TOKEN} in the environment Codex gave brigade's MCP server, so write the value into the roster"
            )
        )
    );

    let state = sandbox.root().join("state/brigade/accounts/lab.json");
    fs::write(&state, "not json").unwrap();
    let cant_read = format!(
        "can't read the lab account's state in {}: expected ident at line 1 column 2",
        state.display()
    );
    let id = detach_with(&sandbox, &["lab", "go"], &[("LAB_TOKEN", "a-token")]).id;
    why(&sandbox, &id);
    assert_eq!(
        reads(&id),
        (
            cant_read.clone(),
            format!(
                "{cant_read}. The `clear_limits` tool with `\"account\": \"lab\"` replaces it, forgetting the \
                 account's limits"
            )
        )
    );
}

#[test]
fn a_failure_an_earlier_brigade_stored_with_its_advice_gets_it_once() {
    let sandbox = Sandbox::new();
    let id = detach(&sandbox, &["sol", "go"]).id;
    assert!(sandbox.brigade(&["wait", &id]).status.success());
    let mut mcp = Mcp::start(sandbox.command(&[]));
    let mut reads = |stored: &Value| {
        let mut stored = stored.clone();
        stored["status"] = "failed".into();
        write_atomic(&sandbox.run_dir(&id).join("result.json"), stored.to_string().as_bytes()).unwrap();
        let (ended, _) = mcp.call("wait", json!({ "run": id }));
        (why(&sandbox, &id), ended["error"].as_str().unwrap().to_string())
    };

    let too_long = format!("{TOO_LONG}; put the long part in a file and point the task at it");
    assert_eq!(reads(&json!({ "error": too_long })), (too_long.clone(), too_long));

    let cant_read = "can't read the codex account's state in /state/codex.json: EOF";
    let by_command =
        format!("{cant_read}. `brigade capacity --clear codex` replaces it, forgetting the account's limits");
    let unreadable = json!({ "account": "codex", "file": "/state/codex.json", "error": "EOF" });
    assert_eq!(
        reads(&json!({ "error": by_command, "unreadable": unreadable })),
        (
            by_command,
            format!(
                "{cant_read}. The `clear_limits` tool with `\"account\": \"codex\"` replaces it, forgetting the \
                 account's limits"
            )
        )
    );
}

#[test]
fn a_harness_that_isnt_on_path_is_named() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(&runs_program("no-such-harness"));
    let id = detach(&sandbox, &["lab", "go"]).id;
    assert_eq!(why(&sandbox, &id), "`no-such-harness` isn't on PATH");
}

#[test]
fn a_harness_that_cant_be_run_says_what_the_system_did() {
    let sandbox = Sandbox::new();
    let program = sandbox.root().join("not-executable");
    fs::write(&program, "").unwrap();
    sandbox.user_roster(&runs_program(program.to_str().unwrap()));
    let id = detach(&sandbox, &["lab", "go"]).id;
    assert_eq!(
        why(&sandbox, &id),
        format!("can't start `{}`: Permission denied (os error 13)", program.display())
    );
}

#[test]
fn a_directory_that_went_while_the_run_waited_is_named() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(ONE_SLOT_CODEX);
    let cwd = sandbox.root().join("gone");
    fs::create_dir_all(&cwd).unwrap();
    let id = meddled_while_waiting(&sandbox, "sol", &["--cwd", cwd.to_str().unwrap()], |_| {
        fs::remove_dir(&cwd).unwrap();
    });
    assert_eq!(
        why(&sandbox, &id),
        format!("can't run in {}: it no longer exists", cwd.display())
    );
}

#[test]
fn files_the_worker_cant_use_are_each_told_apart() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(ONE_SLOT_CODEX);
    let in_the_way = |id: &str, name: &str| {
        let file = sandbox.run_dir(id).join(name);
        if file.exists() {
            fs::remove_file(&file).unwrap();
        }
        // One with something in it, since an empty directory can be removed as a file is.
        fs::create_dir_all(file.join("something")).unwrap();
    };
    let starts = |id: &str, start: &str| {
        let error = why(&sandbox, id);
        assert!(error.starts_with(start), "{error}");
    };

    let logs = meddled_while_waiting(&sandbox, "sol", &[], |id| in_the_way(id, "stderr.log"));
    starts(&logs, "can't create the run's logs: ");

    sandbox.hold_again("codex");
    let slot = meddled_while_waiting(&sandbox, "sol", &[], |id| in_the_way(id, "waiting"));
    starts(&slot, "can't take a slot: ");

    sandbox.hold_again("codex");
    let task = meddled_while_waiting(&sandbox, "sol", &[], |id| {
        kill_waiting_worker(&sandbox, id);
        in_the_way(id, "task.txt");
    });
    assert!(sandbox.brigade(&["__exec", &task]).status.success());
    starts(&task, "can't read the run's task: ");
}

#[test]
fn a_harness_a_signal_killed_is_told_with_the_signal_and_its_last_words() {
    let sandbox = Sandbox::new();
    sandbox.stand_in("codex", "echo 'dying words' >&2\nkill -9 $$\n");
    let id = detach(&sandbox, &["sol", "go"]).id;
    assert_eq!(
        why(&sandbox, &id),
        "`codex` was killed by SIGKILL: Codex stopped before finishing the turn\ndying words"
    );
}

#[test]
fn a_run_whose_worker_died_says_what_became_of_its_processes() {
    let died = "brigade's worker process died before the run finished";
    let sandbox = Sandbox::new();
    let (id, _) = lose_worker(&sandbox);
    let error = why(&sandbox, &id);
    let one = format!("{died}; brigade stopped the 1 process the harness had left running");
    let several = |n: u32| format!("{died}; brigade stopped the {n} processes the harness had left running");
    assert!(error == one || (2..9).any(|n| error == several(n)), "{error}");

    let sandbox = Sandbox::new();
    let (id, harness) = lose_worker(&sandbox);
    let pid = sandbox.run_dir(&id).join("harness.pid");
    fs::write(&pid, "").unwrap();
    let error = why(&sandbox, &id);
    unsafe { libc::killpg(harness, libc::SIGKILL) };
    assert_eq!(
        error,
        format!(
            "{died}, and brigade couldn't stop what the harness left running: can't read {}: EOF while parsing a \
             value at line 1 column 0",
            pid.display()
        )
    );
}

#[test]
fn a_run_that_never_got_a_worker_says_so() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(ONE_SLOT_CODEX);
    let id = meddled_while_waiting(&sandbox, "sol", &[], |id| kill_waiting_worker(&sandbox, id));
    let dir = sandbox.run_dir(&id);
    for left in ["pid", "worker.lock"] {
        fs::remove_file(dir.join(left)).unwrap();
    }
    let mut record: Value = serde_json::from_str(&fs::read_to_string(dir.join("run.json")).unwrap()).unwrap();
    record["started_at"] = json!(now() - 60 * 60);
    fs::write(dir.join("run.json"), record.to_string()).unwrap();
    assert_eq!(
        why(&sandbox, &id),
        "brigade never started the run's worker: whatever started the run stopped first"
    );
}

#[test]
fn whoever_reads_a_log_is_told_the_command_that_replaces_an_unreadable_state() {
    let sandbox = Sandbox::new();
    let id = detach_with(&sandbox, &["sol", "go"], &[(FAKE_HOLD, "1")]).id;
    sandbox.harness_pid("codex");
    let state = sandbox.root().join("state/brigade/accounts/codex.json");
    fs::create_dir_all(state.parent().unwrap()).unwrap();
    fs::write(&state, "not json").unwrap();
    sandbox.release("codex");
    assert!(sandbox.brigade(&["wait", &id]).status.success());
    let advice = format!(
        "can't read the codex account's state in {}: expected ident at line 1 column 2. `brigade capacity --clear \
         codex` replaces it, forgetting the account's limits\n",
        state.display()
    );
    let log = fs::read_to_string(sandbox.run_dir(&id).join("worker.log")).unwrap();
    assert!(
        log.contains(&format!("couldn't record what the run showed: {advice}")),
        "{log}"
    );

    let said = sandbox.root().join("server.stderr");
    let mut server = sandbox.command(&[]);
    server.stderr(fs::File::create(&said).unwrap());
    let mut mcp = Mcp::start(server);
    mcp.call("next_event", json!({}));
    let said = fs::read_to_string(&said).unwrap();
    assert!(
        said.contains(&format!("brigade: couldn't reconcile limit events: {advice}")),
        "{said}"
    );
}
