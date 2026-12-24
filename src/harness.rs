use crate::custom::{CustomHarness, HostSpec};
use crate::effort::{Effort, Efforts};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::fmt;

/// A harness brigade handles in code, quirks and all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuiltIn {
    Claude,
    Codex,
    Agy,
}

impl BuiltIn {
    pub const ALL: [BuiltIn; 3] = [BuiltIn::Claude, BuiltIn::Codex, BuiltIn::Agy];

    /// Its name in a roster, which is also its CLI's program name and a name
    /// no custom harness can take.
    pub fn name(self) -> &'static str {
        match self {
            BuiltIn::Claude => "claude",
            BuiltIn::Codex => "codex",
            BuiltIn::Agy => "agy",
        }
    }

    pub fn parse(name: &str) -> Option<BuiltIn> {
        BuiltIn::ALL.into_iter().find(|built_in| built_in.name() == name)
    }

    pub fn product(self) -> &'static str {
        match self {
            BuiltIn::Claude => "Claude Code",
            BuiltIn::Codex => "Codex",
            BuiltIn::Agy => "Antigravity",
        }
    }

    /// The effort levels the harness's CLI accepts. agy's Gemini 4 families only
    /// come in low through xhigh tiers.
    pub fn efforts(self) -> Efforts<'static> {
        use Effort::*;
        Efforts(match self {
            BuiltIn::Claude => &[Low, Medium, High, Xhigh, Max],
            BuiltIn::Codex => &[Low, Medium, High, Xhigh, Max, Ultra],
            BuiltIn::Agy => &[Low, Medium, High, Xhigh],
        })
    }

    pub fn host_facts(self) -> HostFacts {
        match self {
            BuiltIn::Claude => HostFacts {
                plugin_dir: "claude/agents",
                format: Format::Markdown(Frontmatter {
                    tools: ToolList::Commas,
                    settings: &[],
                }),
                shell_tool: "Bash",
                worktree_hint: " For its own worktree, write \"use your own worktree\" in the prompt and leave the \
                    Agent call's `isolation` unset; brigade makes the worktree.",
                native: Native::AnyModel("the Agent tool with `model` set"),
                // haiku paraphrased long replies, and once a [brigade] line, despite the instructions.
                forwarder_model: "sonnet",
            },
            BuiltIn::Codex => HostFacts {
                plugin_dir: "codex/agents",
                format: Format::Toml { effort: Effort::Low },
                shell_tool: "shell",
                worktree_hint: " For its own worktree, write \"use your own worktree\" in the message.",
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
                native: Native::SessionModel("`invoke_subagent` and `TypeName: \"self\"`"),
                // The session's own model: agy's tiers all draw on its Gemini
                // allowance, which runs out apart from its Claude one, and a
                // forwarder that can't start leaves a Claude-hosted session with
                // no brigade at all.
                forwarder_model: "inherit",
            },
        }
    }
}

/// How a built-in host takes brigade's forwarders.
pub struct HostFacts {
    /// Where the plugin keeps the host's forwarders, under `plugin/`.
    pub plugin_dir: &'static str,
    pub format: Format,
    /// The host's shell tool, which forwarders start runs with.
    pub shell_tool: &'static str,
    /// What a forwarder's description says about worktrees. Hosts read subagent
    /// descriptions every time but load the skill only sometimes, so the one
    /// thing that doubles up worktrees is said there.
    pub worktree_hint: &'static str,
    pub native: Native,
    /// Forwarders only pass a task along, so each host runs them on the
    /// smallest model that relays replies faithfully, or on the session's own
    /// (`inherit`) where no smaller one does.
    pub forwarder_model: &'static str,
}

/// How a host runs its own family on its ordinary subagents.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Native {
    /// Its subagents pick a model, so they run the whole family, as this says.
    AnyModel(&'static str),
    /// Its subagents run on the session's model alone, as this says, so they
    /// run an agent of its family only from a session on that agent's model,
    /// and its forwarders cover the family from any other.
    SessionModel(&'static str),
}

/// How a host reads its subagent definitions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    /// Markdown with YAML frontmatter.
    Markdown(Frontmatter),
    /// A TOML agent role, with Codex's keys, which runs the forwarder at
    /// `effort`.
    Toml { effort: Effort },
}

/// What a host's frontmatter holds beyond the forwarder's name, description
/// and model.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frontmatter {
    pub tools: ToolList,
    /// Further keys, in order, with their values as written.
    pub settings: &'static [(&'static str, &'static str)],
}

/// How a host's frontmatter lists the tools a forwarder may use.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ToolList {
    /// A comma-separated string, as Claude Code reads it.
    Commas,
    /// A YAML list, as agy reads it.
    Yaml,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Markdown(_) => "md",
            Format::Toml { .. } => "toml",
        }
    }
}

