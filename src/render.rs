//! Renders the plugin from the built-in roster: each harness's agent
//! definitions, the plugin manifests and the skills, from their templates. The
//! output is committed, because marketplaces install the plugin straight from
//! git; `cargo run --example generate` applies `sync_plan` and a test fails
//! while it has anything to do.

use crate::custom;
use crate::effort::Effort;
use crate::harness::{BuiltIn, Host};
use crate::install::{INSTALLED_MARK, InstalledFile};
use crate::json;
use crate::report::{EXIT_LIMITED, WAIT_SLICE_SECS};
use crate::roster::{Agent, FORWARD, Roster, Route};
use crate::runs::KEEP_RUNS;
use crate::settings::{DEFAULT_LEASE_SECS, MAX_DEPTH};
use crate::time::DAY_SECS;
use crate::words::listing;
use serde::Serialize;
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const PLUGIN_DIR: &str = "plugin";

/// The plugin's skills: `brigade`, how to start the agents, and `orchestrate`,
/// how to share work out across all of them.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Skill {
    Brigade,
    Orchestrate,
}

impl Skill {
    const ALL: [Skill; 2] = [Skill::Brigade, Skill::Orchestrate];

    fn name(self) -> &'static str {
        match self {
            Skill::Brigade => "brigade",
            Skill::Orchestrate => "orchestrate",
        }
    }

    /// The skill as written, with `{{name}}` where render fills in a roster
    /// fact or a constant.
    fn template(self) -> PathBuf {
        PathBuf::from(format!("skills/{}/SKILL.template.md", self.name()))
    }

    fn file(self) -> PathBuf {
        plugin_path(&format!("skills/{}/SKILL.md", self.name()))
    }

    /// What render fills the template's placeholders with.
    fn values(self, agents: &[Listed]) -> Vec<(String, String)> {
        match self {
            Skill::Brigade => brigade_skill_values(agents),
            Skill::Orchestrate => Vec::new(),
        }
    }
}

const DESCRIPTION: &str = env!("CARGO_PKG_DESCRIPTION");
const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
const LICENSE: &str = env!("CARGO_PKG_LICENSE");
const AUTHOR: &str = "Stephen D'Amico";
const AUTHOR_URL: &str = "https://github.com/sddamico";
const KEYWORDS: [&str; 5] = ["subagents", "multi-agent", "codex", "antigravity", "claude-code"];

/// How a built-in host takes brigade's forwarders.
struct HostFacts {
    /// Where the plugin keeps the host's forwarders, under `plugin/`.
    plugin_dir: &'static str,
    format: Format,
    /// The host's shell tool, which forwarders start runs with.
    shell_tool: &'static str,
    /// What a forwarder's description says about worktrees. Hosts read subagent
    /// descriptions every time but load the skill only sometimes, so the one
    /// thing that doubles up worktrees is said there.
    worktree_hint: &'static str,
    /// What a forwarder does about the host's sandbox, as a paragraph under
    /// the shell call that starts a run. `{name}` stands for the agent and
    /// `{shell_tool}` for the host's shell tool. Empty when there's nothing to
    /// do about it.
    sandbox: &'static str,
    native: Native,
    /// Forwarders only pass a task along, so each host runs them on the
    /// smallest model that relays replies faithfully, or on the session's own
    /// (`inherit`) where no smaller one does.
    forwarder_model: &'static str,
}

/// How a host runs its own family on its ordinary subagents.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Native {
    /// Its subagents pick a model, so they run the whole family, as this says.
    AnyModel(&'static str),
    /// Its subagents run on the session's model alone, as this says, so they
    /// run an agent of its family only from a session on that agent's model,
    /// and its forwarders cover the family from any other.
    SessionModel(&'static str),
}

/// How a host reads its subagent definitions.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Format {
    /// Markdown with YAML frontmatter.
    Markdown(Frontmatter),
    /// A TOML agent role, with Codex's keys, which runs the forwarder at
    /// `effort`.
    Toml { effort: Effort },
}

/// What a host's frontmatter holds beyond the forwarder's name, description
/// and model.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Frontmatter {
    tools: ToolList,
    /// Further keys, in order, with their values as written.
    settings: &'static [(&'static str, &'static str)],
}

/// How a host's frontmatter lists the tools a forwarder may use.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ToolList {
    /// A comma-separated string, as Claude Code reads it.
    Commas,
    /// A YAML list, as agy reads it.
    Yaml,
}

