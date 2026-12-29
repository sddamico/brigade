//! The plugin as brigade publishes it, from the built-in roster: each built-in
//! host's forwarders, the plugin manifests and the skills, from their
//! templates. The output is committed, because marketplaces install the plugin
//! straight from git. `scripts/generate` applies `sync_plan` through the
//! `generate` test, and `plugin_is_current` fails while it has anything to do.

#![expect(
    clippy::disallowed_methods,
    reason = "it's test code, whose work is the plugin's files, and its tests make a directory of their own to sync"
)]

use crate::forwarders::{
    Listed, agent_forwarder, distinct, effort_id_example, file_name, forward_description, forwarded, forwarder_body,
    forwarder_file, host_facts, listed, names, offered_model_example, own_family,
};
use crate::report::{EXIT_LIMITED, WAIT_SLICE_SECS};
use crate::testing::field_names;
use crate::views::capacity::{AccountStateView, AgentsReport, CapacityReport, Described, ReportFields, RouteStateView};
use brigade_backend::json;
use brigade_backend::lock::write_atomic;
use brigade_backend::roster_file;
use brigade_backend::runs::KEEP_RUNS;
use brigade_backend::settings::{DEFAULT_LEASE_SECS, MAX_DEPTH, PASSED_VARS};
use brigade_backend::time::DAY_SECS;
use brigade_domain::class::Class;
use brigade_domain::harness::{BuiltIn, Host};
use brigade_domain::roster::{FORWARD, Roster};
use brigade_domain::words::listing;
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

    /// The skill as written, with `{{name}}` where the generator fills in
    /// a roster fact or a constant.
    fn template(self) -> PathBuf {
        PathBuf::from(format!("skills/{}/SKILL.template.md", self.name()))
    }

    fn file(self) -> PathBuf {
        plugin_path(&format!("skills/{}/SKILL.md", self.name()))
    }

    /// What the generator fills the template's placeholders with.
    fn values(self, agents: &[Listed]) -> Vec<(String, String)> {
        match self {
            Skill::Brigade => brigade_skill_values(agents),
            Skill::Orchestrate => orchestrate_skill_values(),
        }
    }
}

const DESCRIPTION: &str = env!("CARGO_PKG_DESCRIPTION");
const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
const LICENSE: &str = env!("CARGO_PKG_LICENSE");
const AUTHOR: &str = "Stephen D'Amico";
const AUTHOR_URL: &str = "https://github.com/sddamico";
const KEYWORDS: [&str; 5] = ["subagents", "multi-agent", "codex", "antigravity", "claude-code"];

/// Where the plugin keeps `host`'s forwarders, under `plugin/`.
fn forwarders_dir(host: BuiltIn) -> &'static str {
    match host {
        BuiltIn::Claude => "claude/agents",
        BuiltIn::Codex => "codex/agents",
        BuiltIn::Agy => "agents",
    }
}

/// Directories whose every file is generated, so the generator deletes what it
/// no longer writes.
fn generated_dirs() -> Vec<PathBuf> {
    BuiltIn::ALL
        .into_iter()
        .map(|host| plugin_path(forwarders_dir(host)))
        .collect()
}

/// What brings the committed plugin under `root`, the repo, in line with
/// `roster`: the files whose contents differ, the generated files no longer
/// written, and the directories of skills the plugin no longer has. Paths are
/// relative to `root`.
struct SyncPlan {
    write: Vec<(PathBuf, String)>,
    remove: Vec<PathBuf>,
    remove_skills: Vec<PathBuf>,
}

impl SyncPlan {
    /// Carries the plan out under `root`, and prints each change.
    fn apply(self, root: &Path) {
        for path in self.remove {
            fs::remove_file(root.join(&path)).unwrap();
            println!("removed {}", path.display());
        }
        for dir in self.remove_skills {
            fs::remove_dir_all(root.join(&dir)).unwrap();
            println!("removed {}", dir.display());
        }
        for (path, contents) in self.write {
            let full = root.join(&path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            write_atomic(&full, contents.as_bytes()).unwrap();
            println!("wrote {}", path.display());
        }
    }
}

fn sync_plan(root: &Path, roster: &Roster, version: &str) -> Result<SyncPlan, String> {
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
        for entry in entries(root, &dir)? {
            let rel = dir.join(entry.file_name());
            if !files.iter().any(|(path, _)| *path == rel) {
                remove.push(rel);
            }
        }
    }
    remove.sort();
    let skills = plugin_path("skills");
    let mut remove_skills = Vec::new();
    for entry in entries(root, &skills)? {
        let rel = skills.join(entry.file_name());
        let kind = entry
            .file_type()
            .map_err(|e| format!("can't read {}: {e}", rel.display()))?;
        if kind.is_dir() && !files.iter().any(|(path, _)| path.starts_with(&rel)) {
            remove_skills.push(rel);
        }
    }
    remove_skills.sort();
    let write = files
        .into_iter()
        .filter(|(path, contents)| fs::read_to_string(root.join(path)).ok().as_deref() != Some(contents.as_str()))
        .collect();
    Ok(SyncPlan {
        write,
        remove,
        remove_skills,
    })
}