/// The CLI an agent runs in: a built-in one, or a custom one declared in the
/// user's roster. run.json stores a built-in one by its name and a custom one
/// in full, since the worker runs it from the record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Harness {
    BuiltIn(BuiltIn),
    Custom(Box<CustomHarness>),
}

impl From<BuiltIn> for Harness {
    fn from(built_in: BuiltIn) -> Harness {
        Harness::BuiltIn(built_in)
    }
}

impl Harness {
    pub fn name(&self) -> &str {
        match self {
            Harness::BuiltIn(built_in) => built_in.name(),
            Harness::Custom(custom) => &custom.name,
        }
    }

    pub fn program(&self) -> &str {
        match self {
            Harness::BuiltIn(built_in) => built_in.name(),
            Harness::Custom(custom) => &custom.program,
        }
    }

    pub fn product(&self) -> &str {
        match self {
            Harness::BuiltIn(built_in) => built_in.product(),
            Harness::Custom(custom) => custom.product.as_deref().unwrap_or(&custom.name),
        }
    }

    pub fn efforts(&self) -> Efforts<'_> {
        match self {
            Harness::BuiltIn(built_in) => built_in.efforts(),
            Harness::Custom(custom) => Efforts(&custom.efforts),
        }
    }

    /// A custom harness declared without `resume_args` can't continue a session.
    pub fn can_resume(&self) -> bool {
        match self {
            Harness::BuiltIn(_) => true,
            Harness::Custom(custom) => !custom.resume_args.is_empty(),
        }
    }
}

impl fmt::Display for Harness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A harness brigade agents can be tagged in from, through forwarders: a
/// built-in one, or a custom harness with a `host` section.
#[derive(Clone, Debug, PartialEq)]
pub enum Host {
    BuiltIn(BuiltIn),
    Custom { name: String, spec: HostSpec },
}

impl Host {
    /// The host a custom harness is, if it has a `host` section.
    pub fn custom(harness: &CustomHarness) -> Option<Host> {
        let spec = harness.host.clone()?;
        Some(Host::Custom {
            name: harness.name.clone(),
            spec,
        })
    }

    /// The name of the harness it is.
    pub fn name(&self) -> &str {
        match self {
            Host::BuiltIn(built_in) => built_in.name(),
            Host::Custom { name, .. } => name,
        }
    }

    pub fn shell_tool(&self) -> &str {
        match self {
            Host::BuiltIn(built_in) => built_in.host_facts().shell_tool,
            Host::Custom { spec, .. } => &spec.shell_tool,
        }
    }
}

/// What a model id names in its harness: the model, and the effort the id
/// picks when it picks one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelId<'a> {
    pub model: &'a str,
    pub effort: Option<Effort>,
}

/// agy lists each model once per effort (`gemini-helium-low` and so on)
/// beside the bare id the catalog names with `--effort`. Each is the one
/// model, whose usage runs out at every effort at once.
pub fn model_id<'a>(harness: &Harness, id: &'a str) -> ModelId<'a> {
    let suffixed = match harness {
        Harness::BuiltIn(BuiltIn::Agy) => Effort::value_variants().iter().find_map(|effort| {
            let model = id.strip_suffix(effort.as_str())?.strip_suffix('-')?;
            Some(ModelId {
                model,
                effort: Some(*effort),
            })
        }),
        Harness::BuiltIn(BuiltIn::Claude | BuiltIn::Codex) | Harness::Custom(_) => None,
    };
    suffixed.unwrap_or(ModelId {
        model: id,
        effort: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE: Harness = Harness::BuiltIn(BuiltIn::Claude);
    const AGY: Harness = Harness::BuiltIn(BuiltIn::Agy);

    #[test]
    fn an_agy_model_id_with_an_effort_suffix_names_the_bare_model_at_that_effort() {
        let named = |harness, id| {
            let ModelId { model, effort } = model_id(harness, id);
            (model, effort)
        };
        assert_eq!(
            named(&AGY, "claude-opus-5-5-low"),
            ("claude-opus-5-5", Some(Effort::Low))
        );
        assert_eq!(
            named(&AGY, "gemini-helium-xhigh"),
            ("gemini-helium", Some(Effort::Xhigh))
        );
        assert_eq!(named(&AGY, "gemini-helium"), ("gemini-helium", None));
        assert_eq!(
            named(&AGY, "gemini-pro-orchestrator"),
            ("gemini-pro-orchestrator", None)
        );
        assert_eq!(named(&CLAUDE, "example-model-high"), ("example-model-high", None));
    }
}