impl Format {
    fn extension(self) -> &'static str {
        match self {
            Format::Markdown(_) => "md",
            Format::Toml { .. } => "toml",
        }
    }
}

fn host_facts(host: BuiltIn) -> HostFacts {
    match host {
        BuiltIn::Claude => HostFacts {
            plugin_dir: "claude/agents",
            format: Format::Markdown(Frontmatter {
                tools: ToolList::Commas,
                settings: &[],
            }),
            shell_tool: "Bash",
            worktree_hint: " For its own worktree, write \"use your own worktree\" in the prompt and leave the \
                Agent call's `isolation` unset; brigade makes the worktree.",
            sandbox: "",
            native: Native::AnyModel("the Agent tool with `model` set"),
            // haiku paraphrased long replies, and once a [brigade] line, despite the instructions.
            forwarder_model: "sonnet",
        },
        BuiltIn::Codex => HostFacts {
            plugin_dir: "codex/agents",
            format: Format::Toml { effort: Effort::Low },
            shell_tool: "shell",
            worktree_hint: " For its own worktree, write \"use your own worktree\" in the message.",
            sandbox: "\n\n   Run this and every brigade call after it with `sandbox_permissions: \
                \"require_escalated\"` and the justification \"brigade starts {name}'s own CLI, which needs the \
                network and its own config\". Inside Codex's sandbox, brigade refuses to start a run. If the call \
                fails before brigade even runs (\"read-only file system\", say), that's the sandbox too: reply that \
                brigade needs escalated permissions in this session.",
            native: Native::AnyModel("`spawn_agent` with `model` set"),
            // gpt-6-luna reworded about one relay in four.
            forwarder_model: "gpt-6.1-terra",
        },
        BuiltIn::Agy => HostFacts {
            plugin_dir: "agents",
            format: Format::Markdown(Frontmatter {
                tools: ToolList::Yaml,
                // The forwarder's shell call starts other CLIs, which need
                // the network and their own config dirs, so it can't run in
                // agy's terminal sandbox.
                settings: &[("commandExecutionPolicy", "eager"), ("mainAgent", "false")],
            }),
            shell_tool: "run_command",
            worktree_hint: " For its own worktree, write \"use your own worktree\" in the prompt and leave \
                `Workspace` unset; brigade makes the worktree.",
            sandbox: "\n\n   If {shell_tool} offers a `BypassSandbox` parameter, set it to true on this call \
                and on every brigade call after it. brigade starts another agent's CLI, which needs the network and \
                its own config, out of reach of agy's terminal sandbox. Without a sandbox there's no such parameter; \
                leave it out.",
            native: Native::SessionModel("`invoke_subagent` and `TypeName: \"self\"`"),
            // The session's own model: agy's tiers all draw on its Gemini
            // allowance, which runs out apart from its Claude one, and a
            // forwarder that can't start leaves a Claude-hosted session with
            // no brigade at all.
            forwarder_model: "inherit",
        },
    }
}

/// The shell tool forwarders in `host` start runs with.
fn shell_tool(host: &Host) -> &str {
    match host {
        Host::BuiltIn(built_in) => host_facts(*built_in).shell_tool,
        Host::Custom { spec, .. } => &spec.shell_tool,
    }
}

/// Directories whose every file is generated, so the generator deletes what it
/// no longer writes.
fn generated_dirs() -> Vec<PathBuf> {
    BuiltIn::ALL
        .into_iter()
        .map(|host| plugin_path(host_facts(host).plugin_dir))
        .collect()
}

/// An agent as a host's session sees it, over all its routes.
struct Listed<'a> {
    roster: &'a Roster,
    agent: &'a Agent,
    routes: Vec<&'a Route>,
}

impl<'a> Listed<'a> {
    fn name(&self) -> &'a str {
        &self.agent.name
    }

    fn family_route(&self) -> &'a Route {
        self.roster.family_route(self.agent)
    }

    fn forwarded_in(&self, host: &Host) -> bool {
        self.roster.forwards(host, self.agent)
    }

    /// The products a run may land in, in route order.
    fn products(&self) -> String {
        let products: Vec<&str> = distinct(self.routes.iter().map(|route| route.harness.product()));
        listing(&products, "or")
    }

    fn models(&self) -> Vec<&'a str> {
        distinct(self.routes.iter().map(|route| route.model.as_str()))
    }

    /// Every effort a route takes, since a run that asks for one goes to the
    /// routes that take it.
    fn efforts(&self) -> Vec<Effort> {
        let mut efforts: Vec<Effort> = self
            .routes
            .iter()
            .flat_map(|route| route.efforts.iter().copied())
            .collect();
        efforts.sort();
        efforts.dedup();
        efforts
    }
}

