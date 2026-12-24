//! Harnesses the user declares in their roster: how to start the CLI and read
//! its reply, as templates instead of code, so a CLI brigade doesn't know can
//! join without a release. This is the declaration and its checks; running
//! one is `invocation::custom`'s job.

use crate::effort::Effort;
use crate::stored::text;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomHarness {
    pub name: String,
    /// The name replies use for it ("hit a usage limit in Muse Code"); the
    /// harness's name when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    pub program: String,
    /// Passed on every run. `{model}` is required. `{prompt}` puts the task in an
    /// argument; without it the task goes on stdin.
    pub args: Vec<String>,
    /// The levels of brigade's scale the CLI takes; none means no `--effort`.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "text")]
    pub efforts: Vec<Effort>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effort_args: Vec<String>,
    /// Without these, a read-only run is read-only only because its task says so.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_only_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resume_args: Vec<String>,
    pub output: OutputSpec,
    /// How the harness hosts brigade agents, if it can.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<HostSpec>,
}

/// Where the harness's output keeps the reply, by its format.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "format", rename_all = "lowercase", deny_unknown_fields)]
pub enum OutputSpec {
    /// Plain text: stdout is the reply, and a failing exit status is a failure.
    Text {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        limit_signs: Vec<String>,
    },
    /// One JSON object on stdout.
    Json(Pointers),
    /// A JSON event per line: the session from the first event that has one, the
    /// reply and error from the last.
    Jsonl(Pointers),
}

/// JSON pointers (`/result`) into a JSON harness's output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pointers {
    pub reply: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limit_signs: Vec<String>,
}

