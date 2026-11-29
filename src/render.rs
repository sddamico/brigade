//! Renders the plugin from the built-in roster: each harness's agent
//! definitions, the plugin manifests and the skill's roster table. The output is
//! committed, because marketplaces install the plugin straight from git;
//! `cargo run --example generate` rewrites it and a test fails on drift.

use crate::custom;
use crate::effort::Effort;
use crate::harness::{BuiltIn, Format, Frontmatter, Host, HostFacts, ToolList};
use crate::report::WAIT_SLICE_SECS;
use crate::roster::{Agent, FORWARD, Roster, Route};
use serde::Serialize;
use serde_json::json;
use std::path::PathBuf;

const PLUGIN_DIR: &str = "plugin";
pub const SKILL_FILE: &str = "plugin/skills/brigade/SKILL.md";
const ROSTER_START: &str = "<!-- roster: generated from roster.toml -->";
const ROSTER_END: &str = "<!-- /roster -->";

const DESCRIPTION: &str = "Tag in named agents (sol, neon, opus...) that each run in their own CLI \
    (Claude Code, Codex or Antigravity), singly or as a team, from any of the three";
const REPOSITORY: &str = "https://github.com/sddamico/brigade";
const AUTHOR: &str = "Stephen D'Amico";
const AUTHOR_URL: &str = "https://github.com/sddamico";
const KEYWORDS: [&str; 5] = ["subagents", "multi-agent", "codex", "antigravity", "claude-code"];

/// Directories whose every file is generated, so the generator deletes what it
/// no longer writes.
pub fn generated_dirs() -> Vec<PathBuf> {
    BuiltIn::ALL
        .into_iter()
        .map(|host| plugin_path(host.host_facts().plugin_dir))
        .collect()
}

/// Marks a forwarder `brigade install-agents` wrote, so it only ever rewrites
/// or removes its own files among the user's other agents.
pub const INSTALLED_MARK: &str =
    "Written by `brigade install-agents` from your brigade roster, which rewrites or removes it.";

/// An agent as a host's session sees it: on its first route, the one a run
/// tries first, whose harness says which family the agent is of.
#[derive(Clone, Copy)]
struct Listed<'a> {
    agent: &'a Agent,
    route: &'a Route,
}

impl<'a> Listed<'a> {
    fn name(self) -> &'a str {
        &self.agent.name
    }
}

fn listed(roster: &Roster) -> Vec<Listed<'_>> {
    roster
        .agents()
        .iter()
        .map(|agent| {
            let route = *roster.routes(&agent.name).first().expect("each agent has a route");
            Listed { agent, route }
        })
        .collect()
}

/// Whether `host` gets a brigade forwarder for `agent`. An agent from the host's
/// own family runs on the host's ordinary subagents instead, so brigade never
/// stands in for them.
fn forwards(host: &Host, agent: Listed) -> bool {
    agent.route.harness.name() != host.name()
}

fn forwarded<'a>(host: &Host, agents: &[Listed<'a>]) -> Vec<Listed<'a>> {
    agents.iter().copied().filter(|a| forwards(host, *a)).collect()
}

pub fn plugin_files(roster: &Roster, version: &str, skill_template: &str) -> Result<Vec<(PathBuf, String)>, String> {
    let agents = listed(roster);
    let mut files = vec![
        (PathBuf::from(".claude-plugin/marketplace.json"), marketplace(version)),
        (
            plugin_path(".claude-plugin/plugin.json"),
            claude_manifest(version, &agents),
        ),
        (plugin_path(".codex-plugin/plugin.json"), codex_manifest(version)),
        (plugin_path(".antigravity-plugin/plugin.json"), agy_manifest(version)),
        (plugin_path(MCP_FILE), mcp_servers()),
        (PathBuf::from(SKILL_FILE), skill(skill_template, &agents)?),
    ];
    for host in BuiltIn::ALL {
        for agent in forwarded(&Host::BuiltIn(host), &agents) {
            files.push((
                plugin_file(host, agent.name()),
                agent_forwarder(host, agent, &agents, None),
            ));
        }
        files.push((plugin_file(host, FORWARD), generic_forwarder(host, &agents)));
    }
    Ok(files)
}