fn distinct<'a>(items: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    items.filter(|item| seen.insert(*item)).collect()
}

fn listed(roster: &Roster) -> Vec<Listed<'_>> {
    roster
        .agents()
        .iter()
        .map(|agent| Listed {
            roster,
            agent,
            routes: roster.routes(&agent.name),
        })
        .collect()
}

fn forwarded<'a, 'b>(host: &Host, agents: &'b [Listed<'a>]) -> Vec<&'b Listed<'a>> {
    agents.iter().filter(|a| a.forwarded_in(host)).collect()
}

fn own_family<'a, 'b>(host: &Host, agents: &'b [Listed<'a>]) -> Vec<&'b Listed<'a>> {
    agents.iter().filter(|a| !a.forwarded_in(host)).collect()
}

fn names<'a>(agents: &[&Listed<'a>]) -> Vec<&'a str> {
    agents.iter().map(|a| a.name()).collect()
}

/// What brings the committed plugin under `root`, the repo, in line with
/// `roster`: the files whose contents differ, and the generated files no
/// longer written. Paths are relative to `root`.
pub struct SyncPlan {
    pub write: Vec<(PathBuf, String)>,
    pub remove: Vec<PathBuf>,
}

pub fn sync_plan(root: &Path, roster: &Roster, version: &str) -> Result<SyncPlan, String> {
    let templates = Skill::ALL
        .into_iter()
        .map(|skill| {
            let path = skill.template();
            fs::read_to_string(root.join(&path))
                .map(|template| (skill, template))
                .map_err(|e| format!("can't read {}: {e}", path.display()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let files = plugin_files(roster, version, &templates)?;
    let mut remove = Vec::new();
    for dir in generated_dirs() {
        let entries = match fs::read_dir(root.join(&dir)) {
            Ok(entries) => entries,
            // A host added since the last generate has no directory yet.
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("can't read {}: {e}", dir.display())),
        };
        for entry in entries {
            let rel = dir.join(
                entry
                    .map_err(|e| format!("can't read {}: {e}", dir.display()))?
                    .file_name(),
            );
            if !files.iter().any(|(path, _)| *path == rel) {
                remove.push(rel);
            }
        }
    }
    remove.sort();
    let write = files
        .into_iter()
        .filter(|(path, contents)| fs::read_to_string(root.join(path)).ok().as_deref() != Some(contents.as_str()))
        .collect();
    Ok(SyncPlan { write, remove })
}

fn plugin_files(
    roster: &Roster,
    version: &str,
    skill_templates: &[(Skill, String)],
) -> Result<Vec<(PathBuf, String)>, String> {
    let agents = listed(roster);
    let mut files = vec![
        (PathBuf::from(".claude-plugin/marketplace.json"), marketplace(version)),
        (
            plugin_path(".claude-plugin/plugin.json"),
            claude_manifest(version, &agents),
        ),
        (plugin_path(".codex-plugin/plugin.json"), codex_manifest(version)),
        (plugin_path(".antigravity-plugin/plugin.json"), agy_manifest(version)),
        (plugin_path(CLAUDE_MCP_FILE), mcp_servers()),
        (plugin_path(AGY_MCP_FILE), mcp_servers()),
    ];
    for (skill, template) in skill_templates {
        files.push((skill.file(), fill(&skill.template(), template, &skill.values(&agents))?));
    }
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

/// The forwarders the published plugin can't ship, because they come from the
/// user's roster:
/// - in the built-in hosts, one for each of the user's own agents the host
///   forwards. A user entry that replaces a built-in agent keeps the plugin's
///   forwarder
/// - in a custom harness that can host, one for each agent it forwards, plus
///   `forward`, as the plugin gives the built-in hosts
///
/// Every host of the roster is listed, with no files when it gets none, so
/// the ones brigade wrote there earlier can be removed.
pub fn installed_forwarders(roster: &Roster, built_in_roster: &Roster) -> Vec<(Host, Vec<InstalledFile>)> {
    let agents = listed(roster);
    // The plugin ships a forwarder for every agent of the built-in roster.
    let own: Vec<&Listed> = agents
        .iter()
        .filter(|listed| built_in_roster.agent(listed.name()).is_none())
        .collect();
    roster
        .hosts()
        .iter()
        .map(|host| {
            let files = match host {
                Host::BuiltIn(built_in) => own
                    .iter()
                    .filter(|agent| agent.forwarded_in(host))
                    .map(|agent| InstalledFile {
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
    format!("{name}.{}", host_facts(host).format.extension())
}

/// Where the plugin keeps `host`'s forwarder `name`, under `plugin/`.
fn plugin_rel(host: BuiltIn, name: &str) -> String {
    format!("{}/{}", host_facts(host).plugin_dir, file_name(host, name))
}

fn plugin_file(host: BuiltIn, name: &str) -> PathBuf {
    plugin_path(&plugin_rel(host, name))
}

fn pretty(value: serde_json::Value) -> String {
    json::pretty(&value) + "\n"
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
        "license": LICENSE,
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
        "license": LICENSE,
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
                "Use $brigade to send a team of three sonnet subagents to research this.",
            ],
        },
    }))
}

/// Claude Code and agy each find a plugin's MCP servers in a file by its name
/// alone, and agy ignores a manifest that points elsewhere.
const CLAUDE_MCP_FILE: &str = ".mcp.json";
const AGY_MCP_FILE: &str = "mcp_config.json";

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
        "license": LICENSE,
        "keywords": KEYWORDS,
    }))
}

