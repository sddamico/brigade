//! User rosters, variable expansion, turned-off entries and custom harnesses.

use super::*;

#[test]
fn user_roster_agents_get_their_env_expanded() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
        [[account]]
        name = "local"

        [[account.agent]]
        name = "lab-claude"
        harness = "claude"
        model = "local"
        effort = "medium"
        description = "A local model"
        env = { ANTHROPIC_BASE_URL = "$LAB_SERVER" }
        "#,
    );

    let listed = stdout(&sandbox.brigade(&["agents"]));
    assert!(
        listed.contains("lab-claude: A local model.\n  local account: Claude Code (local, effort medium, from "),
        "{listed}"
    );

    let unset = sandbox.brigade(&["run", "lab-claude", "hello"]);
    assert!(!unset.status.success());
    assert!(
        stderr(&unset).contains("`lab-claude` on the local account needs $LAB_SERVER, which isn't set"),
        "{}",
        stderr(&unset)
    );
    assert!(
        !sandbox.root().join("state/brigade/runs").exists(),
        "the run started before its variables were checked"
    );

    let output = sandbox
        .command(&["run", "lab-claude", "hello"])
        .env("LAB_SERVER", "http://box:8787")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        sandbox.env_var("claude", "ANTHROPIC_BASE_URL").as_deref(),
        Some("http://box:8787")
    );
}

#[test]
fn a_doubled_dollar_reaches_the_harness_as_one_literal_dollar() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
        [[account]]
        name = "local"
        harness = "claude"
        env = { ANTHROPIC_BASE_URL = "http://user:pa$$word@box:8787" }
        args = ["--tag=$$HOME"]

        [[account.agent]]
        name = "lab-claude"
        model = "local"
        description = "A local model"
        "#,
    );

    let output = sandbox.brigade(&["run", "lab-claude", "hello"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        sandbox.env_var("claude", "ANTHROPIC_BASE_URL").as_deref(),
        Some("http://user:pa$word@box:8787")
    );
    let args = sandbox.args("claude");
    assert!(args.contains(&"--tag=$HOME".to_string()), "{args:?}");
}

#[test]
fn a_catalog_agent_no_account_offers_is_refused_with_how_to_offer_it() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
        [[catalog]]
        name = "spare"
        description = "A test agent"
        models = { claude = "example-model-30b" }
        "#,
    );
    let refused = sandbox.brigade(&["run", "spare", "x"]);
    assert_eq!(
        stderr(&refused),
        "brigade: no account offers `spare`; the catalog has it for claude, so declare an account in your roster \
         with `harness = \"claude\"` and `agents = [\"spare\"]`\n"
    );
    let fallback = stderr(&sandbox.brigade(&["run", "sol", "--fallback", "spare", "x"]));
    assert!(
        fallback.contains("sol can't fall back to `spare`, which isn't offered by any account; the catalog has it"),
        "{fallback}"
    );
    assert_eq!(calls(&sandbox, "codex"), 0);
}

#[test]
fn what_the_roster_turned_off_is_refused_as_turned_off_and_where() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "agy"
disabled_agents = ["carbon", "helium"]

[[account]]
name = "work"
harness = "agy"
agents = ["helium"]

[[account]]
name = "local"
enabled = false
[[account.agent]]
name = "mine"
harness = "claude"
model = "example-model-30b"
description = "A test agent"
"#,
    );
    let file = sandbox.user_roster_file();
    let file = file.display();
    let refused = |args: &[&str]| stderr(&sandbox.brigade(args));
    assert_eq!(
        refused(&["run", "carbon", "x"]),
        format!("brigade: agent `carbon` is turned off by `disabled_agents` on account `agy` in {file}\n")
    );
    assert_eq!(
        refused(&["run", "sol", "--fallback", "carbon", "x"]),
        format!(
            "brigade: sol can't fall back to `carbon`, which is turned off by `disabled_agents` on account `agy` in {file}\n"
        )
    );
    assert_eq!(
        refused(&["run", "mine", "x"]),
        format!("brigade: agent `mine` is turned off by `enabled = false` on account `local` in {file}\n")
    );
    assert_eq!(
        refused(&["run", "neon", "--account", "local", "x"]),
        format!("brigade: account `local` is turned off by `enabled = false` in {file}\n")
    );
    assert_eq!(
        refused(&["capacity", "--clear", "local"]),
        format!("brigade: account `local` is turned off by `enabled = false` in {file}\n")
    );
    assert_eq!(
        refused(&["run", "helium", "--account", "agy", "x"]),
        format!(
            "brigade: helium is turned off by `disabled_agents` on account `agy` in {file}; the work account offers \
             it\n"
        )
    );
    assert_eq!(calls(&sandbox, "agy") + calls(&sandbox, "codex"), 0);
}