fn entries(root: &Path, dir: &Path) -> Result<Vec<fs::DirEntry>, String> {
    let entries = match fs::read_dir(root.join(dir)) {
        Ok(entries) => entries.collect(),
        // A host added since the last generate has no directory yet.
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    };
    entries.map_err(|e| format!("can't read {}: {e}", dir.display()))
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

fn plugin_path(rel: &str) -> PathBuf {
    PathBuf::from(PLUGIN_DIR).join(rel)
}

/// Where the plugin keeps `host`'s forwarder `name`, under `plugin/`.
fn plugin_rel(host: BuiltIn, name: &str) -> String {
    format!("{}/{}", forwarders_dir(host), file_name(host, name))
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
            "env_vars": PASSED_VARS,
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
        (
            "agy_offered_model_example",
            own(BuiltIn::Agy)
                .first()
                .map(|agent| offered_model_example(agent))
                .unwrap_or_default(),
        ),
        ("agy_shell_tool", host_facts(BuiltIn::Agy).shell_tool.to_string()),
        ("wait_slice_secs", WAIT_SLICE_SECS.to_string()),
        ("max_depth", MAX_DEPTH.to_string()),
        ("lease_secs", DEFAULT_LEASE_SECS.to_string()),
        ("limited_exit_code", EXIT_LIMITED.to_string()),
        ("keep_runs_days", (KEEP_RUNS.as_secs() / DAY_SECS).to_string()),
        ("forward", FORWARD.to_string()),
        (
            "capacity_report_fields",
            described_report_fields(&CapacityReport::FIELDS),
        ),
        ("account_states", described_states(&AccountStateView::described())),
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

/// The output states and report fields the orchestrate skill's template names.
fn orchestrate_skill_values() -> Vec<(String, String)> {
    [
        ("agents_report_fields", described_report_fields(&AgentsReport::FIELDS)),
        ("classes", classes()),
        ("route_states", described_states(&RouteStateView::described())),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), value))
    .collect()
}

/// Output states for prose: `` `a` (...), `b` (...) or `c` (...) ``.
fn described_states(states: &[Described]) -> String {
    let items: Vec<String> = states
        .iter()
        .map(|state| format!("`{}` ({})", state.name, state.meaning))
        .collect();
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    listing(&refs, "or")
}