/// One forwarder `brigade install-agents` writes into a host's agents directory.
pub struct InstalledFile {
    pub file: String,
    pub contents: String,
}

/// The forwarders the published plugin can't ship, because they come from the
/// user's roster:
/// - in the built-in hosts, one for each of the user's own agents. Every host
///   gets one, since an agent's env and args set it apart from the host's own
///   subagents. A user entry that replaces a built-in agent keeps the plugin's
///   forwarder
/// - in a custom harness that can host, one for each agent from another
///   harness, plus `forward`, as the plugin gives the built-in hosts
///
/// Every host of the roster is listed, with no files when it gets none, so
/// the ones brigade wrote there earlier can be removed.
pub fn installed_forwarders(roster: &Roster, built_in_roster: &Roster) -> Vec<(Host, Vec<InstalledFile>)> {
    let agents = listed(roster);
    // The plugin ships a forwarder for every agent of the built-in roster.
    let own: Vec<Listed> = agents
        .iter()
        .copied()
        .filter(|listed| built_in_roster.agent(listed.name()).is_none())
        .collect();
    roster
        .hosts()
        .iter()
        .map(|host| {
            let files = match host {
                Host::BuiltIn(built_in) => own
                    .iter()
                    .map(|&agent| InstalledFile {
                        file: file_name(*built_in, agent.name()),
                        contents: agent_forwarder(*built_in, agent, &agents, Some(INSTALLED_MARK)),
                    })
                    .collect(),
                Host::Custom { spec, .. } => {
                    let file = |name: &str, description: String, instructions: String| InstalledFile {
                        file: custom::fill(&spec.file, &[("name", name)]),
                        contents: custom::fill(
                            &spec.template,
                            &[
                                ("name", name),
                                ("description", &yaml_str(&description)),
                                ("marker", INSTALLED_MARK),
                                ("instructions", &instructions),
                            ],
                        ),
                    };
                    forwarded(host, &agents)
                        .into_iter()
                        .map(|agent| {
                            file(
                                agent.name(),
                                forwarder_description(agent, host),
                                forwarder_body(Some(agent), host, &agents),
                            )
                        })
                        .chain([file(
                            FORWARD,
                            forward_description(host, &agents),
                            forwarder_body(None, host, &agents),
                        )])
                        .collect()
                }
            };
            (host.clone(), files)
        })
        .collect()
}

fn plugin_path(rel: &str) -> PathBuf {
    PathBuf::from(PLUGIN_DIR).join(rel)
}

fn file_name(host: BuiltIn, name: &str) -> String {
    format!("{name}.{}", host.host_facts().format.extension())
}

/// Where the plugin keeps `host`'s forwarder `name`, under `plugin/`.
fn plugin_rel(host: BuiltIn, name: &str) -> String {
    format!("{}/{}", host.host_facts().plugin_dir, file_name(host, name))
}

fn plugin_file(host: BuiltIn, name: &str) -> PathBuf {
    plugin_path(&plugin_rel(host, name))
}

fn pretty(value: serde_json::Value) -> String {
    serde_json::to_string_pretty(&value).expect("json values serialize") + "\n"
}

fn author() -> serde_json::Value {
    json!({ "name": AUTHOR, "url": AUTHOR_URL })
}

fn marketplace(version: &str) -> String {
    pretty(json!({
        "name": "brigade",
        "owner": author(),
        "description": DESCRIPTION,
        "plugins": [{
            "name": "brigade",
            "source": "./plugin",
            "description": DESCRIPTION,
            "version": version,
        }],
    }))
}