fn asks_for(name: &str) -> String {
    format!(
        "Use when the user asks for {name} by name: \"spin up {name}\", \"ask {name}\", \
         \"have {name} review this\", \"a team of {name} subagents\"."
    )
}

fn forwarder_description(listed: &Listed, host: &Host) -> String {
    let agent = listed.agent;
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
        listed.products(),
        asks_for(&agent.name),
        worktree_hint(host),
    )
}

fn worktree_hint(host: &Host) -> &'static str {
    match host {
        Host::BuiltIn(built_in) => host_facts(*built_in).worktree_hint,
        Host::Custom { .. } => " For its own worktree, write \"use your own worktree\" in the prompt.",
    }
}

/// The host's own family, when its ordinary subagents run all of it, and how.
/// brigade doesn't know whether a custom host's subagents can pick a model, so
/// its forwarders cover its own family too, as agy's do (neon from a session
/// on another model).
fn native_family<'a>(host: &Host, agents: &[Listed<'a>]) -> Option<(BuiltIn, Vec<&'a str>, &'static str)> {
    let Host::BuiltIn(built_in) = host else { return None };
    let Native::AnyModel(how) = host_facts(*built_in).native else {
        return None;
    };
    Some((*built_in, names(&own_family(host, agents)), how))
}

/// How a session on one of `agent`'s model ids with an effort in it, which
/// agy lists beside the bare one, is on that agent's model.
fn effort_id_example(agent: &Listed) -> String {
    format!("`{}-{}` is {}'s", agent.family_route().model, Effort::Low, agent.name())
}

fn forward_description(host: &Host, agents: &[Listed]) -> String {
    let mut description = "Hands a task to a brigade agent that has no subagent of its own here, such as one from \
        the user's roster (~/.config/brigade/roster.toml). Start the prompt with `agent: <name>`; \
        `brigade agents` shows the roster."
        .to_string();
    let family = own_family(host, agents);
    let native = match host {
        Host::BuiltIn(built_in) => Some((*built_in, host_facts(*built_in).native)),
        Host::Custom { .. } => None,
    };
    match (native, family.first()) {
        (_, None) => {}
        (Some((_, Native::AnyModel(how))), Some(_)) => {
            description.push_str(&format!(" Not for {}: run those on {how}.", names(&family).join(", ")));
        }
        (Some((built_in, Native::SessionModel(how))), Some(example)) => {
            let named: Vec<String> = family
                .iter()
                .map(|agent| format!("{} (`{}`)", agent.name(), agent.family_route().model))
                .collect();
            let named: Vec<&str> = named.iter().map(String::as_str).collect();
            description.push_str(&format!(
                " Also for {}, or an agent from the user's roster that runs in {} with no env or args on it or its account, \
                 when this session runs on another model. From a session on the agent's model, at any effort ({}), \
                 run it with {how} instead.",
                listing(&named, "or"),
                built_in.product(),
                effort_id_example(example),
            ));
        }
        (None, Some(_)) => {
            description.push_str(&format!(
                " Also for {} when this session runs on another model.",
                listing(&names(&family), "or")
            ));
        }
    }
    description.push_str(worktree_hint(host));
    description
}