/// A report's fields for prose: `` `primary`, `a` and `b`. `a` lists .... `b` lists ... ``
/// with no trailing full stop so the template supplies the sentence's own.
fn described_report_fields(fields: &ReportFields) -> String {
    let names: Vec<String> = field_names(fields).iter().map(|name| format!("`{name}`")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut parts = vec![listing(&refs, "and")];
    for field in fields.rest {
        parts.push(format!("`{}` lists {}", field.name, field.described));
    }
    parts.join(". ")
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

/// The classes an agent can be, most capable first.
fn classes() -> String {
    let names = Class::ALL.map(|class| format!("`{}`", class.as_str()));
    listing(&names.each_ref().map(String::as_str), "or")
}

fn roster_table(agents: &[Listed]) -> String {
    let mut rows = vec![
        "| Agent | Class | Runs in | Model | What it is |".to_string(),
        "|---|---|---|---|---|".to_string(),
    ];
    for agent in agents {
        let models: Vec<String> = distinct(agent.agent.routes.iter().map(|route| route.model.as_str()))
            .iter()
            .map(|model| format!("`{model}`"))
            .collect();
        let models: Vec<&str> = models.iter().map(String::as_str).collect();
        rows.push(format!(
            "| `{}` | {} | {} | {} | {} |",
            agent.name(),
            agent.agent.class.map(Class::as_str).unwrap_or_default(),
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
/// placeholder nothing fills, or a value the template doesn't use, is an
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
            .ok_or_else(|| format!("{at} has {}, which nothing fills", placeholder(name)))?;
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
mod tests {
    use super::*;
    use brigade_backend::settings::environment;
    use brigade_domain::harness::{Harness, model_id};
    use brigade_domain::vars::Env;

    /// Set to 1 by `scripts/generate`, so a run of every ignored test leaves
    /// the source tree alone.
    const WRITE_VAR: &str = "BRIGADE_WRITE_PLUGIN";

    fn committed_plan() -> SyncPlan {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        sync_plan(root, &roster_file::built_in(), env!("CARGO_PKG_VERSION")).unwrap()
    }

    #[test]
    fn plugin_is_current() {
        let plan = committed_plan();
        let stale: Vec<String> = plan
            .write
            .iter()
            .map(|(path, _)| path.display().to_string())
            .chain(
                plan.remove
                    .iter()
                    .chain(&plan.remove_skills)
                    .map(|path| format!("{} (no longer generated)", path.display())),
            )
            .collect();
        assert!(stale.is_empty(), "out of date, run `scripts/generate`: {stale:?}");
    }

    #[test]
    #[ignore = "writes to the source tree: run scripts/generate"]
    fn generate() {
        if environment().var(WRITE_VAR) != Some("1") {
            println!("wrote nothing: run scripts/generate, which sets {WRITE_VAR}=1");
            return;
        }
        committed_plan().apply(Path::new(env!("CARGO_MANIFEST_DIR")));
    }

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
        roster_file::from_toml(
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
            None,
        )
        .unwrap()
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
    fn agys_forward_leaves_its_own_family_to_self_in_a_session_that_can_give_it_the_agents_model() {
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
                r#"when its `Model` lists the agent's model by name (`Test agent for agy (Low)` is agy-test at low effort), or, with `Model: \"inherit\"`, when this session is on the agent's model at any effort (`agy-model-low` is agy-test's)"#
            ),
            "{forward}"
        );
        let suffixed = model_id(&Harness::BuiltIn(BuiltIn::Agy), "agy-model-low");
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
        assert_eq!(
            value("agy_offered_model_example"),
            "`Test agent for agy (Low)` is agy-test at low effort"
        );
        assert_eq!(value("agy_forwarded"), "claude-test, codex-a and codex-b");
        assert_eq!(value("agent_names"), "claude-test, codex-a, codex-b, agy-test");
    }

    #[test]
    fn a_placeholder_nothing_fills_is_an_error() {
        let values = [("known".to_string(), "filled".to_string())];
        assert_eq!(
            fill(Path::new("t"), "{{known}} here", &values),
            Ok("filled here".to_string())
        );
        let error = fill(Path::new("t"), "{{known}} and {{unknown}}", &values).unwrap_err();
        assert!(error.contains("{{unknown}}, which nothing fills"), "{error}");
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
            let s = crate::testing::settings_from(Env::from_pairs(pairs));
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

    /// A repo with nothing in it but the skills' templates.
    fn root_with_templates() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (skill, template) in templates() {
            let path = root.path().join(skill.template());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, template).unwrap();
        }
        root
    }

    #[test]
    fn a_skill_that_is_no_longer_written_leaves_the_plugin_with_everything_in_its_directory() {
        let root = root_with_templates();
        let roster = three_hosts();
        sync_plan(root.path(), &roster, "0.0.0").unwrap().apply(root.path());
        let kept = [
            "skills/gone/SKILL.template.md",
            "plugin/gone/SKILL.md",
            "plugin/skills/brigade/notes.md",
            "plugin/skills/README.md",
        ];
        for rel in ["plugin/skills/gone/SKILL.md", "plugin/skills/gone/scripts/run"]
            .iter()
            .chain(&kept)
        {
            let path = root.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "written by hand").unwrap();
        }

        sync_plan(root.path(), &roster, "0.0.0").unwrap().apply(root.path());

        assert!(!root.path().join("plugin/skills/gone").exists());
        for rel in kept {
            assert!(root.path().join(rel).exists(), "{rel}");
        }
        for skill in Skill::ALL {
            assert!(root.path().join(skill.file()).exists(), "{skill:?}");
        }
    }

    #[test]
    fn a_sync_plan_writes_what_differs_and_removes_only_stale_generated_files() {
        let root = root_with_templates();
        let at = |rel: &str| root.path().join(rel);
        let roster = three_hosts();

        let plan = sync_plan(root.path(), &roster, "0.0.0").unwrap();
        assert!(plan.remove.is_empty());
        plan.apply(root.path());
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
        let roster = roster_file::from_toml(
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
            None,
        )
        .unwrap();
        let files = plugin_files(&roster, "0.0.0", &templates()).unwrap();
        let forwarder = file(&files, "plugin/codex/agents/lab.toml");
        assert!(
            forwarder.contains("which runs in Claude Code or Antigravity"),
            "{forwarder}"
        );
        assert!(forwarder.contains("when it names one of: low, high."), "{forwarder}");
        let skill = file(&files, "plugin/skills/brigade/SKILL.md");
        assert!(
            skill.contains("| `lab` |  | Claude Code or Antigravity | `lab-claude` or `lab-agy` | Test agent |"),
            "{skill}"
        );
    }

    #[test]
    fn a_forwarder_never_passes_an_effort_to_an_agent_that_takes_none() {
        let roster = roster_file::from_toml(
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
            None,
        )
        .unwrap();
        let files = plugin_files(&roster, "0.0.0", &templates()).unwrap();
        let forwarder = file(&files, "plugin/codex/agents/lab.toml");
        assert!(
            forwarder.contains("- `--effort <level>` never: lab takes no effort levels."),
            "{forwarder}"
        );
    }
}