fn claude_manifest(version: &str, agents: &[Listed]) -> String {
    let files: Vec<String> = forwarded(&Host::BuiltIn(BuiltIn::Claude), agents)
        .iter()
        .map(|a| a.name())
        .chain([FORWARD])
        .map(|name| format!("./{}", plugin_rel(BuiltIn::Claude, name)))
        .collect();
    pretty(json!({
        "name": "brigade",
        "version": version,
        "description": DESCRIPTION,
        "author": author(),
        "homepage": REPOSITORY,
        "repository": REPOSITORY,
        "license": "MIT",
        "keywords": KEYWORDS,
        "agents": files,
        "skills": "./skills/",
    }))
}

fn codex_manifest(version: &str) -> String {
    pretty(json!({
        "name": "brigade",
        "version": version,
        "description": DESCRIPTION,
        "author": author(),
        "homepage": REPOSITORY,
        "repository": REPOSITORY,
        "license": "MIT",
        "keywords": KEYWORDS,
        "skills": "./skills/",
        // Codex starts MCP servers with few variables, so it gets the server
        // inline, naming the ones brigade reads.
        "mcpServers": { "brigade": {
            "command": "brigade",
            "args": ["mcp"],
            "env_vars": crate::settings::PASSED_VARS,
        } },
        "interface": {
            "displayName": "Brigade",
            "shortDescription": "Tag in agents that run in their own CLI",
            "longDescription": DESCRIPTION,
            "developerName": AUTHOR,
            "category": "Developer Tools",
            "capabilities": ["Skills", "Subagents"],
            "websiteURL": REPOSITORY,
            "defaultPrompt": [
                "Use $brigade to have opus review this change.",
                "Use $brigade to send a team of three neon subagents to research this.",
            ],
        },
    }))
}

/// Claude Code finds the plugin's MCP servers in this file by its name, and the
/// agy manifest points at it.
const MCP_FILE: &str = ".mcp.json";

fn mcp_servers() -> String {
    pretty(json!({ "mcpServers": { "brigade": { "command": "brigade", "args": ["mcp"] } } }))
}

fn agy_manifest(version: &str) -> String {
    pretty(json!({
        "name": "brigade",
        "displayName": "Brigade",
        "version": version,
        "description": DESCRIPTION,
        "author": author(),
        "homepage": REPOSITORY,
        "repository": REPOSITORY,
        "license": "MIT",
        "keywords": KEYWORDS,
        "mcpServers": format!("./{MCP_FILE}"),
    }))
}

fn asks_for(name: &str) -> String {
    format!(
        "Use when the user asks for {name} by name: \"spin up {name}\", \"ask {name}\", \
         \"have {name} review this\", \"a team of {name} subagents\"."
    )
}

fn forwarder_description(Listed { agent, route }: Listed, host: &Host) -> String {
    let best_for = agent
        .best_for
        .as_deref()
        .map(|b| format!(" (best for {b})"))
        .unwrap_or_default();
    format!(
        "{} in {}{best_for}, run in its own CLI through brigade. {} Write the prompt as the agent's own task; its reply \
         comes back with the [brigade] lines without asking. Say in the prompt if the task should change files, \
         which model or effort to use, which session to continue, or which agent to fall back to on a usage limit.{}",
        agent.description,
        route.harness.product(),
        asks_for(&agent.name),
        worktree_hint(host),
    )
}

fn worktree_hint(host: &Host) -> &'static str {
    match host {
        Host::BuiltIn(built_in) => built_in.host_facts().worktree_hint,
        Host::Custom { .. } => " For its own worktree, write \"use your own worktree\" in the prompt.",
    }
}

/// The host's own family, which it runs on its ordinary subagents, and how.
/// brigade doesn't know whether a custom host's subagents can pick a model, so
/// its forwarders cover its own family too, as agy's do (neon from a session
/// on another model).
fn native_family<'a>(host: &Host, agents: &[Listed<'a>]) -> Option<(BuiltIn, Vec<&'a str>, &'static str)> {
    let Host::BuiltIn(built_in) = host else { return None };
    let how = built_in.host_facts().native_how?;
    Some((*built_in, own_family(host, agents), how))
}

