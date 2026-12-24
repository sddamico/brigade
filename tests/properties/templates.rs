//! What a roster's templates turn into: `$VAR` in models, env and args, and a
//! custom harness's `{placeholder}`s. A wrong reading sends a run a different
//! credential, model or task than the roster and the caller gave.

use brigade_backend::invocation::{Request, build};
use brigade_domain::access::Access;
use brigade_domain::custom::{CustomHarness, OutputSpec, fill, placeholders};
use brigade_domain::harness::Harness;
use brigade_domain::names::{AccountName, AgentName};
use brigade_domain::vars::{Env, NeededBy, Resolved, UnsetVar, VarGap, is_blank};
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::path::Path;

/// What a value may hold: anything, with syntax that would mean something in
/// a template made likely.
fn value() -> impl Strategy<Value = String> {
    prop_oneof![
        any::<String>(),
        "[ \t\u{a0}]{0,2}",
        prop::sample::select(vec![
            "$A",
            "${B}",
            "pa$$word",
            "$",
            "{cwd}",
            "{model}",
            "{{prompt}}",
            "{",
            "}"
        ])
        .prop_map(String::from),
    ]
}

/// A stretch of a `$VAR` template, as its author means it.
#[derive(Clone, Debug)]
enum Part {
    Text(String),
    Var { name: &'static str, braced: bool },
}

const VARS: [&str; 4] = ["A", "AB", "_b1", "TOKEN"];

fn parts() -> impl Strategy<Value = Vec<Part>> {
    let part = prop_oneof![
        value().prop_map(Part::Text),
        (prop::sample::select(VARS.to_vec()), any::<bool>()).prop_map(|(name, braced)| Part::Var { name, braced }),
    ];
    prop::collection::vec(part, 0..6)
}

/// The template that says `parts`: a `$` of text doubled, and a variable
/// braced where what follows would read as more of its name.
fn written(parts: &[Part]) -> String {
    let mut template = String::new();
    for part in parts.iter().rev() {
        let before = match part {
            Part::Text(text) => text.replace('$', "$$"),
            Part::Var { name, braced } => {
                let runs_on = template.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
                match *braced || runs_on {
                    true => format!("${{{name}}}"),
                    false => format!("${name}"),
                }
            }
        };
        template.insert_str(0, &before);
    }
    template
}

fn vars() -> impl Strategy<Value = BTreeMap<&'static str, String>> {
    prop::collection::btree_map(prop::sample::select(VARS.to_vec()), value(), 0..=VARS.len())
}

fn env(vars: &BTreeMap<&'static str, String>) -> Env {
    Env::from_pairs(vars.iter().map(|(name, value)| (*name, value.as_str())))
}