/// The instructions every forwarder follows. `agent` is None for the generic
/// forwarder, which reads the agent's name from the request.
fn forwarder_body(agent: Option<&Listed>, host: &Host, agents: &[Listed]) -> String {
    let shell_tool = shell_tool(host);
    let (intro, name, effort) = match agent {
        Some(listed) => {
            let levels: Vec<&str> = listed.efforts().iter().map(|e| e.as_str()).collect();
            (
                format!(
                    "You hand one task to the brigade agent `{}`, which runs in {}, and pass back its reply.",
                    listed.name(),
                    listed.products(),
                ),
                listed.name().to_string(),
                if levels.is_empty() {
                    format!(
                        "never: {name} takes no effort levels. If it names one, don't run anything: reply that {name} \
                         takes none",
                        name = listed.name()
                    )
                } else {
                    format!(
                        "when it names one of: {}. If it names an effort that isn't on that list, don't run \
                         anything: reply that {} doesn't take that effort and which ones it does",
                        levels.join(", "),
                        listed.name()
                    )
                },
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
                    listing(&names, "or"),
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
        Host::BuiltIn(built_in) => custom::fill(
            host_facts(*built_in).sandbox,
            &[("name", &name), ("shell_tool", shell_tool)],
        ),
        Host::Custom { .. } => String::new(),
    };
    let fallback_example = agents
        .iter()
        .map(Listed::name)
        .find(|other| *other != name)
        .map(|other| format!(" (\"fall back to {other}\")"))
        .unwrap_or_default();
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
   - `--fallback <agent>` when it names an agent to switch to if {name} hits a usage limit{fallback_example}, \
or `--no-fallback` when it says not to switch
   - `--wait` when it asks to wait out a usage limit (\"wait for its limit to reset\") rather than end
   - `--account <account>` when it names the account to run on (\"use the work account\"); otherwise brigade \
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
    json::compact(value)
}

fn agent_forwarder(host: BuiltIn, agent: &Listed, agents: &[Listed], marker: Option<&str>) -> String {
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
    } = host_facts(host);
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
            #[expect(
                clippy::expect_used,
                reason = "a role is a flat struct of strings, which TOML always holds"
            )]
            let role = toml::to_string(&role).expect("roles serialize");
            format!("{marker}{role}")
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

/// The roster facts and constants the brigade skill's template names.
fn brigade_skill_values(agents: &[Listed]) -> Vec<(String, String)> {
    let own = |host: BuiltIn| own_family(&Host::BuiltIn(host), agents);
    let own_names = |host: BuiltIn| names(&own(host));
    let own_models = |host: BuiltIn| {
        let models: Vec<&str> = own(host).iter().map(|a| a.family_route().model.as_str()).collect();
        model_choice(&models)
    };
    let mut values = vec![
        ("agent_names", names(&agents.iter().collect::<Vec<_>>()).join(", ")),
        ("roster_table", roster_table(agents)),
        ("claude_own_models", own_models(BuiltIn::Claude)),
        ("codex_own_models", own_models(BuiltIn::Codex)),
        ("codex_own_or", listing(&own_names(BuiltIn::Codex), "or")),
        ("agy_own_or", listing(&own_names(BuiltIn::Agy), "or")),
        (
            "agy_effort_id_example",
            own(BuiltIn::Agy)
                .first()
                .map(|agent| effort_id_example(agent))
                .unwrap_or_default(),
        ),
        ("agy_shell_tool", host_facts(BuiltIn::Agy).shell_tool.to_string()),
        ("wait_slice_secs", WAIT_SLICE_SECS.to_string()),
        ("max_depth", MAX_DEPTH.to_string()),
        ("lease_secs", DEFAULT_LEASE_SECS.to_string()),
        ("limited_exit_code", EXIT_LIMITED.to_string()),
        ("keep_runs_days", (KEEP_RUNS.as_secs() / DAY_SECS).to_string()),
        ("forward", FORWARD.to_string()),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), value))
    .collect::<Vec<_>>();
    for host in BuiltIn::ALL {
        let forwarded = names(&forwarded(&Host::BuiltIn(host), agents));
        values.push((format!("{}_own", host.name()), listing(&own_names(host), "and")));
        values.push((format!("{}_forwarded", host.name()), listing(&forwarded, "and")));
    }
    values
}