#[test]
fn turning_off_an_agent_an_account_doesnt_offer_is_a_warning_each_command_shows_once() {
    let sandbox = Sandbox::new();
    sandbox.user_roster("[[account]]\nname = \"agy\"\ndisabled_agents = [\"carbon\", \"argon\"]\n");
    let file = sandbox.user_roster_file().display().to_string();
    let warning = format!(
        "{file}: account `agy` has `argon` in `disabled_agents`, but doesn't offer it, so that turns nothing off; \
         try one of: neon, helium, carbon"
    );
    let ran = sandbox.brigade(&["run", "neon", "go"]);
    assert!(ran.status.success(), "the roster loads: {}", stderr(&ran));
    assert_eq!(stderr(&ran), format!("brigade: warning: {warning}\n"));
    let agents = sandbox.brigade(&["agents", "--json"]);
    assert_eq!(stderr(&agents), format!("brigade: warning: {warning}\n"));
    assert_eq!(
        json_of(&agents)["roster_warnings"],
        serde_json::json!([{ "kind": "turns_off_what_it_doesnt_offer", "message": warning }])
    );
    let refused = stderr(&sandbox.brigade(&["run", "carbon", "go"]));
    assert!(
        refused.ends_with(&format!(
            "agent `carbon` is turned off by `disabled_agents` on account `agy` in {file}\n"
        )),
        "the rest of the list still turns agents off: {refused}"
    );

    let mut mcp = Mcp::start(sandbox.command(&[]));
    for tool in ["agents", "capacity"] {
        let (report, failed) = mcp.call(tool, serde_json::json!({}));
        assert!(!failed, "{report}");
        assert_eq!(
            report["roster_warnings"][0]["message"],
            warning.as_str(),
            "the {tool} tool"
        );
    }
}

#[test]
fn unknown_agents_and_unsupported_efforts_are_rejected() {
    let sandbox = Sandbox::new();
    let unknown = stderr(&sandbox.brigade(&["run", "gpt", "x"]));
    let built_in = roster_file::built_in();
    let names: Vec<&str> = built_in.names().into_iter().map(|name| name.as_str()).collect();
    let names = names.join(", ");
    assert!(
        unknown.contains(&format!("no agent `gpt` in the roster; try one of: {names}")),
        "{unknown}"
    );
    let effort = stderr(&sandbox.brigade(&["run", "neon", "--effort", "ultra", "x"]));
    assert!(
        effort.contains("neon takes effort low, medium, high, xhigh in Antigravity"),
        "{effort}"
    );
}

#[test]
fn an_agent_whose_efforts_are_empty_refuses_every_effort_and_runs_without_one() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "local"
harness = "claude"
[[account.agent]]
name = "lab"
model = "example-model-30b"
description = "The local model"
efforts = []
"#,
    );
    let refused = sandbox.brigade(&["run", "lab", "--effort", "high", "x"]);
    assert!(!refused.status.success());
    assert_eq!(stderr(&refused), "brigade: lab takes no effort levels in Claude Code\n");
    assert_eq!(calls(&sandbox, "claude"), 0);

    let ran = sandbox.brigade(&["run", "lab", "x"]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    assert!(!sandbox.args("claude").contains(&"--effort".to_string()));
}

#[test]
fn a_custom_harness_runs_agents_from_its_roster_declaration() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(MUSE_ROSTER);

    let output = sandbox.brigade(&["run", "muse", "--effort", "high", "go"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        out.starts_with("muse reply\n\n[brigade] muse ran in Muse Code"),
        "{out}"
    );
    assert!(
        out.contains("continue it with: brigade run muse --account muse --resume muse-session"),
        "{out}"
    );
    assert_eq!(
        sandbox.args("muse-code"),
        ["exec", "--json", "--model", "muse-2", "--effort", "high", "--read-only"]
    );
    assert!(
        sandbox
            .call("muse-code", "stdin")
            .starts_with("This is a read-only run")
    );

    let resumed = sandbox.brigade(&["run", "muse", "--write", "--resume", "muse-prior", "again"]);
    assert!(resumed.status.success(), "{}", stderr(&resumed));
    assert_eq!(
        sandbox.args("muse-code"),
        [
            "exec",
            "--json",
            "--model",
            "muse-2",
            "--yolo",
            "--resume",
            "muse-prior"
        ]
    );

    let effort = sandbox.brigade(&["run", "muse", "--effort", "ultra", "go"]);
    assert!(
        stderr(&effort).contains("muse takes effort low, high in Muse Code"),
        "{}",
        stderr(&effort)
    );

    let limited = sandbox
        .command(&["run", "muse", "go"])
        .env(FAKE_LIMIT, "muse-code")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(4));
    assert!(
        stderr(&limited).contains("[brigade] muse hit a usage limit in Muse Code: you hit your usage limit until 5pm"),
        "{}",
        stderr(&limited)
    );
}

