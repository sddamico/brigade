//! `brigade install-agents` and custom-host forwarders.

use super::*;

#[test]
fn install_agents_gives_each_user_agent_a_subagent_in_every_harness() {
    let sandbox = Sandbox::new();
    let roster = r#"
[[catalog]]
name = "sol"
description = "uses an overridden model"
models = { codex = "example-model" }

[[account]]
name = "local"

[[account.agent]]
name = "lab-claude"
harness = "claude"
model = "local"
description = "The local model"
env = { ANTHROPIC_BASE_URL = "$MY_MODEL_SERVER" }
"#;
    sandbox.user_roster(roster);
    let home = sandbox.root();
    let theirs = home.join(".claude/agents/mine.md");
    fs::create_dir_all(theirs.parent().unwrap()).unwrap();
    fs::write(&theirs, "---\nname: mine\n---\n").unwrap();

    let installed = sandbox.brigade(&["install-agents"]);
    assert!(installed.status.success(), "{}", stderr(&installed));
    let files = [
        ".claude/agents/lab-claude.md",
        ".codex/agents/lab-claude.toml",
        ".gemini/config/agents/lab-claude.md",
    ];
    for file in files {
        let text = fs::read_to_string(home.join(file)).unwrap();
        assert!(text.contains("brigade run lab-claude"), "{file}: {text}");
    }
    let claude = fs::read_to_string(home.join(files[0])).unwrap();
    assert!(
        claude.starts_with("---\n# Written by `brigade install-agents`"),
        "{claude}"
    );
    assert!(claude.contains("\nname: lab-claude\n"), "{claude}");
    let codex: toml::Value = toml::from_str(&fs::read_to_string(home.join(files[1])).unwrap()).unwrap();
    assert_eq!(codex["name"].as_str(), Some("lab-claude"));
    assert!(
        !home.join(".claude/agents/sol.md").exists(),
        "a replaced built-in keeps the plugin's forwarder"
    );

    let again = sandbox.brigade(&["install-agents"]);
    assert_eq!(
        stdout(&again),
        "the subagents for your roster's agents are up to date\n"
    );

    sandbox.user_roster("");
    let removed = sandbox.brigade(&["install-agents"]);
    assert_eq!(stdout(&removed).matches("removed ").count(), 3, "{}", stdout(&removed));
    assert!(files.iter().all(|file| !home.join(file).exists()));
    assert!(theirs.exists(), "the user's own agents stay");
    assert_eq!(
        stdout(&sandbox.brigade(&["install-agents"])),
        "your roster has no agents of its own, so there are no subagents to install\n"
    );
    sandbox.user_roster(&roster.replace("name = \"local\"\n", "name = \"local\"\nenabled = false\n"));
    assert_eq!(
        stdout(&sandbox.brigade(&["install-agents"])),
        "your roster's own agents are all turned off, so there are no subagents to install\n"
    );

    fs::write(home.join(files[0]), "someone else's").unwrap();
    sandbox.user_roster(roster);
    let kept = sandbox.brigade(&["install-agents"]);
    assert!(stderr(&kept).contains("brigade didn't write it"), "{}", stderr(&kept));
    assert_eq!(fs::read_to_string(home.join(files[0])).unwrap(), "someone else's");
}

#[test]
fn install_agents_writes_nothing_when_a_hosts_directory_needs_an_unset_variable() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(&MUSE_ROSTER.replace("~/.muse/agents", "$MUSE_HOME/agents"));
    let output = sandbox.brigade(&["install-agents"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("needs $MUSE_HOME, which isn't set"),
        "{}",
        stderr(&output)
    );
    for dir in [".claude", ".codex", ".gemini"] {
        assert!(!sandbox.root().join(dir).exists(), "{dir}");
    }
}

#[test]
fn install_agents_reports_what_it_wrote_before_a_write_failed() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(
        r#"
[[account]]
name = "local"

[[account.agent]]
name = "lab-claude"
harness = "claude"
model = "local"
description = "The local model"
env = { ANTHROPIC_BASE_URL = "$MY_MODEL_SERVER" }
"#,
    );
    let home = sandbox.root();
    let blocked = home.join(".codex/agents/lab-claude.toml");
    fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(home.join("gone/lab-claude.toml"), &blocked).unwrap();

    let output = sandbox.brigade(&["install-agents"]);
    assert!(!output.status.success());
    assert_eq!(
        stdout(&output),
        format!("wrote {}\n", home.join(".claude/agents/lab-claude.md").display())
    );
    assert!(
        stderr(&output).contains(&format!("can't write {}", blocked.display())),
        "{}",
        stderr(&output)
    );
}

#[test]
fn install_agents_leaves_alone_a_file_that_isnt_utf_8() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(&MUSE_ROSTER.replace("\nname = \"muse\"\nmodel", "\nname = \"lab\"\nmodel"));
    let theirs = sandbox.root().join(".claude/agents/lab.md");
    fs::create_dir_all(theirs.parent().unwrap()).unwrap();
    let latin_1 = b"---\nname: lab\n---\nR\xe9sum\xe9s\n";
    fs::write(&theirs, latin_1).unwrap();

    let output = sandbox.brigade(&["install-agents"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        format!("left {} alone: brigade didn't write it\n", theirs.display())
    );
    assert_eq!(fs::read(&theirs).unwrap(), latin_1);
}

#[test]
fn a_custom_harness_with_a_host_section_gets_forwarders_for_every_other_agent() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(MUSE_ROSTER);
    let installed = sandbox.brigade(&["install-agents"]);
    assert!(installed.status.success(), "{}", stderr(&installed));

    let dir = sandbox.root().join(".muse/agents");
    for agent in roster_file::built_in().agents() {
        let name = &agent.name;
        let forwarder = fs::read_to_string(dir.join(format!("{name}.md"))).unwrap();
        assert!(
            forwarder.starts_with("---\n# Written by `brigade install-agents`"),
            "{forwarder}"
        );
        assert!(forwarder.contains(&format!("\nname: {name}\n")), "{forwarder}");
        assert!(
            forwarder.contains(&format!("description: \"{} in ", agent.description)),
            "{forwarder}"
        );
        assert!(forwarder.contains(&format!("brigade run {name}")), "{forwarder}");
    }
    assert!(!dir.join("muse.md").exists(), "a host runs its own agents itself");
    let forward = fs::read_to_string(dir.join("forward.md")).unwrap();
    assert!(
        forward.contains("Also for muse when this session runs on another model"),
        "{forward}"
    );
    assert!(
        sandbox.root().join(".claude/agents/muse.md").exists(),
        "the built-in hosts get muse"
    );

    let bad = MUSE_ROSTER.replace("\"{model}\"]", "\"{modle}\"]");
    sandbox.user_roster(&bad);
    let rejected = sandbox.brigade(&["agents"]);
    assert!(
        stderr(&rejected).contains("harness `muse` has `{modle}` in args, which takes `{model}`, `{prompt}`, `{cwd}`"),
        "{}",
        stderr(&rejected)
    );
}
