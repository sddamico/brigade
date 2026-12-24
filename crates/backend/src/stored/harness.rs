//! Harnesses as brigade's files have them: a `[[harness]]` entry of the
//! roster, and the harness of a run's route. `#[serde(with =
//! "crate::stored::harness")]` on a field stores a [`Harness`] in it.

use super::text;
use brigade_domain::custom::{CustomHarness, HostSpec, OutputSpec, Pointers};
use brigade_domain::effort::Effort;
use brigade_domain::harness::{BuiltIn, Harness};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub(crate) fn serialize<S: Serializer>(harness: &Harness, serializer: S) -> Result<S::Ok, S::Error> {
    StoredHarness::serialize(harness, serializer)
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Harness, D::Error> {
    StoredHarness::deserialize(deserializer)
}

/// A roster file's `[[harness]]` entries.
pub(crate) fn customs<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<CustomHarness>, D::Error> {
    #[derive(Deserialize)]
    #[serde(transparent)]
    struct Entry(#[serde(with = "StoredCustomHarness")] CustomHarness);

    let entries = Vec::<Entry>::deserialize(deserializer)?;
    Ok(entries.into_iter().map(|Entry(harness)| harness).collect())
}

/// A built-in harness by its name and a custom one in full, since the worker
/// runs it from the record.
#[derive(Serialize, Deserialize)]
#[serde(remote = "Harness", untagged)]
enum StoredHarness {
    BuiltIn(#[serde(with = "text")] BuiltIn),
    Custom(#[serde(serialize_with = "StoredCustomHarness::serialize", deserialize_with = "boxed")] Box<CustomHarness>),
}

fn boxed<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Box<CustomHarness>, D::Error> {
    StoredCustomHarness::deserialize(deserializer).map(Box::new)
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "CustomHarness", deny_unknown_fields)]
struct StoredCustomHarness {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product: Option<String>,
    program: String,
    args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "text")]
    efforts: Vec<Effort>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    effort_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    read_only_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    write_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    resume_args: Vec<String>,
    #[serde(with = "StoredOutputSpec")]
    output: OutputSpec,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "host")]
    host: Option<HostSpec>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "OutputSpec", tag = "format", rename_all = "lowercase", deny_unknown_fields)]
enum StoredOutputSpec {
    Text {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        limit_signs: Vec<String>,
    },
    Json(#[serde(with = "StoredPointers")] Pointers),
    Jsonl(#[serde(with = "StoredPointers")] Pointers),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Pointers", deny_unknown_fields)]
struct StoredPointers {
    reply: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    limit_signs: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "HostSpec", deny_unknown_fields)]
struct StoredHostSpec {
    agents_dir: String,
    file: String,
    template: String,
    #[serde(default = "default_shell_tool")]
    shell_tool: String,
}

fn default_shell_tool() -> String {
    "shell".to_string()
}

/// A custom harness's `host` section, if it has one.
mod host {
    use super::{Deserialize, Deserializer, HostSpec, Serialize, Serializer, StoredHostSpec};

    #[derive(Serialize)]
    #[serde(transparent)]
    struct Written<'a>(#[serde(with = "StoredHostSpec")] &'a HostSpec);

    #[derive(Deserialize)]
    #[serde(transparent)]
    struct Read(#[serde(with = "StoredHostSpec")] HostSpec);

    pub(super) fn serialize<S: Serializer>(host: &Option<HostSpec>, serializer: S) -> Result<S::Ok, S::Error> {
        host.as_ref().map(Written).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<HostSpec>, D::Error> {
        Ok(Option::<Read>::deserialize(deserializer)?.map(|Read(host)| host))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Fields {
        #[serde(with = "crate::stored::harness")]
        harness: Harness,
    }

    #[test]
    fn a_built_in_harness_is_stored_by_its_name_and_a_custom_one_in_full() {
        let example = CustomHarness {
            name: "example".into(),
            product: Some("Example".into()),
            program: "example-cli".into(),
            args: vec!["{model}".into()],
            efforts: vec![Effort::Low],
            effort_args: vec!["--effort={effort}".into()],
            read_only_args: vec!["--read-only".into()],
            write_args: vec!["--write".into()],
            resume_args: vec!["--resume={session}".into()],
            output: OutputSpec::Jsonl(Pointers {
                reply: "/reply".into(),
                session: Some("/session".into()),
                error: Some("/error".into()),
                limit_signs: vec!["usage limit".into()],
            }),
            host: Some(HostSpec {
                agents_dir: "~/agents".into(),
                file: "{name}.md".into(),
                template: "{marker}{instructions}".into(),
                shell_tool: "terminal".into(),
            }),
        };
        let in_full = json!({
            "name": "example",
            "product": "Example",
            "program": "example-cli",
            "args": ["{model}"],
            "efforts": ["low"],
            "effort_args": ["--effort={effort}"],
            "read_only_args": ["--read-only"],
            "write_args": ["--write"],
            "resume_args": ["--resume={session}"],
            "output": {
                "format": "jsonl",
                "reply": "/reply",
                "session": "/session",
                "error": "/error",
                "limit_signs": ["usage limit"],
            },
            "host": {
                "agents_dir": "~/agents",
                "file": "{name}.md",
                "template": "{marker}{instructions}",
                "shell_tool": "terminal",
            },
        });
        for (harness, stored) in [
            (BuiltIn::Codex.into(), json!("codex")),
            (Harness::Custom(Box::new(example)), in_full),
        ] {
            let fields = Fields { harness };
            let stored = json!({ "harness": stored });
            assert_eq!(serde_json::to_value(&fields).unwrap(), stored);
            assert_eq!(serde_json::from_value::<Fields>(stored).unwrap(), fields);
        }
    }

    #[test]
    fn a_harness_without_its_optional_fields_reads_as_having_none() {
        let entries = customs(json!([{
            "name": "example",
            "program": "example-cli",
            "args": [],
            "output": { "format": "json", "reply": "/reply" },
            "host": { "agents_dir": "~/agents", "file": "{name}.md", "template": "{marker}" },
        }]))
        .unwrap();
        let example = CustomHarness {
            name: "example".into(),
            product: None,
            program: "example-cli".into(),
            args: Vec::new(),
            efforts: Vec::new(),
            effort_args: Vec::new(),
            read_only_args: Vec::new(),
            write_args: Vec::new(),
            resume_args: Vec::new(),
            output: OutputSpec::Json(Pointers {
                reply: "/reply".into(),
                session: None,
                error: None,
                limit_signs: Vec::new(),
            }),
            host: Some(HostSpec {
                agents_dir: "~/agents".into(),
                file: "{name}.md".into(),
                template: "{marker}".into(),
                shell_tool: "shell".into(),
            }),
        };
        assert_eq!(entries, [example]);
    }
}