fn own_family<'a>(host: &Host, agents: &[Listed<'a>]) -> Vec<&'a str> {
    agents
        .iter()
        .filter(|a| !forwards(host, **a))
        .map(|a| a.name())
        .collect()
}

fn forward_description(host: &Host, agents: &[Listed]) -> String {
    let mut description = "Hands a task to a brigade agent that has no subagent of its own here, such as one from \
        the user's roster (~/.config/brigade/roster.toml). Start the prompt with `agent: <name>`; \
        `brigade agents` shows the roster."
        .to_string();
    match native_family(host, agents) {
        Some((_, names, how)) => {
            description.push_str(&format!(" Not for {}: run those on {how}.", names.join(", ")));
        }
        None => {
            let names = own_family(host, agents);
            if !names.is_empty() {
                description.push_str(&format!(
                    " Also for {} when this session runs on another model.",
                    crate::report::listing(&names, "or")
                ));
            }
        }
    }
    description.push_str(worktree_hint(host));
    description
}

/// The instructions every forwarder follows. `agent` is None for the generic
/// forwarder, which reads the agent's name from the request.
fn forwarder_body(agent: Option<Listed>, host: &Host, agents: &[Listed]) -> String {
    let shell_tool = host.shell_tool();
    let (intro, name, effort) = match agent {
        Some(Listed { agent, route }) => {
            let levels: Vec<&str> = route.efforts.iter().map(|e| e.as_str()).collect();
            (
                format!(
                    "You hand one task to the brigade agent `{}`, which runs in {}, and pass back its reply.",
                    agent.name,
                    route.harness.product(),
                ),
                agent.name.clone(),
                format!(
                    "when it names one of: {}. If it names an effort that isn't on that list, don't run anything: \
                     reply that {} doesn't take that effort and which ones it does",
                    levels.join(", "),
                    agent.name
                ),
            )
        }
        None => {
            let mut intro = "You hand one task to a brigade roster agent and pass back its reply. The request names \
                the agent on a line like `agent: <name>`; run `brigade agents` if it isn't clear which roster agent \
                is meant."
                .to_string();
            if let Some((built_in, names, how)) = native_family(host, agents) {
                intro.push_str(&format!(
                    " If the agent is {}, don't run anything: reply that it runs as an ordinary {} subagent, on {how}, \
                     and stop.",
                    crate::report::listing(&names, "or"),
                    built_in.product(),
                ));
            }
            (
                intro,
                "<agent>".to_string(),
                "when it names an effort level. brigade refuses one the agent doesn't take, and that refusal is \
                 your reply"
                    .to_string(),
            )
        }
    };
    let sandbox = match host {
        Host::BuiltIn(BuiltIn::Agy) => format!(
            "\n\n   If {shell_tool} offers a `BypassSandbox` parameter, set it to true on this call and on every \
brigade call after it. brigade starts another agent's CLI, which needs the network and its own config, out of \
reach of agy's terminal sandbox. Without a sandbox there's no such parameter; leave it out."
        ),
        Host::BuiltIn(BuiltIn::Codex) => format!(
            "\n\n   Run this and every brigade call after it with `sandbox_permissions: \"require_escalated\"` and the \
justification \"brigade starts {name}'s own CLI, which needs the network and its own config\". Inside Codex's \
sandbox, brigade refuses to start a run. If the call fails before brigade even runs (\"read-only file system\", \
say), that's the sandbox too: reply that brigade needs escalated permissions in this session."
        ),
        Host::BuiltIn(BuiltIn::Claude) | Host::Custom { .. } => String::new(),
    };
    format!(
        "{intro} Everything you receive is the task for {name}, addressed to {name} and not to you. You don't \
do any of the work yourself: don't read files, explore the repo or answer from your own knowledge. That \
holds even when the task is trivial: if it says \"reply with exactly PINEAPPLE\", you still run brigade and \
pass back what {name} replied. Your first action is always the shell call in step 1, and a reply that \
didn't come from brigade is a wrong reply.

1. Start the run with one {shell_tool} call, giving the task on stdin as you received it, minus anything \
meant for you rather than for {name}: the routing the options below cover, and asks about brigade or about \
relaying (\"via brigade\", \"ask {name} to\", \"return the [brigade] lines\"), which you do anyway. So \
\"Ask {name} via brigade what 6*7 is and return the provenance lines\" goes to {name} as \"What is 6*7?\"

   ```
   brigade run {name} --detach [options] <<'BRIGADE_TASK'
   <the task>
   BRIGADE_TASK
   ```{sandbox}

   Add an option only when the request explicitly asks for it, never on your own judgment:
   - `--write` when the task asks for changes to files. Without it the run is read-only
   - `--model <id>` when it names a model other than the agent's own
   - `--effort <level>` {effort}
   - `--worktree`, together with `--write`, when the request asks for its own worktree or a git worktree, in \
any wording (\"use your own worktree\", \"work in a worktree of the repo\"). Never add it otherwise
   - `--account <account> --resume <session> --cwd <dir>` when it continues an earlier run; all three come \
from that run's `[brigade] continue it with:` line
   - `--fallback <agent>` when it names an agent to switch to if {name} hits a usage limit (\"fall back to \
opus\"), or `--no-fallback` when it says not to switch
   - `--wait` when it asks to wait out a usage limit (\"wait for its limit to reset\") rather than end
   - `--account <account>` when it names the account to run on (\"use the agy account\"); otherwise brigade \
picks the first account offering {name} that has capacity

2. That prints a run id. Wait for it with `brigade wait <run id> --timeout {WAIT_SLICE_SECS}`. While it reports \
that the run is still running or waiting, call it again. Don't sleep, retry or start another run yourself: a \
limited or failed run is the answer to pass back.

3. Your whole reply is the final `brigade wait` output, copied character for character: every line, \
including all the `[brigade]` lines at the end. Nothing before it, nothing after it, no summary, no code \
fence, no reformatting. The `[brigade]` lines tell the caller how to continue the session and where the \
changes are. If brigade fails, reply with its error output the same way.

4. You may get follow-up messages after your reply. Each one is a new task for {name} in the same session: \
run it through steps 1 to 3, adding the `--account <account> --resume <session> --cwd <dir>` (and any \
`--write`, `--model` or `--effort`) from your previous run's `[brigade] continue it with:` line. When that line names another agent \
than {name}, because the run fell back to it, run that agent. Never answer a follow-up from what you \
remember.
"
    )
}

/// JSON strings are valid YAML double-quoted scalars, which keeps colons and
/// quotes in descriptions from breaking the frontmatter.
fn yaml_str(value: &str) -> String {
    serde_json::to_string(value).expect("strings serialize")
}

fn agent_forwarder(host: BuiltIn, agent: Listed, agents: &[Listed], marker: Option<&str>) -> String {
    let as_host = Host::BuiltIn(host);
    forwarder_file(
        host,
        agent.name(),
        &forwarder_description(agent, &as_host),
        &forwarder_body(Some(agent), &as_host, agents),
        marker,
    )
}

fn generic_forwarder(host: BuiltIn, agents: &[Listed]) -> String {
    let as_host = Host::BuiltIn(host);
    forwarder_file(
        host,
        FORWARD,
        &forward_description(&as_host, agents),
        &forwarder_body(None, &as_host, agents),
        None,
    )
}

/// A forwarder as `host` reads its subagent definitions. `marker` is the line
/// brigade knows the forwarders it installs by, written as a comment.
fn forwarder_file(host: BuiltIn, name: &str, description: &str, body: &str, marker: Option<&str>) -> String {
    let HostFacts {
        format,
        shell_tool,
        forwarder_model: model,
        ..
    } = host.host_facts();
    let marker = marker.map(|marker| format!("# {marker}\n")).unwrap_or_default();
    match format {
        Format::Markdown(Frontmatter { tools, settings }) => {
            let mut fields = vec![
                format!("name: {name}"),
                format!("description: {}", yaml_str(description)),
                format!("model: {model}"),
                match tools {
                    ToolList::Commas => format!("tools: {shell_tool}"),
                    ToolList::Yaml => format!("tools: [{shell_tool}]"),
                },
            ];
            fields.extend(settings.iter().map(|(key, value)| format!("{key}: {value}")));
            format!("---\n{marker}{}\n---\n\n{body}", fields.join("\n"))
        }
        Format::Toml { effort } => {
            let role = CodexRole {
                name,
                description,
                model,
                model_reasoning_effort: effort,
                developer_instructions: body,
            };
            format!("{marker}{}", toml::to_string(&role).expect("roles serialize"))
        }
    }
}

#[derive(Serialize)]
struct CodexRole<'a> {
    name: &'a str,
    description: &'a str,
    model: &'a str,
    model_reasoning_effort: Effort,
    developer_instructions: &'a str,
}

fn skill(template: &str, agents: &[Listed]) -> Result<String, String> {
    let start = template
        .find(ROSTER_START)
        .ok_or_else(|| format!("{SKILL_FILE} has no `{ROSTER_START}` marker"))?;
    let end = template
        .find(ROSTER_END)
        .ok_or_else(|| format!("{SKILL_FILE} has no `{ROSTER_END}` marker"))?;
    let mut table = String::from("| Agent | Runs in | Model | Effort | What it is |\n|---|---|---|---|---|\n");
    for Listed { agent, route } in agents {
        table.push_str(&format!(
            "| `{}` | {} | `{}` | {} | {} |\n",
            agent.name,
            route.harness.product(),
            route.model,
            route.effort.map_or("harness default".to_string(), |e| e.to_string()),
            agent.description,
        ));
    }
    Ok(format!(
        "{}{ROSTER_START}\n{table}{}",
        &template[..start],
        &template[end..]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn hosts_get_forwarders_only_for_other_harnesses() {
        let roster = Roster::from_test_toml(
            r#"
[[account]]
name = "claude"
harness = "claude"
[[account.agent]]
name = "claude-test"
model = "example-model"
description = "Test agent for Claude Code"

[[account]]
name = "codex"
harness = "codex"
[[account.agent]]
name = "codex-test"
model = "example-model"
description = "Test agent for Codex"

[[account]]
name = "agy"
harness = "agy"
[[account.agent]]
name = "agy-test"
model = "example-model"
description = "Test agent for agy"
"#,
        );
        let skill = format!("{ROSTER_START}\n{ROSTER_END}\n");
        let files = plugin_files(&roster, "0.0.0", &skill).unwrap();
        let names_in = |dir: &str| -> Vec<String> {
            let mut names: Vec<String> = files
                .iter()
                .filter(|(path, _)| path.parent() == Some(Path::new(dir)))
                .map(|(path, _)| path.file_stem().unwrap().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names_in("plugin/claude/agents"), ["agy-test", "codex-test", "forward"]);
        assert_eq!(names_in("plugin/codex/agents"), ["agy-test", "claude-test", "forward"]);
        assert_eq!(names_in("plugin/agents"), ["claude-test", "codex-test", "forward"]);

        let manifest = &files
            .iter()
            .find(|(p, _)| p.ends_with(".claude-plugin/plugin.json"))
            .unwrap()
            .1;
        let listed: serde_json::Value = serde_json::from_str(manifest).unwrap();
        let mut agents: Vec<String> = serde_json::from_value(listed["agents"].clone()).unwrap();
        agents.sort();
        assert_eq!(
            agents,
            [
                "./claude/agents/agy-test.md",
                "./claude/agents/codex-test.md",
                "./claude/agents/forward.md",
            ]
        );
    }
}
