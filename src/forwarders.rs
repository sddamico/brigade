//! The forwarders brigade puts in each host: subagent definitions that hand a
//! task to an agent of another harness. The plugin ships the built-in roster's,
//! and `brigade install-agents` writes those of the user's own.

use crate::report::WAIT_SLICE_SECS;
use brigade_backend::install::{INSTALLED_MARK, InstalledFile};
use brigade_backend::json;
use brigade_domain::custom;
use brigade_domain::effort::Effort;
use brigade_domain::harness::{BuiltIn, Host};
use brigade_domain::roster::{Agent, FORWARD, Roster, Route};
use brigade_domain::words::listing;
use serde::Serialize;
use std::collections::HashSet;

/// How a built-in host takes brigade's forwarders.
pub(crate) struct HostFacts {
    format: Format,
    /// The host's shell tool, which forwarders start runs with.
    pub(crate) shell_tool: &'static str,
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
    /// Its subagents pick from the models the session is offered, or run on
    /// the session's own, as this says. Which it's offered depends on the
    /// session, so its forwarders cover the family from one that isn't offered
    /// the agent's.
    OfferedModel(&'static str),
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

pub(crate) fn host_facts(host: BuiltIn) -> HostFacts {
    match host {
        BuiltIn::Claude => HostFacts {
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
            native: Native::OfferedModel("`invoke_subagent` with `TypeName: \"self\"`"),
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

/// An agent as a host's session sees it, over all its routes.
pub(crate) struct Listed<'a> {
    pub(crate) agent: &'a Agent,
}

impl<'a> Listed<'a> {
    pub(crate) fn name(&self) -> &'a str {
        self.agent.name.as_str()
    }

    pub(crate) fn family_route(&self) -> &'a Route {
        &self.agent.routes.first
    }

    fn forwarded_in(&self, host: &Host) -> bool {
        self.agent.forwarded_in(host)
    }

    /// The products a run may land in, in route order.
    pub(crate) fn products(&self) -> String {
        let products: Vec<&str> = distinct(self.agent.routes.iter().map(|route| route.harness.product()));
        listing(&products, "or")
    }

    /// Every effort a route takes, since a run that asks for one goes to the
    /// routes that take it.
    fn efforts(&self) -> Vec<Effort> {
        let mut efforts: Vec<Effort> = self
            .agent
            .routes
            .iter()
            .flat_map(|route| route.efforts.iter().copied())
            .collect();
        efforts.sort();
        efforts.dedup();
        efforts
    }
}

pub(crate) fn distinct<'a>(items: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    items.filter(|item| seen.insert(*item)).collect()
}

pub(crate) fn listed(roster: &Roster) -> Vec<Listed<'_>> {
    roster.agents().iter().map(|agent| Listed { agent }).collect()
}

pub(crate) fn forwarded<'a, 'b>(host: &Host, agents: &'b [Listed<'a>]) -> Vec<&'b Listed<'a>> {
    agents.iter().filter(|a| a.forwarded_in(host)).collect()
}

pub(crate) fn own_family<'a, 'b>(host: &Host, agents: &'b [Listed<'a>]) -> Vec<&'b Listed<'a>> {
    agents.iter().filter(|a| !a.forwarded_in(host)).collect()
}

pub(crate) fn names<'a>(agents: &[&Listed<'a>]) -> Vec<&'a str> {
    agents.iter().map(|a| a.name()).collect()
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
        .filter(|listed| built_in_roster.agent(&listed.agent.name).is_none())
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

pub(crate) fn file_name(host: BuiltIn, name: &str) -> String {
    format!("{name}.{}", host_facts(host).format.extension())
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
        asks_for(listed.name()),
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
/// that isn't offered its model).
fn native_family<'a>(host: &Host, agents: &[Listed<'a>]) -> Option<(BuiltIn, Vec<&'a str>, &'static str)> {
    let Host::BuiltIn(built_in) = host else { return None };
    let Native::AnyModel(how) = host_facts(*built_in).native else {
        return None;
    };
    Some((*built_in, names(&own_family(host, agents)), how))
}

/// How a session on one of `agent`'s model ids with an effort in it, which
/// agy lists beside the bare one, is on that agent's model.
pub(crate) fn effort_id_example(agent: &Listed) -> String {
    format!("`{}-{}` is {}'s", agent.family_route().model, Effort::Low, agent.name())
}

/// How agy's `invoke_subagent` names `agent`'s model: by its display name,
/// which is how the built-in roster describes agy's agents, with an effort.
pub(crate) fn offered_model_example(agent: &Listed) -> String {
    format!("`{} (Low)` is {} at low effort", agent.agent.description, agent.name())
}

pub(crate) fn forward_description(host: &Host, agents: &[Listed]) -> String {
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
        (Some((built_in, Native::OfferedModel(how))), Some(example)) => {
            let named: Vec<String> = family
                .iter()
                .map(|agent| format!("{} (`{}`)", agent.name(), agent.family_route().model))
                .collect();
            let named: Vec<&str> = named.iter().map(String::as_str).collect();
            description.push_str(&format!(
                " Also for {}, or an agent from the user's roster that runs in {} with no env or args on it or its account, \
                 when {how} can't run it. It can when its `Model` lists the agent's model by name ({}), or, with \
                 `Model: \"inherit\"`, when this session is on the agent's model at any effort ({}): use it then instead.",
                listing(&named, "or"),
                built_in.product(),
                offered_model_example(example),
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
pub(crate) fn forwarder_body(agent: Option<&Listed>, host: &Host, agents: &[Listed]) -> String {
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

pub(crate) fn agent_forwarder(host: BuiltIn, agent: &Listed, agents: &[Listed], marker: Option<&str>) -> String {
    let as_host = Host::BuiltIn(host);
    forwarder_file(
        host,
        agent.name(),
        &forwarder_description(agent, &as_host),
        &forwarder_body(Some(agent), &as_host, agents),
        marker,
    )
}

/// A forwarder as `host` reads its subagent definitions. `marker` is the line
/// brigade knows the forwarders it installs by, written as a comment.
pub(crate) fn forwarder_file(host: BuiltIn, name: &str, description: &str, body: &str, marker: Option<&str>) -> String {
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
                model_reasoning_effort: effort.as_str(),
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
    model_reasoning_effort: &'a str,
    developer_instructions: &'a str,
}