#[test]
fn rosters_that_cant_work_are_refused() {
    let sandbox = Sandbox::new();
    for (roster, problem) in [
        (
            "[[account]]\nname = \"a\"\n[[account]]\nname = \"a\"\n",
            "account `a` is defined twice",
        ),
        (
            "[[account]]\nname = \"x\"\nharness = \"codex\"\n[[account.agent]]\nname = \"opus\"\nmodel = \"m\"\ndescription = \"imposter\"\n",
            "agent `opus` has a catalog agent's name",
        ),
        (
            "[[catalog]]\nname = \"z\"\ndescription = \"z\"\nmodels = { agy = \"m\" }\nefforts = { agy = [\"ultra\"] }\n",
            "agent `z` takes effort `ultra` in agy",
        ),
        (
            "[[catalog]]\nname = \"z\"\ndescription = \"z\"\nmodels = { agy = \"m\" }\nbenchmark = { source = \"aa\", intelligence = 1000 }\n",
            "agent `z` scores 1000, outside 0 to 100",
        ),
        (
            "[[catalog]]\nname = \"z\"\ndescription = \"z\"\nmodels = { agy = \"m\" }\nbenchmark = { source = \"nope\", intelligence = 1 }\n",
            "has a benchmark from `nope`, which isn't a benchmark source",
        ),
        (
            "[benchmark_sources.mine]\nname = \"m\"\nurl = \"u\"\nread = \"yesterday\"\n",
            "benchmark source `mine` was read on `yesterday`",
        ),
        (
            "[benchmark_sources.mine]\nname = \"m\"\nurl = \"u\"\nread = \"2026-13-45\"\n",
            "benchmark source `mine` was read on `2026-13-45`",
        ),
        (
            "[benchmark_sources.mine]\nname = \"m\"\nurl = \"u\"\nread = \"2026-11-27\"\n\n[[served_model]]\nid = \"m-1\"\nbenchmark = { source = \"mine\", intelligence = 101 }\n",
            "served model `m-1` scores 101, outside 0 to 100",
        ),
    ] {
        sandbox.user_roster(roster);
        let listed = sandbox.brigade(&["agents"]);
        assert!(!listed.status.success(), "{roster}");
        assert!(stderr(&listed).contains(problem), "{}", stderr(&listed));
    }
}

#[test]
fn a_user_roster_that_cant_be_read_isnt_taken_for_none() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.user_roster_file()).unwrap();
    let output = sandbox.brigade(&["run", "sol", "job"]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("roster.toml"), "{}", stderr(&output));
}

#[test]
fn a_typed_name_that_breaks_the_rule_for_names_is_answered_as_any_the_roster_lacks() {
    let sandbox = Sandbox::new();
    let mut mcp = Mcp::start(sandbox.command(&[]));
    mcp.request("initialize", serde_json::json!({ "protocolVersion": "2025-06-18" }));
    let mut answers = |typed: &str| {
        let commands = [
            vec!["run", typed, "go"],
            vec!["run", "neon", "--account", typed, "go"],
            vec!["run", "neon", "--fallback", typed, "go"],
            vec!["capacity", "--clear", typed],
        ]
        .map(|args| {
            let output = sandbox.brigade(&args);
            (output.status.code(), stdout(&output), stderr(&output))
        });
        let run = |options: serde_json::Value| {
            let mut arguments = serde_json::json!({ "agent": "neon", "task": "go", "cwd": sandbox.work() });
            arguments
                .as_object_mut()
                .unwrap()
                .extend(options.as_object().unwrap().clone());
            ("run", arguments)
        };
        let calls = [
            run(serde_json::json!({ "agent": typed })),
            run(serde_json::json!({ "account": typed })),
            run(serde_json::json!({ "fallback": typed })),
            ("clear_limits", serde_json::json!({ "account": typed })),
        ]
        .map(|(tool, arguments)| {
            let (reply, failed) = mcp.call(tool, arguments);
            (reply.to_string(), failed)
        });
        (commands, calls)
    };

    let (commands, calls) = answers("nope");
    let named = |text: &str| text.replace("`nope`", "`Foo Bar`");
    let expected = (
        commands.map(|(code, out, err)| {
            assert!(err.contains("`nope`"), "{err}");
            (code, named(&out), named(&err))
        }),
        calls.map(|(reply, failed)| {
            assert!(reply.contains("`nope`"), "{reply}");
            (named(&reply), failed)
        }),
    );
    assert_eq!(answers("Foo Bar"), expected);
}

#[test]
fn the_command_that_continues_a_session_works_when_its_id_starts_with_a_dash() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(MUSE_ROSTER);
    sandbox.stand_in(
        "muse-code",
        r#"printf '%s\n' "$@" > "$HOME/args"
echo '{"result":"muse reply","session_id":"-abc"}'
"#,
    );

    let out = stdout(&sandbox.brigade(&["run", "muse", "go"]));
    let (_, command) = out.split_once("continue it with: brigade ").expect(&out);
    let mut args: Vec<&str> = command.lines().next().unwrap().split(' ').collect();
    args.push("go on");
    let next = sandbox.brigade(&args);
    assert!(next.status.success(), "{}", stderr(&next));
    let given = fs::read_to_string(sandbox.root().join("args")).unwrap();
    assert!(given.contains("--resume\n-abc\n"), "{given}");
}