impl OutputSpec {
    /// Text that, in the error or on stderr, means the account hit a usage limit.
    pub fn limit_signs(&self) -> &[String] {
        match self {
            OutputSpec::Text { limit_signs } => limit_signs,
            OutputSpec::Json(pointers) | OutputSpec::Jsonl(pointers) => &pointers.limit_signs,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostSpec {
    /// Where the harness finds the user's own subagents. `~/` and `$VAR` expand.
    pub agents_dir: String,
    /// The forwarder's file name, from `{name}`.
    pub file: String,
    /// The forwarder file, from `{name}`, `{description}` (quoted, so it fits
    /// YAML and TOML), `{instructions}` and `{marker}` (a line brigade knows its
    /// files by; put it in a comment).
    pub template: String,
    /// The harness's shell tool, which the forwarder's instructions name.
    #[serde(default = "default_shell_tool")]
    pub shell_tool: String,
}

fn default_shell_tool() -> String {
    "shell".to_string()
}

impl CustomHarness {
    pub fn check(&self) -> Result<(), String> {
        if self.program.trim().is_empty() {
            return Err("needs a program".into());
        }
        let fields: [(&str, &[String], &[&str]); 5] = [
            ("args", &self.args, &["model", "prompt", "cwd"]),
            ("effort_args", &self.effort_args, &["effort"]),
            ("read_only_args", &self.read_only_args, &[]),
            ("write_args", &self.write_args, &[]),
            ("resume_args", &self.resume_args, &["session"]),
        ];
        for (field, values, allowed) in fields {
            for value in values {
                check_placeholders(field, value, allowed)?;
            }
        }
        let uses = |values: &[String], name: &str| values.iter().any(|v| placeholders(v).contains(&name));
        if !uses(&self.args, "model") {
            return Err("needs `{model}` in args".into());
        }
        if !self.efforts.is_empty() && !uses(&self.effort_args, "effort") {
            return Err("lists efforts, so it needs `{effort}` in effort_args".into());
        }
        if !self.resume_args.is_empty() && !uses(&self.resume_args, "session") {
            return Err("needs `{session}` in resume_args".into());
        }
        if let OutputSpec::Json(pointers) | OutputSpec::Jsonl(pointers) = &self.output {
            let given = [
                Some(&pointers.reply),
                pointers.session.as_ref(),
                pointers.error.as_ref(),
            ];
            if let Some(pointer) = given.into_iter().flatten().find(|p| !p.starts_with('/')) {
                return Err(format!("has output pointer `{pointer}`, which should start with `/`"));
            }
        }
        if let Some(host) = &self.host {
            check_placeholders("host.file", &host.file, &["name"])?;
            check_placeholders(
                "host.template",
                &host.template,
                &["name", "description", "instructions", "marker"],
            )?;
            if !placeholders(&host.file).contains(&"name") {
                return Err("needs `{name}` in host.file".into());
            }
            let used = placeholders(&host.template);
            for needed in ["marker", "instructions"] {
                if !used.contains(&needed) {
                    return Err(format!("needs `{{{needed}}}` in host.template"));
                }
            }
        }
        Ok(())
    }
}

/// What's wrong with the placeholders in `field`'s template: the first that
/// nothing fills there.
fn check_placeholders(field: &str, template: &str, allowed: &[&str]) -> Result<(), String> {
    match placeholders(template).into_iter().find(|p| !allowed.contains(p)) {
        Some(unknown) => Err(format!(
            "has `{{{unknown}}}` in {field}, which takes {}",
            listed(allowed)
        )),
        None => Ok(()),
    }
}

/// The `{name}` placeholders in `template`. Braces around anything else, like
/// JSON in an argument, are left alone.
pub fn placeholders(template: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = template;
    while let Some((_, after)) = rest.split_once('{') {
        rest = after;
        if let Some((name, _)) = after.split_once('}')
            && !name.is_empty()
            && name.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        {
            found.push(name);
        }
    }
    found
}

/// Fills the template's placeholders in one pass, so nothing a value brings
/// in, like `{cwd}` in a task, is taken for a placeholder itself.
pub fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once('{') {
        out.push_str(before);
        let filled = after.split_once('}').and_then(|(name, tail)| {
            let (_, value) = values.iter().find(|(known, _)| *known == name)?;
            Some((value, tail))
        });
        match filled {
            Some((value, tail)) => {
                out.push_str(value);
                rest = tail;
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn listed(names: &[&str]) -> String {
    if names.is_empty() {
        return "no placeholders".into();
    }
    names
        .iter()
        .map(|n| format!("`{{{n}}}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pointers() -> Pointers {
        Pointers {
            reply: "/result".into(),
            session: Some("/session_id".into()),
            error: Some("/error".into()),
            limit_signs: vec!["usage limit".into()],
        }
    }

    fn muse(output: OutputSpec) -> CustomHarness {
        CustomHarness {
            name: "muse".into(),
            product: Some("Muse Code".into()),
            program: "muse-code".into(),
            args: vec!["exec".into(), "--model".into(), "{model}".into()],
            efforts: vec![Effort::Low, Effort::High],
            effort_args: vec!["--effort={effort}".into()],
            read_only_args: vec!["--read-only".into()],
            write_args: vec!["--yolo".into()],
            resume_args: vec!["--resume".into(), "{session}".into()],
            output,
            host: None,
        }
    }

    #[test]
    fn a_hosts_templates_take_only_the_placeholders_its_forwarders_fill() {
        let hosting = |file: &str, template: &str| CustomHarness {
            host: Some(HostSpec {
                agents_dir: "~/.muse/agents".into(),
                file: file.into(),
                template: template.into(),
                shell_tool: default_shell_tool(),
            }),
            ..muse(OutputSpec::Json(pointers()))
        };
        let template = "# {marker}\n{name}: {description}\n{instructions}";
        assert_eq!(hosting("{name}.md", template).check(), Ok(()));
        for (file, template, problem) in [
            (
                "{name}-{model}.md",
                template,
                "has `{model}` in host.file, which takes `{name}`",
            ),
            ("lab.md", template, "needs `{name}` in host.file"),
            (
                "{name}.md",
                "{marker}{instructions}{model}",
                "has `{model}` in host.template, which takes `{name}`, `{description}`, `{instructions}`, `{marker}`",
            ),
            ("{name}.md", "{instructions}", "needs `{marker}` in host.template"),
        ] {
            assert_eq!(hosting(file, template).check(), Err(problem.into()));
        }
    }

    #[test]
    fn check_catches_templates_that_cant_work() {
        let json = || muse(OutputSpec::Json(pointers()));
        assert_eq!(json().check(), Ok(()));
        type Breaks = fn(&mut CustomHarness);
        let broken: [(Breaks, &str); 4] = [
            (|h| h.args = vec!["exec".into()], "needs `{model}` in args"),
            (|h| h.args.push("{modle}".into()), "has `{modle}` in args"),
            (
                |h| h.effort_args = vec!["--effort".into()],
                "needs `{effort}` in effort_args",
            ),
            (
                |h| {
                    h.output = OutputSpec::Json(Pointers {
                        session: Some("session_id".into()),
                        ..pointers()
                    })
                },
                "should start with `/`",
            ),
        ];
        for (breaks, problem) in broken {
            let mut harness = json();
            breaks(&mut harness);
            let error = harness.check().unwrap_err();
            assert!(error.contains(problem), "{error}");
        }
        let mut json_arg = json();
        json_arg.args.push(r#"--settings={"deny":["edit"]}"#.into());
        assert_eq!(json_arg.check(), Ok(()), "JSON in an argument isn't a placeholder");
    }
}