/// `model: "<first>"` (or `<second>`, ...), for a subagent tool's model.
fn model_choice(models: &[&str]) -> String {
    match models {
        [] => String::new(),
        [first] => format!("`model: \"{first}\"`"),
        [first, rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|model| format!("`{model}`")).collect();
            format!("`model: \"{first}\"` (or {})", rest.join(", "))
        }
    }
}

fn roster_table(agents: &[Listed]) -> String {
    let mut rows = vec![
        "| Agent | Runs in | Model | What it is |".to_string(),
        "|---|---|---|---|".to_string(),
    ];
    for agent in agents {
        let models: Vec<String> = agent.models().iter().map(|model| format!("`{model}`")).collect();
        let models: Vec<&str> = models.iter().map(String::as_str).collect();
        rows.push(format!(
            "| `{}` | {} | {} | {} |",
            agent.name(),
            agent.products(),
            listing(&models, "or"),
            agent.agent.description,
        ));
    }
    rows.join("\n")
}

fn placeholder(name: &str) -> String {
    format!("{{{{{name}}}}}")
}

/// A skill's template, read from `at`, with its placeholders filled. A
/// placeholder render doesn't fill, or a value the template doesn't use, is an
/// error, so a fact can't drop out of the skill or be left as written.
fn fill(at: &Path, template: &str, values: &[(String, String)]) -> Result<String, String> {
    let at = at.display();
    let mut out = String::new();
    let mut used = HashSet::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once("{{") {
        out.push_str(before);
        let (name, tail) = after
            .split_once("}}")
            .ok_or_else(|| format!("{at} has a `{{{{` with no `}}}}` after it"))?;
        let (_, value) = values
            .iter()
            .find(|(n, _)| n == name)
            .ok_or_else(|| format!("{at} has {}, which render doesn't fill", placeholder(name)))?;
        out.push_str(value);
        used.insert(name);
        rest = tail;
    }
    out.push_str(rest);
    match values.iter().find(|(name, _)| !used.contains(name.as_str())) {
        Some((name, _)) => Err(format!("{at} doesn't use {}", placeholder(name))),
        None => Ok(out),
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "a test writes its fixtures straight to its own directory"
)]
mod tests {
    use super::*;

    fn templates() -> Vec<(Skill, String)> {
        vec![
            (
                Skill::Brigade,
                include_str!("../skills/brigade/SKILL.template.md").into(),
            ),
            (
                Skill::Orchestrate,
                include_str!("../skills/orchestrate/SKILL.template.md").into(),
            ),
        ]
    }

    /// One agent of its own on each built-in harness, and two on Codex.
    fn three_hosts() -> Roster {
        Roster::from_test_toml(
            r#"
[[account]]
name = "claude"
harness = "claude"
[[account.agent]]
name = "claude-test"
model = "claude-model"
description = "Test agent for Claude Code"

[[account]]
name = "codex"
harness = "codex"
[[account.agent]]
name = "codex-a"
model = "codex-model-a"
description = "Test agent for Codex"
[[account.agent]]
name = "codex-b"
model = "codex-model-b"
description = "Another test agent for Codex"

[[account]]
name = "agy"
harness = "agy"
[[account.agent]]
name = "agy-test"
model = "agy-model"
description = "Test agent for agy"
"#,
        )
    }