/// A stretch of a custom harness's argument.
#[derive(Clone, Debug)]
enum Stretch {
    Text(String),
    Placeholder(&'static str),
}

/// Text that is no placeholder, though it has braces, as JSON in an argument
/// does.
fn literal() -> impl Strategy<Value = String> {
    prop_oneof![
        "[^{}]{0,10}",
        prop::sample::select(vec![
            r#"{"deny":["edit"]}"#,
            "{}",
            "{ ",
            "{ model }",
            "{Model}",
            "{\u{e9}",
            "}",
            "}}"
        ])
        .prop_map(String::from),
    ]
}

fn stretches(names: &[&'static str]) -> impl Strategy<Value = Vec<Stretch>> + use<> {
    let stretch = prop_oneof![
        literal().prop_map(Stretch::Text),
        prop::sample::select(names.to_vec()).prop_map(Stretch::Placeholder),
    ];
    prop::collection::vec(stretch, 0..6)
}

fn argument(stretches: &[Stretch]) -> String {
    filled(stretches, |name| format!("{{{name}}}"))
}

fn filled(stretches: &[Stretch], value: impl Fn(&'static str) -> String) -> String {
    stretches
        .iter()
        .map(|stretch| match stretch {
            Stretch::Text(text) => text.clone(),
            Stretch::Placeholder(name) => value(name),
        })
        .collect()
}

fn harness(args: Vec<String>) -> CustomHarness {
    CustomHarness {
        name: "example".into(),
        product: None,
        program: "example".into(),
        args,
        efforts: Vec::new(),
        effort_args: Vec::new(),
        read_only_args: Vec::new(),
        write_args: Vec::new(),
        resume_args: vec!["--resume={session}".into()],
        output: OutputSpec::Text {
            limit_signs: Vec::new(),
        },
        host: None,
    }
}

proptest! {
    #[test]
    fn a_template_expands_to_what_its_author_wrote_with_each_variables_value(parts in parts(), vars in vars()) {
        let template = written(&parts);
        let needed_by = NeededBy::Account(AccountName::parse("lab").unwrap());
        let read = needed_by.expand(&template, &env(&vars));
        let unset = parts.iter().find_map(|part| match part {
            Part::Var { name, .. } if !vars.contains_key(name) => Some(*name),
            Part::Var { .. } | Part::Text(_) => None,
        });
        let expected = match unset {
            Some(name) => Err(UnsetVar { name: name.into(), needed_by, gap: VarGap::Unset }),
            None => Ok(parts
                .iter()
                .map(|part| match part {
                    Part::Text(text) => text.as_str(),
                    Part::Var { name, .. } => &vars[name],
                })
                .collect::<String>()),
        };
        prop_assert_eq!(read, expected, "{}", template);
    }

    #[test]
    fn a_routes_model_is_never_blank(
        template in prop_oneof![value(), parts().prop_map(|parts| written(&parts))]
            .prop_filter("the roster refuses a model that's blank as written", |template| !is_blank(template)),
        vars in vars(),
    ) {
        let route = NeededBy::route(&AgentName::parse("reader").unwrap(), &AccountName::parse("lab").unwrap());
        match route.expand_model(&template, &env(&vars)) {
            Ok(model) => prop_assert!(!is_blank(&model)),
            Err(UnsetVar { name, gap, .. }) => {
                prop_assert!(template.contains(&name), "{} isn't in {}", name, template);
                prop_assert_eq!(gap == VarGap::Unset, !vars.contains_key(name.as_str()), "{}", name);
            }
        }
    }

    #[test]
    fn a_placeholder_gives_way_to_its_value_and_everything_else_stays(
        stretches in stretches(&["model", "prompt", "cwd"]),
        values in prop::array::uniform3(value()),
    ) {
        let [model, prompt, cwd] = &values;
        let values = [("model", model.as_str()), ("prompt", prompt), ("cwd", cwd)];
        let template = argument(&stretches);
        let expected = filled(&stretches, |name| values.iter().find(|(n, _)| *n == name).unwrap().1.to_string());
        prop_assert_eq!(fill(&template, &values), expected, "{}", template);
        let names: Vec<&str> = stretches
            .iter()
            .filter_map(|stretch| match stretch {
                Stretch::Placeholder(name) => Some(*name),
                Stretch::Text(_) => None,
            })
            .collect();
        prop_assert_eq!(placeholders(&template), names, "{}", template);
    }

    #[test]
    fn a_harness_the_roster_takes_gets_every_value_it_asks_for(
        args in prop::collection::vec(stretches(&["model", "prompt", "cwd", "session", "modle"]), 1..4),
        task in value(),
        session in prop::option::of("[a-z0-9-]{1,12}"),
    ) {
        let harness = harness(args.iter().map(|arg| argument(arg)).collect());
        let asks_for = |wanted: &str| {
            args.iter().flatten().any(|stretch| matches!(stretch, Stretch::Placeholder(name) if *name == wanted))
        };
        let works = asks_for("model") && !asks_for("session") && !asks_for("modle");
        prop_assert_eq!(harness.check().is_ok(), works, "{:?}", harness.args);
        if !works {
            return Ok(());
        }
        let invocation = build(
            Request {
                harness: &Harness::Custom(Box::new(harness)),
                resolved: Resolved { model: "example-model".into(), env: Vec::new(), args: Vec::new() },
                effort: None,
                access: Access::Write,
                cwd: Path::new("/repo"),
                resume: session.as_deref(),
                task: &task,
                worktree: None,
            },
            Path::new("/run"),
        );
        let mut expected: Vec<String> = args
            .iter()
            .map(|arg| filled(arg, |name| match name {
                "model" => "example-model".into(),
                "cwd" => "/repo".into(),
                _ => task.clone(),
            }))
            .collect();
        expected.extend(session.map(|session| format!("--resume={session}")));
        prop_assert_eq!(invocation.args, expected);
        prop_assert_eq!(invocation.stdin, (!asks_for("prompt")).then_some(task), "the task goes one way or the other");
    }
}