    fn file<'a>(files: &'a [(PathBuf, String)], path: &str) -> &'a str {
        &files.iter().find(|(p, _)| p == Path::new(path)).unwrap().1
    }

    #[test]
    fn hosts_get_forwarders_only_for_other_harnesses() {
        let files = plugin_files(&three_hosts(), "0.0.0", &templates()).unwrap();
        let names_in = |dir: &str| -> Vec<String> {
            let mut names: Vec<String> = files
                .iter()
                .filter(|(path, _)| path.parent() == Some(Path::new(dir)))
                .map(|(path, _)| path.file_stem().unwrap().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(
            names_in("plugin/claude/agents"),
            ["agy-test", "codex-a", "codex-b", "forward"]
        );
        assert_eq!(names_in("plugin/codex/agents"), ["agy-test", "claude-test", "forward"]);
        assert_eq!(
            names_in("plugin/agents"),
            ["claude-test", "codex-a", "codex-b", "forward"]
        );

        let manifest: serde_json::Value =
            serde_json::from_str(file(&files, "plugin/.claude-plugin/plugin.json")).unwrap();
        let mut agents: Vec<String> = serde_json::from_value(manifest["agents"].clone()).unwrap();
        agents.sort();
        assert_eq!(
            agents,
            [
                "./claude/agents/agy-test.md",
                "./claude/agents/codex-a.md",
                "./claude/agents/codex-b.md",
                "./claude/agents/forward.md",
            ]
        );
    }

    #[test]
    fn agys_forward_leaves_its_own_family_to_self_only_from_a_session_on_the_agents_model() {
        let files = plugin_files(&three_hosts(), "0.0.0", &templates()).unwrap();
        let forward = file(&files, "plugin/agents/forward.md");
        assert!(
            forward.contains(
                "Also for agy-test (`agy-model`), or an agent from the user's roster that runs in Antigravity"
            ),
            "{forward}"
        );
        assert!(
            forward.contains(
                r#"From a session on the agent's model, at any effort (`agy-model-low` is agy-test's), run it with `invoke_subagent` and `TypeName: \"self\"` instead."#
            ),
            "{forward}"
        );
        let suffixed = crate::harness::model_id(&crate::harness::Harness::BuiltIn(BuiltIn::Agy), "agy-model-low");
        assert_eq!(
            suffixed.model, "agy-model",
            "the example is an id agy's rule reads as the model"
        );
        assert!(!forward.contains("don't run anything"), "{forward}");
    }

    #[test]
    fn a_forwarders_fallback_example_is_another_agent() {
        let files = plugin_files(&three_hosts(), "0.0.0", &templates()).unwrap();
        let forwarders: Vec<(&PathBuf, &String)> = files
            .iter()
            .filter(|(path, _)| path.parent().is_some_and(|dir| dir.ends_with("agents")))
            .map(|(path, contents)| (path, contents))
            .collect();
        assert!(!forwarders.is_empty());
        for (path, contents) in forwarders {
            let name = path.file_stem().unwrap().to_string_lossy();
            assert!(
                contents.contains(r#"("fall back to "#) || contents.contains(r#"(\"fall back to "#),
                "{path:?}"
            );
            assert!(!contents.contains(&format!("fall back to {name}")), "{path:?}");
        }
        assert!(file(&files, "plugin/agents/claude-test.md").contains(r#"("fall back to codex-a")"#));
    }

    #[test]
    fn the_skill_names_each_hosts_own_agents_and_its_forwarded_ones() {
        let roster = three_hosts();
        let values = brigade_skill_values(&listed(&roster));
        let value = |name: &str| values.iter().find(|(n, _)| n == name).unwrap().1.as_str();
        assert_eq!(value("claude_own"), "claude-test");
        assert_eq!(value("claude_own_models"), r#"`model: "claude-model"`"#);
        assert_eq!(value("claude_forwarded"), "codex-a, codex-b and agy-test");
        assert_eq!(value("codex_own"), "codex-a and codex-b");
        assert_eq!(value("codex_own_or"), "codex-a or codex-b");
        assert_eq!(
            value("codex_own_models"),
            r#"`model: "codex-model-a"` (or `codex-model-b`)"#
        );
        assert_eq!(value("codex_forwarded"), "claude-test and agy-test");
        assert_eq!(value("agy_own"), "agy-test");
        assert_eq!(value("agy_effort_id_example"), "`agy-model-low` is agy-test's");
        assert_eq!(value("agy_forwarded"), "claude-test, codex-a and codex-b");
        assert_eq!(value("agent_names"), "claude-test, codex-a, codex-b, agy-test");
    }

    #[test]
    fn a_placeholder_the_template_uses_and_render_doesnt_know_is_an_error() {
        let values = [("known".to_string(), "filled".to_string())];
        assert_eq!(
            fill(Path::new("t"), "{{known}} here", &values),
            Ok("filled here".to_string())
        );
        let error = fill(Path::new("t"), "{{known}} and {{unknown}}", &values).unwrap_err();
        assert!(error.contains("{{unknown}}, which render doesn't fill"), "{error}");
        let error = fill(Path::new("t"), "{{known}} and {{known", &values).unwrap_err();
        assert!(error.contains("has a `{{` with no `}}` after it"), "{error}");
    }

    #[test]
    fn a_value_the_template_doesnt_use_is_an_error() {
        let values = [("known".to_string(), "filled".to_string())];
        let error = fill(Path::new("t"), "no placeholders", &values).unwrap_err();
        assert!(error.contains("doesn't use {{known}}"), "{error}");
    }

    #[test]
    fn the_codex_plugin_passes_every_variable_settings_reads() {
        use crate::settings::{Probes, Settings};
        use crate::vars::Env;
        let manifest: serde_json::Value = serde_json::from_str(&codex_manifest("0.0.0")).unwrap();
        let passed: Vec<&str> = manifest["mcpServers"]["brigade"]["env_vars"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        let shell = [
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", "/home/u/config"),
            ("XDG_STATE_HOME", "/home/u/state"),
            ("BRIGADE_DEPTH", "2"),
            ("BRIGADE_LEASE_SECS", "7"),
            ("CLAUDE_CONFIG_DIR", "/home/u/claude"),
            ("CODEX_HOME", "/home/u/codex"),
        ];
        let read = |pairs: Vec<(&str, &str)>| {
            let clock = std::sync::Arc::new(crate::time::FixedClock::at(0));
            let s = Settings::new(Env::from_pairs(pairs), Probes::default(), clock).unwrap();
            let agents_dirs = [BuiltIn::Claude, BuiltIn::Codex].map(|host| s.agents_dir(&Host::BuiltIn(host)).unwrap());
            (s.roster_file, s.state_dir, s.depth, s.lease, agents_dirs)
        };
        // Codex passes HOME and the variables the plugin names, and no others.
        let in_codex = shell
            .iter()
            .copied()
            .filter(|(name, _)| *name == "HOME" || passed.contains(name))
            .collect();
        assert_eq!(read(in_codex), read(shell.to_vec()));
    }

    #[test]
    fn a_sync_plan_writes_what_differs_and_removes_only_stale_generated_files() {
        let root = tempfile::tempdir().unwrap();
        let at = |rel: &str| root.path().join(rel);
        for (skill, template) in templates() {
            let path = root.path().join(skill.template());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, template).unwrap();
        }
        let roster = three_hosts();

        let plan = sync_plan(root.path(), &roster, "0.0.0").unwrap();
        assert!(plan.remove.is_empty());
        for (path, contents) in plan.write {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        fs::write(at("plugin/claude/agents/gone.md"), "an agent no longer in the roster").unwrap();
        fs::write(at("plugin/skills/brigade/notes.md"), "not in a generated directory").unwrap();
        fs::write(at("plugin/codex/agents/claude-test.toml"), "edited by hand").unwrap();

        let plan = sync_plan(root.path(), &roster, "0.0.0").unwrap();
        let written: Vec<&Path> = plan.write.iter().map(|(path, _)| path.as_path()).collect();
        assert_eq!(written, [Path::new("plugin/codex/agents/claude-test.toml")]);
        assert_eq!(plan.remove, [PathBuf::from("plugin/claude/agents/gone.md")]);
    }

    #[test]
    fn a_forwarder_names_every_harness_and_effort_its_agents_routes_have() {
        let roster = Roster::from_test_toml(
            r#"
[[account]]
name = "first"
harness = "claude"
[[account.agent]]
name = "lab"
model = "lab-claude"
description = "Test agent"
efforts = ["low"]

[[account]]
name = "second"
harness = "agy"
[[account.agent]]
name = "lab"
model = "lab-agy"
description = "Test agent"
efforts = ["high"]
"#,
        );
        let files = plugin_files(&roster, "0.0.0", &templates()).unwrap();
        let forwarder = file(&files, "plugin/codex/agents/lab.toml");
        assert!(
            forwarder.contains("which runs in Claude Code or Antigravity"),
            "{forwarder}"
        );
        assert!(forwarder.contains("when it names one of: low, high."), "{forwarder}");
        let skill = file(&files, "plugin/skills/brigade/SKILL.md");
        assert!(
            skill.contains("| `lab` | Claude Code or Antigravity | `lab-claude` or `lab-agy` | Test agent |"),
            "{skill}"
        );
    }

    #[test]
    fn a_forwarder_never_passes_an_effort_to_an_agent_that_takes_none() {
        let roster = Roster::from_test_toml(
            r#"
[[account]]
name = "local"
harness = "claude"
[[account.agent]]
name = "lab"
model = "example-model-30b"
description = "Test agent"
efforts = []
"#,
        );
        let files = plugin_files(&roster, "0.0.0", &templates()).unwrap();
        let forwarder = file(&files, "plugin/codex/agents/lab.toml");
        assert!(
            forwarder.contains("- `--effort <level>` never: lab takes no effort levels."),
            "{forwarder}"
        );
    }
}
