//! Reads the built-in roster and the user's from their files.

use crate::stored::roster::StoredRosterFile;
use brigade_domain::roster::entries::RosterFile;
use brigade_domain::roster::{Origin, Roster, RosterError};
use std::fmt;
use std::path::{Path, PathBuf};

const BUILT_IN: &str = include_str!("../../../roster.toml");

/// Why the roster didn't load.
#[derive(Debug)]
pub enum LoadError {
    Read {
        path: PathBuf,
        error: std::io::Error,
    },
    /// The file isn't TOML, or not a roster's tables and keys.
    Parse {
        origin: Origin,
        message: String,
    },
    /// The file reads as a roster, and one thing in it can't work.
    Invalid(RosterError),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Read { path, error } => write!(f, "can't read {}: {error}", path.display()),
            LoadError::Parse { origin, message } => write!(f, "{origin}: {message}"),
            LoadError::Invalid(error) => error.fmt(f),
        }
    }
}

pub fn built_in() -> Roster {
    #[expect(
        clippy::panic,
        reason = "it's embedded in the binary, and every test that loads a roster loads it"
    )]
    let roster = from_toml(BUILT_IN, None).unwrap_or_else(|e| panic!("the built-in roster is invalid: {e}"));
    roster
}

/// The built-in roster with the user roster at `user_file` laid over it.
/// A missing user roster is not an error.
pub fn load(user_file: &Path) -> Result<Roster, LoadError> {
    let user = match std::fs::read_to_string(user_file) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(LoadError::Read {
                path: user_file.to_path_buf(),
                error,
            });
        }
    };
    from_toml(BUILT_IN, user.as_deref().map(|text| (user_file, text)))
}

/// The roster `built_in` writes, with the user's, given as its file and
/// text, laid over it: the user's catalog entries and accounts replace
/// the built-in ones of the same name and add the rest.
pub fn from_toml(built_in: &str, user: Option<(&Path, &str)>) -> Result<Roster, LoadError> {
    let built_in = parse(built_in, Origin::BuiltIn)?;
    let user = user
        .map(|(file, text)| {
            let path = file.display().to_string();
            Ok((path.clone(), parse(text, Origin::User(path))?))
        })
        .transpose()?;
    Roster::build(built_in, user).map_err(LoadError::Invalid)
}

fn parse(text: &str, origin: Origin) -> Result<RosterFile, LoadError> {
    toml::Deserializer::parse(text)
        .and_then(StoredRosterFile::deserialize)
        .map_err(|error| LoadError::Parse {
            origin,
            message: error.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::named;
    use brigade_domain::class::Class;
    use brigade_domain::effort::Effort;
    use brigade_domain::harness::{BuiltIn, Harness, Host};
    use brigade_domain::names::NAME_RULE;
    use brigade_domain::roster::{
        FallbackError, NoAccount, NoAgent, RosterWarning, Route, Source, Subject, Switch, TurnOff, turned_off_by,
    };
    use brigade_domain::run_id::RunId;
    use brigade_domain::vars::Env;
    use std::io::Write;

    fn user_roster(text: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file
    }

    fn routes<'a>(roster: &'a Roster, name: &str) -> Vec<&'a Route> {
        roster.find_agent(name).unwrap().routes.iter().collect()
    }

    fn route_accounts<'a>(roster: &'a Roster, name: &str) -> Vec<&'a str> {
        routes(roster, name).iter().map(|r| r.account.as_str()).collect()
    }

    #[test]
    fn an_agent_two_accounts_offer_is_one_agent_with_a_route_through_each() {
        let file = user_roster(
            r#"
            [[catalog]]
            name = "opus"
            description = "A test agent"
            models = { claude = "example-claude-model", agy = "example-agy-model" }
            efforts = { agy = ["low", "medium", "high"] }
            benchmark = { source = "aa", intelligence = 42 }

            [[account]]
            name = "agy"
            harness = "agy"
            agents = ["neon", "helium", "opus"]
            "#,
        );
        let roster = load(file.path()).unwrap();
        assert_eq!(roster.names().iter().filter(|n| n.as_str() == "opus").count(), 1);
        let opus = roster.find_agent("opus").unwrap();
        assert_eq!(opus.description, "A test agent", "as the catalog writes it");
        assert_eq!(opus.benchmark.as_ref().map(|b| b.intelligence), Some(42.0));

        assert_eq!(route_accounts(&roster, "opus"), ["claude", "agy"], "in account order");
        let [via_claude, via_agy] = routes(&roster, "opus")[..] else {
            panic!("two routes")
        };
        assert_eq!(via_claude.model, "example-claude-model");
        assert_eq!(via_claude.efforts, BuiltIn::Claude.efforts());
        assert_eq!(via_agy.model, "example-agy-model");
        assert_eq!(via_agy.harness, Harness::BuiltIn(BuiltIn::Agy));
        assert_eq!(via_agy.efforts, [Effort::Low, Effort::Medium, Effort::High]);
    }

    #[test]
    fn an_agent_two_accounts_define_is_what_the_first_says_it_is() {
        let roster = from_toml(
            r#"
            [[account]]
            name = "first"
            harness = "claude"
            [[account.agent]]
            name = "reader"
            model = "example-model-30b"
            description = "The first account's words"
            best_for = "reading"
            class = "light"

            [[account]]
            name = "second"
            harness = "codex"
            [[account.agent]]
            name = "reader"
            model = "example-model-70b"
            description = "The second account's words"
            best_for = "writing"
            class = "deep"
            "#,
            None,
        )
        .unwrap();
        let [reader] = roster.agents() else { panic!("one agent") };
        assert_eq!(reader.description, "The first account's words");
        assert_eq!(reader.best_for.as_deref(), Some("reading"));
        assert_eq!(reader.class, Some(Class::Light));
        let models: Vec<&str> = routes(&roster, "reader").iter().map(|r| r.model.as_str()).collect();
        assert_eq!(
            models,
            ["example-model-30b", "example-model-70b"],
            "each route keeps its own model"
        );
    }

    #[test]
    fn accounts_opt_in_and_out_and_define_their_own_agents() {
        let file = user_roster(
            r#"
            [[account]]
            name = "claude"
            harness = "claude"
            agents = ["fable", "opus"]

            [[account]]
            name = "local"

            [[account.agent]]
            name = "lab-claude"
            harness = "claude"
            model = "$LAB_MODEL"
            effort = "medium"
            description = "A lab model"
            env = { ANTHROPIC_BASE_URL = "$LAB_SERVER" }

            [[account.agent]]
            name = "lab-codex"
            harness = "codex"
            model = "$LAB_MODEL"
            description = "A lab model"
            "#,
        );
        let roster = load(file.path()).unwrap();
        assert!(
            roster.agent(&named("sonnet")).is_none(),
            "the user's claude account leaves sonnet out"
        );
        assert_eq!(route_accounts(&roster, "lab-claude"), ["local"]);
        let lab_claude = routes(&roster, "lab-claude")[0];
        assert_eq!(lab_claude.env["ANTHROPIC_BASE_URL"], "$LAB_SERVER");
        assert_eq!(lab_claude.effort, Some(Effort::Medium));
        assert_eq!(route_accounts(&roster, "lab-codex"), ["local"]);
        assert_eq!(roster.find_account("local").unwrap().source, Source::User);
        assert_eq!(roster.find_account("codex").unwrap().source, Source::BuiltIn);
        let names: Vec<&str> = roster.accounts().iter().map(|a| a.name.as_str()).collect();
        let built_in = built_in();
        let mut expected: Vec<&str> = built_in.accounts().iter().map(|a| a.name.as_str()).collect();
        expected.push("local");
        assert_eq!(
            names, expected,
            "an account that replaces a built-in one keeps its place, and the rest follow"
        );
    }

    #[test]
    fn an_accounts_max_runs_is_read_from_the_account() {
        let roster = from_toml(
            r#"
            [[account]]
            name = "local"
            harness = "claude"
            max_runs = 2
            [[account.agent]]
            name = "reader"
            model = "example-model-30b"
            description = "A test agent"

            [[account]]
            name = "idle"
            max_runs = 3
            "#,
            None,
        )
        .unwrap();
        let reader = routes(&roster, "reader")[0];
        assert_eq!(roster.account_of(reader).max_runs, Some(2));
        assert_eq!(
            roster.find_account("idle").unwrap().max_runs,
            Some(3),
            "an account has its cap whether or not it offers an agent"
        );
    }

    #[test]
    fn missing_user_roster_leaves_the_built_ins() {
        let roster = load(Path::new("/nonexistent/brigade/roster.toml")).unwrap();
        assert_eq!(roster.names(), built_in().names());
    }

    #[test]
    fn rejects_accounts_and_agents_that_cant_work() {
        for (text, problem) in [
            (
                "[[account]]\nname = \"x\"\nharness = \"codex\"\nagents = [\"neon\"]\n",
                "account `x` offers `neon`, which the catalog has no codex model for",
            ),
            (
                "[[account]]\nname = \"x\"\nharness = \"codex\"\nagents = [\"nope\"]\n",
                "account `x` offers `nope`, which isn't in the catalog",
            ),
            (
                "[[account]]\nname = \"x\"\nagents = [\"sol\"]\n",
                "account `x` offers `sol` but names no harness to run it in",
            ),
            (
                "[[account]]\nname = \"x\"\nharness = \"agy\"\n[[account.agent]]\nname = \"n\"\nmodel = \"m\"\neffort = \"ultra\"\ndescription = \"x\"\n",
                "agent `n` has effort `ultra`, but takes effort low, medium, high, xhigh",
            ),
            (
                "[[account]]\nname = \"x\"\nharness = \"codex\"\n[[account.agent]]\nname = \"forward\"\nmodel = \"m\"\ndescription = \"x\"\n",
                "agent `forward` can't be called `forward`",
            ),
            (
                "[[account]]\nname = \"x\"\nmax_runs = 0\n",
                "account `x` has max_runs 0",
            ),
            (
                "[[account]]\nname = \"x\"\nharness = \"claude\"\n[[account.agent]]\nname = \"n\"\nmodel = \"\"\ndescription = \"x\"\n",
                "agent `n` needs a model",
            ),
            (
                "[[account]]\nname = \"x\"\nharness = \"claude\"\n[[account.agent]]\nname = \"n\"\nmodel = \"  \"\ndescription = \"x\"\n",
                "agent `n` needs a model",
            ),
            (
                "[[account]]\nname = \"x\"\nharness = \"claude\"\n[[account.agent]]\nname = \"n\"\nmodel = \"m\"\ndescription = \"\"\n",
                "agent `n` needs a description",
            ),
            (
                "[[catalog]]\nname = \"z\"\ndescription = \" \"\nmodels = { claude = \"m\" }\n",
                "agent `z` needs a description",
            ),
            (
                "[[served_model]]\nid = \"example-model-30b\"\ndescription = \"\"\n",
                "served model `example-model-30b` needs a description",
            ),
            (
                "[[catalog]]\nname = \"z\"\ndescription = \"z\"\nmodels = { claude = \"m\", agy = \"\" }\n",
                "agent `z` needs a model for agy",
            ),
            (
                "[[account]]\nname = \"1lab\"\n",
                "account `1lab` needs a name that starts with a lowercase letter and has only lowercase letters, digits and hyphens",
            ),
        ] {
            let file = user_roster(text);
            let error = load(file.path()).unwrap_err().to_string();
            assert!(error.contains(problem), "{error}");
        }
    }

    #[test]
    fn a_name_that_isnt_in_the_roster_is_refused_with_the_ones_that_are() {
        let muse = "[[harness]]\nname = \"muse\"\nprogram = \"muse-code\"\nargs = [\"{model}\"]\n[harness.output]\nformat = \"text\"\n";
        let mine =
            "[benchmark_sources.mine]\nname = \"My runs\"\nurl = \"https://example.com\"\nread = \"2026-11-27\"\n";
        let example = "[[catalog]]\nname = \"example\"\ndescription = \"A test agent\"\nmodels = { muse = \"m\" }\n";
        for (text, problem) in [
            (
                format!("{muse}[[account]]\nname = \"x\"\nharness = \"nope\"\n"),
                "runs in `nope`, which isn't a harness brigade knows; try one of: claude, codex, agy, muse",
            ),
            (
                format!("{muse}[[catalog]]\nname = \"z\"\ndescription = \"z\"\nmodels = {{ nope = \"m\" }}\n"),
                "names `nope`, which isn't a harness brigade knows; try one of: claude, codex, agy, muse",
            ),
            (
                format!(
                    "{mine}[[catalog]]\nname = \"z\"\ndescription = \"z\"\nmodels = {{ agy = \"m\" }}\nbenchmark = {{ source = \"nope\", intelligence = 1 }}\n"
                ),
                "has a benchmark from `nope`, which isn't a benchmark source; try one of: aa, mine",
            ),
        ] {
            let (_, found) = invalid(&text);
            assert!(found.ends_with(problem), "{found}");
        }
        let (_, found) = invalid(&format!(
            "{muse}{example}[[account]]\nname = \"x\"\nharness = \"muse\"\nagents = [\"nope\"]\n"
        ));
        assert!(
            found.starts_with("offers `nope`, which isn't in the catalog; try one of: ")
                && found.ends_with(", example"),
            "the built-in catalog, then the user's: {found}"
        );
    }

    #[test]
    fn a_user_catalog_entry_that_drops_a_built_in_accounts_model_is_at_fault_itself() {
        let entry =
            "[[catalog]]\nname = \"opus\"\ndescription = \"My opus\"\nmodels = { agy = \"example-agy-model\" }\n";
        assert_eq!(
            invalid(entry),
            (
                Subject::Agent("opus".into()),
                "has no claude model, but account `claude` of the built-in roster offers it".into()
            )
        );
        assert_eq!(
            invalid(&format!(
                "{entry}[[account]]\nname = \"claude\"\nharness = \"claude\"\nagents = [\"opus\"]\n"
            )),
            (
                Subject::Account("claude".into()),
                "offers `opus`, which the catalog has no claude model for".into()
            ),
            "an account of the user's own is at fault for what it offers"
        );
    }

    #[test]
    fn a_catalog_agents_efforts_must_be_ones_its_harness_takes() {
        let file = user_roster(
            r#"
            [[catalog]]
            name = "example"
            description = "A test agent"
            models = { claude = "example-model-30b" }
            efforts = { claude = ["ultra"] }
            "#,
        );
        let error = load(file.path()).unwrap_err().to_string();
        assert!(
            error.ends_with(
                "agent `example` takes effort `ultra` in claude, which takes effort low, medium, high, xhigh, max"
            ),
            "{error}"
        );
    }

    #[test]
    fn an_own_agents_efforts_must_be_ones_its_harness_takes() {
        let file = user_roster(
            r#"
            [[account]]
            name = "local"

            [[account.agent]]
            name = "example"
            harness = "claude"
            model = "example-model-30b"
            efforts = ["ultra"]
            description = "A test agent"
            "#,
        );
        let error = load(file.path()).unwrap_err().to_string();
        assert!(
            error.ends_with(
                "agent `example` takes effort `ultra` in claude, which takes effort low, medium, high, xhigh, max"
            ),
            "{error}"
        );
    }

    #[test]
    fn an_agent_whose_efforts_are_empty_takes_none_and_one_without_them_takes_its_harnesss() {
        let roster = from_toml(
            r#"
            [[catalog]]
            name = "listed"
            description = "A test agent"
            models = { claude = "example-model-30b", codex = "example-model-30b" }
            efforts = { claude = [] }

            [[account]]
            name = "claude"
            harness = "claude"
            agents = ["listed"]
            [[account.agent]]
            name = "none"
            model = "example-model-30b"
            efforts = []
            description = "A test agent"
            [[account.agent]]
            name = "unset"
            model = "example-model-30b"
            description = "A test agent"

            [[account]]
            name = "codex"
            harness = "codex"
            agents = ["listed"]
            "#,
            None,
        )
        .unwrap();
        assert_eq!(routes(&roster, "none")[0].efforts, []);
        assert_eq!(routes(&roster, "unset")[0].efforts, BuiltIn::Claude.efforts());
        let [on_claude, on_codex] = routes(&roster, "listed")[..] else {
            panic!("two routes")
        };
        assert_eq!(on_claude.efforts, []);
        assert_eq!(on_codex.efforts, BuiltIn::Codex.efforts());

        assert_eq!(
            invalid(
                "[[account]]\nname = \"x\"\nharness = \"claude\"\n[[account.agent]]\nname = \"n\"\nmodel = \
                 \"m\"\neffort = \"high\"\nefforts = []\ndescription = \"x\"\n"
            ),
            (
                Subject::Agent("n".into()),
                "has effort `high`, but takes no effort levels".into()
            )
        );
    }

    #[test]
    fn rejects_unknown_fields() {
        let file = user_roster("[[account]]\nname = \"x\"\nsandbox = \"none\"\n");
        assert!(matches!(load(file.path()), Err(LoadError::Parse { .. })));
    }

    #[test]
    fn an_effort_brigade_doesnt_know_is_refused_by_its_place_in_the_file() {
        let catalog = "[[catalog]]\nname = \"n\"\ndescription = \"d\"\nmodels = { claude = \"m\" }\n";
        let own = "[[account]]\nname = \"x\"\nharness = \"claude\"\n[[account.agent]]\nname = \"n\"\nmodel = \"m\"\n";
        let harness = "[[harness]]\nname = \"h\"\nprogram = \"h\"\nargs = []\n";
        let unknown = |name: &str| {
            format!("unknown variant `{name}`, expected one of `low`, `medium`, `high`, `xhigh`, `max`, `ultra`")
        };
        for (before, line, at, problem) in [
            (
                catalog,
                "efforts = { claude = [\"low\", \"hgih\"] }",
                "\"hgih\"",
                unknown("hgih"),
            ),
            (
                catalog,
                "benchmark = { source = \"aa\", intelligence = 1.0, effort = \"Low\" }",
                "\"Low\"",
                unknown("Low"),
            ),
            (own, "effort = \"\"", "\"\"", unknown("")),
            (own, "effort = 3", "3", "wanted string or table".into()),
            (own, "efforts = [\"extreme\"]", "\"extreme\"", unknown("extreme")),
            (
                own,
                "efforts = \"low\"",
                "\"low\"",
                "invalid type: string \"low\", expected a sequence".into(),
            ),
            (harness, "efforts = [\"none\"]", "\"none\"", unknown("none")),
        ] {
            assert_unreadable(before, line, at, &problem);
        }
    }

    #[test]
    fn a_harness_that_isnt_written_as_one_is_refused_by_its_place_in_the_file() {
        let name = "[[harness]]\nname = \"h\"\n";
        let output = format!("{name}program = \"h\"\nargs = []\n");
        let whole = format!("{output}output = {{ format = \"text\" }}\n");
        let host = format!("{whole}[harness.host]\nagents_dir = \"~/a\"\nfile = \"{{name}}.md\"\n");
        let whole_host = format!("{host}template = \"{{marker}}\"\n");
        for (before, line, at, problem) in [
            (
                "",
                "harness = \"h\"",
                "\"h\"",
                "invalid type: string \"h\", expected a sequence",
            ),
            (
                "",
                "harness = [\"h\"]",
                "\"h\"",
                "invalid type: string \"h\", expected struct CustomHarness",
            ),
            ("", "[harness]", "[harness]", "invalid type: map, expected a sequence"),
            ("", "[[harness]]", "[[harness]]", "missing field `name`"),
            (name, "program = 7", "7", "invalid type: integer `7`, expected a string"),
            (
                &whole,
                "sandbox = \"none\"",
                "sandbox",
                "unknown field `sandbox`, expected one of `name`, `product`, `program`, `args`, `efforts`, \
                 `effort_args`, `read_only_args`, `write_args`, `resume_args`, `output`, `host`",
            ),
            (
                &whole,
                "product = 7",
                "7",
                "invalid type: integer `7`, expected a string",
            ),
            (
                &whole,
                "write_args = \"--yolo\"",
                "\"--yolo\"",
                "invalid type: string \"--yolo\", expected a sequence",
            ),
            (
                &output,
                "output = \"text\"",
                "\"text\"",
                "invalid type: string \"text\", expected internally tagged enum OutputSpec",
            ),
            (
                &output,
                "output = { reply = \"/r\" }",
                "{ reply = \"/r\" }",
                "missing field `format`",
            ),
            (
                &output,
                "output = { format = \"xml\" }",
                "\"xml\"",
                "unknown variant `xml`, expected one of `text`, `json`, `jsonl`",
            ),
            (
                &output,
                "output = { format = \"text\", reply = \"/r\" }",
                "{ format = \"text\", reply = \"/r\" }",
                "unknown field `reply`, expected `limit_signs`",
            ),
            (
                &output,
                "output = { format = \"json\" }",
                "{ format = \"json\" }",
                "missing field `reply`",
            ),
            (
                &output,
                "output = { format = \"json\", reply = \"/r\", sesion = \"/s\" }",
                "{ format = \"json\", reply = \"/r\", sesion = \"/s\" }",
                "unknown field `sesion`, expected one of `reply`, `session`, `error`, `limit_signs`",
            ),
            (
                &output,
                "output = { format = \"jsonl\", reply = \"/r\", session = 1 }",
                "{ format = \"jsonl\", reply = \"/r\", session = 1 }",
                "invalid type: integer `1`, expected a string",
            ),
            (
                &whole,
                "host = \"~/a\"",
                "\"~/a\"",
                "invalid type: string \"~/a\", expected struct HostSpec",
            ),
            (&whole, "[harness.host]", "[harness.host]", "missing field `agents_dir`"),
            (
                &whole_host,
                "shell = \"bash\"",
                "shell",
                "unknown field `shell`, expected one of `agents_dir`, `file`, `template`, `shell_tool`",
            ),
            (
                &whole_host,
                "shell_tool = 3",
                "3",
                "invalid type: integer `3`, expected a string",
            ),
        ] {
            assert_unreadable(before, line, at, problem);
        }
    }

    #[test]
    fn an_entry_that_isnt_written_as_one_is_refused_by_its_place_in_the_file() {
        let source = "[benchmark_sources.aa]\nname = \"AA\"\nurl = \"https://example.com\"\n";
        let served = "[[served_model]]\nid = \"example-model-30b\"\n";
        let catalog = "[[catalog]]\nname = \"n\"\ndescription = \"d\"\n";
        let account = "[[account]]\nname = \"x\"\n";
        let own = format!("{account}[[account.agent]]\nname = \"n\"\nmodel = \"m\"\n");
        for (before, line, at, problem) in [
            (
                "",
                "acount = []",
                "acount",
                "unknown field `acount`, expected one of `benchmark_sources`, `catalog`, `served_model`, `account`, \
                 `harness`, `fallbacks`",
            ),
            (
                "",
                "fallbacks = { sol = 1 }",
                "1",
                "invalid type: integer `1`, expected a string",
            ),
            (
                "",
                "benchmark_sources = { aa = \"AA\" }",
                "\"AA\"",
                "invalid type: string \"AA\", expected struct SourceEntry",
            ),
            (
                "",
                "benchmark_sources = []",
                "[]",
                "invalid type: sequence, expected a map",
            ),
            (
                source,
                "date = \"2026-11-27\"",
                "date",
                "unknown field `date`, expected one of `name`, `url`, `read`",
            ),
            (
                source,
                "read = 2026",
                "2026",
                "invalid type: integer `2026`, expected a string",
            ),
            (
                "",
                "served_model = [\"m\"]",
                "\"m\"",
                "invalid type: string \"m\", expected struct ServedModelEntry",
            ),
            ("", "[[served_model]]", "[[served_model]]", "missing field `id`"),
            (
                served,
                "model = \"m\"",
                "model",
                "unknown field `model`, expected one of `id`, `description`, `best_for`, `benchmark`",
            ),
            (
                served,
                "description = 1",
                "1",
                "invalid type: integer `1`, expected a string",
            ),
            (
                served,
                "benchmark = \"aa\"",
                "\"aa\"",
                "invalid type: string \"aa\", expected struct BenchmarkEntry",
            ),
            (
                served,
                "benchmark = { source = \"aa\" }",
                "{ source = \"aa\" }",
                "missing field `intelligence`",
            ),
            (
                served,
                "benchmark = { source = \"aa\", score = 1 }",
                "score",
                "unknown field `score`, expected one of `source`, `intelligence`, `cost_per_task`, \
                 `minutes_per_task`, `effort`",
            ),
            (
                served,
                "benchmark = { source = \"aa\", intelligence = \"high\" }",
                "\"high\"",
                "invalid type: string \"high\", expected f64",
            ),
            (
                served,
                "benchmark = { source = \"aa\", intelligence = 1, cost_per_task = \"$1\" }",
                "\"$1\"",
                "invalid type: string \"$1\", expected f64",
            ),
            (
                "",
                "catalog = { name = \"n\" }",
                "{ name = \"n\" }",
                "invalid type: map, expected a sequence",
            ),
            (
                "",
                "catalog = [\"n\"]",
                "\"n\"",
                "invalid type: string \"n\", expected struct CatalogEntry",
            ),
            (
                "",
                "catalog = [{ name = \"n\", description = \"d\" }]",
                "{ name = \"n\", description = \"d\" }",
                "missing field `models`",
            ),
            (
                catalog,
                "model = \"m\"",
                "model",
                "unknown field `model`, expected one of `name`, `description`, `best_for`, `class`, `benchmark`, \
                 `models`, `efforts`",
            ),
            (
                catalog,
                "class = \"huge\"",
                "\"huge\"",
                "unknown variant `huge`, expected one of `deep`, `standard`, `light`, `fast`",
            ),
            (
                catalog,
                "models = \"m\"",
                "\"m\"",
                "invalid type: string \"m\", expected a map",
            ),
            (
                "",
                "account = [\"x\"]",
                "\"x\"",
                "invalid type: string \"x\", expected struct AccountEntry",
            ),
            ("", "[[account]]", "[[account]]", "missing field `name`"),
            (
                account,
                "sandbox = \"none\"",
                "sandbox",
                "unknown field `sandbox`, expected one of `name`, `enabled`, `disabled_agents`, `harness`, `agents`, \
                 `agent`, `max_runs`, `models_url`, `env`, `args`",
            ),
            (
                account,
                "enabled = \"no\"",
                "\"no\"",
                "invalid type: string \"no\", expected a boolean",
            ),
            (
                account,
                "max_runs = -1",
                "-1",
                "invalid value: integer `-1`, expected u32",
            ),
            (
                account,
                "agent = [\"n\"]",
                "\"n\"",
                "invalid type: string \"n\", expected struct OwnAgent",
            ),
            (
                account,
                "agent = [{ name = \"n\", model = \"m\" }]",
                "{ name = \"n\", model = \"m\" }",
                "missing field `description`",
            ),
            (
                &own,
                "fallback = \"sol\"",
                "fallback",
                "unknown field `fallback`, expected one of `name`, `harness`, `model`, `effort`, `efforts`, \
                 `description`, `best_for`, `class`, `benchmark`, `env`, `args`",
            ),
            (
                &own,
                "env = { A = 1 }",
                "1",
                "invalid type: integer `1`, expected a string",
            ),
        ] {
            assert_unreadable(before, line, at, problem);
        }
    }

    /// Checks that a roster of `before` and then `line` is refused with
    /// `problem`, at `at` in the line.
    fn assert_unreadable(before: &str, line: &str, at: &str, problem: &str) {
        let text = format!("{before}{line}\n");
        let number = text.lines().count().to_string();
        let gutter = " ".repeat(number.len());
        let marked = line.find(at).unwrap();
        let marks = format!("{}{}", " ".repeat(marked), "^".repeat(at.len()));
        let column = marked.saturating_add(1);
        assert_eq!(
            from_toml(&text, None).unwrap_err().to_string(),
            format!(
                "built-in roster: TOML parse error at line {number}, column {column}\n{gutter} |\n{number} | {line}\n\
                 {gutter} | {marks}\n{problem}\n"
            )
        );
    }

    /// The subject and problem of the error a user roster doesn't load with,
    /// which has to be about that file.
    fn invalid(text: &str) -> (Subject, String) {
        let file = user_roster(text);
        match load(file.path()) {
            Err(LoadError::Invalid(RosterError {
                origin,
                subject,
                problem,
            })) => {
                assert_eq!(origin, Origin::User(file.path().display().to_string()));
                (subject, problem)
            }
            other => panic!("not invalid: {other:?}"),
        }
    }

    #[test]
    fn a_duplicate_account_is_invalid_not_a_parse_error() {
        let account = "[[account]]\nname = \"x\"\n";
        assert_eq!(
            invalid(&format!("{account}{account}")),
            (Subject::Account("x".into()), "is defined twice".into())
        );
        let entry = "[[catalog]]\nname = \"example\"\ndescription = \"A test agent\"\nmodels = { claude = \"m\" }\n";
        assert_eq!(
            invalid(&format!("{entry}{entry}")),
            (Subject::Agent("example".into()), "is defined twice".into())
        );
        let model = "[[served_model]]\nid = \"example-model-30b\"\n";
        assert_eq!(
            invalid(&format!("{model}{model}")),
            (
                Subject::ServedModel("example-model-30b".into()),
                "is defined twice".into()
            )
        );
    }

    #[test]
    fn a_bad_benchmark_date_names_the_source() {
        let text =
            "[benchmark_sources.mine]\nname = \"My runs\"\nurl = \"https://example.com\"\nread = \"last week\"\n";
        assert_eq!(
            invalid(text),
            (
                Subject::BenchmarkSource("mine".into()),
                "was read on `last week`, which isn't a YYYY-MM-DD date".into()
            )
        );
        let file = user_roster(text);
        let error = load(file.path()).unwrap_err().to_string();
        assert_eq!(
            error,
            format!(
                "{}: benchmark source `mine` was read on `last week`, which isn't a YYYY-MM-DD date",
                file.path().display()
            )
        );
    }

    fn harness_with_output(output: &str) -> String {
        format!(
            "[[harness]]\nname = \"muse\"\nprogram = \"muse-code\"\nargs = [\"{{model}}\"]\n\n[harness.output]\n{output}"
        )
    }

    #[test]
    fn a_json_harness_without_a_reply_pointer_doesnt_load() {
        let file = user_roster(&harness_with_output("format = \"json\"\nsession = \"/session_id\"\n"));
        let error = load(file.path()).unwrap_err().to_string();
        assert!(error.contains("missing field `reply`"), "{error}");
    }

    #[test]
    fn a_text_harness_with_a_reply_pointer_doesnt_load() {
        let file = user_roster(&harness_with_output("format = \"text\"\nreply = \"/result\"\n"));
        let error = load(file.path()).unwrap_err().to_string();
        assert!(error.contains("unknown field `reply`"), "{error}");
        let file = user_roster(&harness_with_output(
            "format = \"text\"\nlimit_signs = [\"usage limit\"]\n",
        ));
        assert!(load(file.path()).is_ok(), "a text harness takes limit signs");
    }

    #[test]
    fn a_fallback_belongs_to_the_agent_not_to_each_route() {
        let file = user_roster(
            r#"
            [[account]]
            name = "agy"
            harness = "agy"
            agents = ["neon", "opus"]

            [fallbacks]
            sol = "opus"
            opus = "sol"
            "#,
        );
        let roster = load(file.path()).unwrap();
        assert_eq!(route_accounts(&roster, "opus"), ["claude", "agy"]);
        assert_eq!(roster.find_agent("opus").unwrap().fallback, Some(named("sol")));
        assert_eq!(
            roster.find_agent("sol").unwrap().fallback,
            Some(named("opus")),
            "a fallback can name a built-in account's agent"
        );
        assert_eq!(roster.find_agent("neon").unwrap().fallback, None);
    }

    #[test]
    fn a_disabled_account_offers_none_of_its_agents() {
        let file = user_roster("[[account]]\nname = \"agy\"\nenabled = false\n");
        let roster = load(file.path()).unwrap();
        let accounts: Vec<&str> = roster.accounts().iter().map(|a| a.name.as_str()).collect();
        assert_eq!(accounts, ["claude", "codex"]);
        let turn_off = TurnOff {
            account: "agy".into(),
            by: Switch::Enabled,
            origin: Origin::User(file.path().display().to_string()),
        };
        assert_eq!(
            roster.find_agent("neon"),
            Err(NoAgent::TurnedOff {
                name: "neon".into(),
                by: vec![turn_off.clone()],
            })
        );
        assert_eq!(
            roster.find_account("agy"),
            Err(NoAccount::TurnedOff {
                name: "agy".into(),
                origin: turn_off.origin,
            })
        );
        assert_eq!(
            roster.find_agent("opus").map(|agent| &agent.name),
            Ok(&named("opus")),
            "the claude account still offers it"
        );
    }

    #[test]
    fn a_turned_off_accounts_definition_isnt_checked() {
        let account = "[[account]]\nname = \"My Work\"\nagents = [\"opus\"]\n";
        assert_eq!(
            invalid(account),
            (
                Subject::Account("My Work".into()),
                format!("needs a name that {NAME_RULE}")
            )
        );

        let file = user_roster(&format!("{account}enabled = false\n"));
        let roster = load(file.path()).unwrap();
        assert!(matches!(
            roster.find_account("My Work"),
            Err(NoAccount::TurnedOff { .. })
        ));
    }

    #[test]
    fn an_entry_that_only_turns_agents_off_keeps_the_rest_of_the_account() {
        let file = user_roster("[[account]]\nname = \"agy\"\ndisabled_agents = [\"carbon\"]\n");
        let roster = load(file.path()).unwrap();
        assert_eq!(route_accounts(&roster, "neon"), ["agy"]);
        assert_eq!(route_accounts(&roster, "helium"), ["agy"]);
        assert_eq!(
            roster.find_agent("carbon").unwrap_err().to_string(),
            format!(
                "agent `carbon` is turned off by `disabled_agents` on account `agy` in {}",
                file.path().display()
            )
        );
        assert!(roster.find_account("agy").is_ok());
    }

    #[test]
    fn an_agent_is_turned_off_only_once_no_account_offers_it() {
        let file = user_roster(
            "[[account]]\nname = \"agy\"\nharness = \"agy\"\nagents = [\"neon\", \"opus\"]\ndisabled_agents = \
             [\"opus\"]\n",
        );
        let roster = load(file.path()).unwrap();
        assert_eq!(route_accounts(&roster, "opus"), ["claude"]);
        assert_eq!(roster.turned_off_agents().count(), 0);

        let file = user_roster(&format!(
            "{}[[account]]\nname = \"claude\"\nenabled = false\n",
            std::fs::read_to_string(file.path()).unwrap()
        ));
        let roster = load(file.path()).unwrap();
        let origin = Origin::User(file.path().display().to_string());
        let Err(NoAgent::TurnedOff { by, .. }) = roster.find_agent("opus") else {
            panic!("opus is turned off")
        };
        assert_eq!(
            by,
            [
                TurnOff {
                    account: "claude".into(),
                    by: Switch::Enabled,
                    origin: origin.clone(),
                },
                TurnOff {
                    account: "agy".into(),
                    by: Switch::DisabledAgents,
                    origin,
                },
            ],
            "every account that offered it, in account order"
        );
        assert_eq!(
            roster.find_agent("opus").unwrap_err().to_string(),
            format!(
                "agent `opus` is turned off by `enabled = false` on account `claude` and `disabled_agents` on \
                 account `agy` in {}",
                file.path().display()
            ),
            "the file they share, once"
        );
    }

    #[test]
    fn what_turned_something_off_names_each_file_once_and_not_the_one_already_named() {
        let user = Origin::User("/home/me/.config/brigade/roster.toml".into());
        let on = |account: &str, by, origin: &Origin| TurnOff {
            account: account.into(),
            by,
            origin: origin.clone(),
        };
        let by = [
            on("claude", Switch::Enabled, &user),
            on("lab", Switch::DisabledAgents, &Origin::BuiltIn),
            on("agy", Switch::DisabledAgents, &user),
        ];
        assert_eq!(
            turned_off_by(&by, None),
            "`enabled = false` on account `claude` and `disabled_agents` on account `agy` in \
             /home/me/.config/brigade/roster.toml and `disabled_agents` on account `lab` in built-in roster"
        );
        assert_eq!(
            turned_off_by(&by, Some(&user)),
            "`enabled = false` on account `claude` and `disabled_agents` on account `agy` and `disabled_agents` on \
             account `lab` in built-in roster"
        );
    }

    #[test]
    fn turning_off_an_agent_the_account_doesnt_offer_loads_with_a_warning_and_turns_nothing_off() {
        let file = user_roster("[[account]]\nname = \"agy\"\ndisabled_agents = [\"carbon\", \"argon\", \"sol\"]\n");
        let roster = load(file.path()).unwrap();
        let origin = Origin::User(file.path().display().to_string());
        let offers: Vec<String> = ["neon", "helium", "carbon"].map(String::from).into();
        let warning = |agent: &str| RosterWarning::TurnsOffWhatItDoesntOffer {
            origin: origin.clone(),
            account: "agy".into(),
            agent: agent.into(),
            offers: offers.clone(),
        };
        assert_eq!(roster.warnings(), [warning("argon"), warning("sol")]);
        assert_eq!(
            warning("argon").to_string(),
            format!(
                "{}: account `agy` has `argon` in `disabled_agents`, but doesn't offer it, so that turns nothing off; \
                 try one of: neon, helium, carbon",
                file.path().display()
            )
        );
        assert!(
            matches!(roster.find_agent("carbon"), Err(NoAgent::TurnedOff { .. })),
            "the rest of the list still holds"
        );
        assert!(
            matches!(roster.find_agent("argon"), Err(NoAgent::Unknown { .. })),
            "what it turned off is only what the account offered"
        );
        assert_eq!(route_accounts(&roster, "sol"), ["codex"]);

        let file = user_roster("[[account]]\nname = \"agy\"\nenabled = false\ndisabled_agents = [\"carbn\"]\n");
        let roster = load(file.path()).unwrap();
        assert_eq!(
            roster.warnings().len(),
            1,
            "whether or not the account is on: {:?}",
            roster.warnings()
        );

        let file = user_roster("[[account]]\nname = \"agy\"\nharness = \"agy\"\ndisabled_agents = [\"carbon\"]\n");
        let roster = load(file.path()).unwrap();
        let [warning] = roster.warnings() else {
            panic!("one warning")
        };
        assert!(
            warning.to_string().ends_with(
                "turns nothing off; it offers no agents: an entry that sets anything besides `enabled` and \
                 `disabled_agents` replaces the account of its name"
            ),
            "the harness makes the entry a new definition of agy: {warning}"
        );
    }

    #[test]
    fn an_entry_that_changes_nothing_of_the_account_of_its_name_loads_with_a_warning() {
        for entry in [
            "",
            "agents = []\n",
            "env = {}\n",
            "enabled = true\n",
            "disabled_agents = []\n",
        ] {
            let file = user_roster(&format!("[[account]]\nname = \"claude\"\n{entry}"));
            let roster = load(file.path()).unwrap();
            assert_eq!(roster.names(), built_in().names(), "{entry}");
            let warnings: Vec<String> = roster.warnings().iter().map(ToString::to_string).collect();
            assert_eq!(
                warnings,
                [format!(
                    "{}: account `claude` neither defines anything nor turns anything off, so the account of that \
                     name stays as it is; `enabled = false` turns it off, and an entry with a `harness` replaces it",
                    file.path().display()
                )],
                "{entry}"
            );
        }
        for entry in [
            "name = \"claude\"\nharness = \"claude\"\nagents = []\n",
            "name = \"claude\"\nenabled = false\n",
            "name = \"claude\"\ndisabled_agents = [\"opus\"]\n",
            "name = \"lab\"\n",
        ] {
            let file = user_roster(&format!("[[account]]\n{entry}"));
            assert_eq!(load(file.path()).unwrap().warnings(), [], "{entry}");
        }
    }

    #[test]
    fn an_entry_that_turns_off_an_account_the_roster_doesnt_have_is_invalid() {
        for entry in ["enabled = false", "disabled_agents = [\"carbon\"]"] {
            assert_eq!(
                invalid(&format!("[[account]]\nname = \"agyy\"\n{entry}\n")),
                (
                    Subject::Account("agyy".into()),
                    "only turns things off, but there's no account of that name; the accounts are claude, codex and \
                     agy"
                    .into()
                )
            );
        }
        let file = user_roster("[[account]]\nname = \"lab\"\n");
        assert!(
            load(file.path()).is_ok(),
            "an entry with only a name defines an empty account"
        );
    }

    #[test]
    fn turning_off_an_account_defined_in_the_same_file_says_where_to_put_the_switch() {
        let definition = "[[account]]\nname = \"lab\"\nharness = \"claude\"\nagents = [\"opus\"]\n";
        let turn_off = "[[account]]\nname = \"lab\"\nenabled = false\n";
        let hint = "is defined twice; put `enabled` and `disabled_agents` in its definition";
        assert_eq!(
            invalid(&format!("{definition}{turn_off}")),
            (Subject::Account("lab".into()), hint.into())
        );
        assert_eq!(
            invalid(&format!("{turn_off}{definition}")).1,
            "only turns things off, but there's no account of that name; the accounts are claude, codex and agy",
            "a turn-off has to come after what it turns off"
        );
    }

    #[test]
    fn a_catalog_agent_no_account_offers_is_told_apart_from_a_name_the_roster_doesnt_know() {
        let roster = from_toml(
            r#"
            [[catalog]]
            name = "offered"
            description = "A test agent"
            models = { claude = "m" }

            [[catalog]]
            name = "spare"
            description = "A test agent"
            models = { agy = "m", claude = "m" }

            [[account]]
            name = "claude"
            harness = "claude"
            agents = ["offered"]
            "#,
            None,
        )
        .unwrap();
        assert_eq!(
            roster.find_agent("nope").unwrap_err().to_string(),
            "no agent `nope` in the roster; try one of: offered"
        );
        assert_eq!(
            roster.find_agent("spare").unwrap_err().to_string(),
            "no account offers `spare`; the catalog has it for claude or agy, so declare an account in your roster \
             with one of those harnesses and `agents = [\"spare\"]`",
            "the built-in harnesses in their own order"
        );
    }

    #[test]
    fn a_fallback_is_between_two_agents_of_the_roster() {
        let built_in = built_in();
        let known = built_in.names();
        let offer_spare = "the catalog has it for claude, so declare an account in your roster with `harness = \"claude\"` and \
             `agents = [\"spare\"]`";
        for (fallbacks, problem) in [
            ("sol = \"sol\"", FallbackError::ItSelf.to_string()),
            (
                "sol = \"nope\"",
                FallbackError::NoAgent(NoAgent::Unknown {
                    name: "nope".into(),
                    known: known.iter().map(|&name| name.clone()).collect(),
                })
                .to_string(),
            ),
            (
                "nope = \"sol\"",
                format!(
                    "has a fallback, but isn't in the roster; try one of: {}",
                    known.iter().map(|name| name.as_str()).collect::<Vec<_>>().join(", ")
                ),
            ),
            (
                "sol = \"spare\"",
                format!("can't fall back to `spare`, which isn't offered by any account; {offer_spare}"),
            ),
            (
                "spare = \"sol\"",
                format!("has a fallback, but isn't offered by any account; {offer_spare}"),
            ),
        ] {
            let (subject, found) = invalid(&format!(
                "[[catalog]]\nname = \"spare\"\ndescription = \"A test agent\"\nmodels = {{ claude = \"m\" }}\n\n\
                 [fallbacks]\n{fallbacks}\n"
            ));
            let agent = fallbacks.split(' ').next().unwrap();
            assert_eq!((subject, found), (Subject::Agent(agent.into()), problem));
        }
    }

    #[test]
    fn a_fallback_to_or_from_a_turned_off_agent_says_where_it_was_turned_off() {
        let turn_off = "[[account]]\nname = \"agy\"\ndisabled_agents = [\"carbon\"]\n";
        for (fallbacks, problem) in [
            (
                "sol = \"carbon\"",
                "agent `sol` can't fall back to `carbon`, which is turned off",
            ),
            ("carbon = \"sol\"", "agent `carbon` has a fallback, but is turned off"),
        ] {
            let file = user_roster(&format!("{turn_off}[fallbacks]\n{fallbacks}\n"));
            let error = load(file.path()).unwrap_err().to_string();
            assert_eq!(
                error,
                format!(
                    "{}: {problem} by `disabled_agents` on account `agy`",
                    file.path().display()
                ),
                "the file the error is about, named once"
            );
        }
    }

    #[test]
    fn a_routes_limit_model_and_an_accounts_model_ids_expand_variables_and_strip_effort_suffixes() {
        let roster = from_toml(
            r#"
[[account]]
name = "agy"
harness = "agy"
[[account.agent]]
name = "custom"
model = "$LAB_MODEL"
description = "Custom"
[[account.agent]]
name = "unset"
model = "$MISSING"
description = "Unset"
"#,
            None,
        )
        .unwrap();
        let env = Env::from_pairs([("LAB_MODEL", "claude-opus-5-5-low")]);
        let custom = routes(&roster, "custom")[0];
        let unset = routes(&roster, "unset")[0];
        assert_eq!(custom.limit_model(&env).unwrap(), "claude-opus-5-5");
        assert!(unset.limit_model(&env).is_err());

        let account = roster.find_account("agy").unwrap();
        assert_eq!(roster.model_ids(account, &env), ["claude-opus-5-5"]);
    }

    /// The agents a built-in host gets a forwarder for.
    fn forwarded_in(roster: &Roster, host: BuiltIn) -> Vec<&str> {
        let host = Host::BuiltIn(host);
        let forwarded = roster.agents().iter().filter(|agent| agent.forwarded_in(&host));
        forwarded.map(|agent| agent.name.as_str()).collect()
    }

    #[test]
    fn a_host_gets_no_forwarder_for_a_plain_agent_of_its_own_family() {
        let roster = from_toml(
            r#"
[[catalog]]
name = "plain"
description = "Test agent"
models = { claude = "claude-model", codex = "codex-model" }

[[account]]
name = "claude"
harness = "claude"
agents = ["plain"]

[[account]]
name = "codex"
harness = "codex"
agents = ["plain"]
"#,
            None,
        )
        .unwrap();
        assert_eq!(forwarded_in(&roster, BuiltIn::Claude), Vec::<&str>::new());
        assert_eq!(
            forwarded_in(&roster, BuiltIn::Codex),
            ["plain"],
            "its first route runs in Claude Code, so Codex forwards it though it has a Codex route"
        );
        assert_eq!(forwarded_in(&roster, BuiltIn::Agy), ["plain"]);
    }

    #[test]
    fn a_catalog_agent_stays_native_in_its_own_host_on_another_login() {
        let roster = from_toml(
            r#"
[[catalog]]
name = "plain"
description = "Test agent"
models = { claude = "claude-model" }

[[account]]
name = "second-login"
harness = "claude"
env = { CLAUDE_CONFIG_DIR = "$HOME/.claude-second" }
agents = ["plain"]
"#,
            None,
        )
        .unwrap();
        assert_eq!(forwarded_in(&roster, BuiltIn::Claude), Vec::<&str>::new());
        assert_eq!(forwarded_in(&roster, BuiltIn::Codex), ["plain"]);
    }

    #[test]
    fn an_agent_its_env_or_args_set_apart_keeps_its_forwarder_in_its_own_family() {
        let roster = from_toml(
            r#"
[[account]]
name = "second-login"
harness = "claude"
env = { CLAUDE_CONFIG_DIR = "$HOME/.claude-second" }
[[account.agent]]
name = "second-claude"
model = "claude-model"
description = "Test agent"

[[account]]
name = "local"
[[account.agent]]
name = "local-claude"
harness = "claude"
model = "example-model-30b"
description = "Test agent"
env = { ANTHROPIC_BASE_URL = "$MY_MODEL_SERVER" }
[[account.agent]]
name = "flagged-claude"
harness = "claude"
model = "claude-model"
description = "Test agent"
args = ["--example-flag"]
"#,
            None,
        )
        .unwrap();
        assert_eq!(
            forwarded_in(&roster, BuiltIn::Claude),
            ["second-claude", "local-claude", "flagged-claude"]
        );
    }

    /// An agent whose model, env and args all need variables.
    const LAB: &str = r#"
        [[account]]
        name = "lab"
        harness = "claude"
        env = { ENDPOINT = "${SERVER}/v1" }
        args = ["--endpoint=$SERVER"]
        [[account.agent]]
        name = "reader"
        model = "$MODEL"
        description = "A lab agent"
    "#;

    #[test]
    fn a_routes_model_env_and_args_expand_from_the_environment() {
        let roster = from_toml(LAB, None).unwrap();
        let vars = Env::from_pairs([("MODEL", "example-model"), ("SERVER", "https://example.org")]);
        let route = routes(&roster, "reader")[0].resolve(&vars).unwrap();
        assert_eq!(route.model, "example-model");
        assert_eq!(route.env, [("ENDPOINT".into(), "https://example.org/v1".into())]);
        assert_eq!(route.args, ["--endpoint=https://example.org"]);
    }

    #[test]
    fn an_unset_variable_is_named_with_the_route_or_account_that_needs_it() {
        let roster = from_toml(LAB, None).unwrap();
        let vars = Env::from_pairs([("MODEL", "example-model")]);
        let route = routes(&roster, "reader")[0].resolve(&vars).unwrap_err();
        assert_eq!(
            route.to_string(),
            "`reader` on the lab account needs $SERVER, which isn't set"
        );
        let account = roster.accounts()[0].resolve(&vars).unwrap_err();
        assert_eq!(account.to_string(), "the lab account needs $SERVER, which isn't set");
    }

    #[test]
    fn a_model_its_variable_leaves_blank_is_refused_naming_the_variable() {
        let roster = from_toml(LAB, None).unwrap();
        let route = routes(&roster, "reader")[0];
        for blank in ["", "  "] {
            let vars = Env::from_pairs([("MODEL", blank), ("SERVER", "https://example.org")]);
            let refused = route.resolve(&vars).unwrap_err();
            assert_eq!(
                refused.to_string(),
                "`reader` on the lab account needs $MODEL, which is blank"
            );
            assert_eq!(route.listed_model(&vars), "$MODEL");
        }
        let vars = Env::from_pairs([("SERVER", "")]);
        let account = roster.accounts()[0].resolve(&vars).unwrap();
        assert_eq!(
            account.args,
            ["--endpoint="],
            "only a model needs its variables to say something"
        );
    }

    #[test]
    fn a_route_whose_values_escape_a_dollar_needs_no_variable() {
        let roster = from_toml(
            r#"
            [[account]]
            name = "lab"
            harness = "claude"
            env = { PASSWORD = "pa$$word" }
            args = ["--price=$$5"]
            [[account.agent]]
            name = "reader"
            model = "model-$$HOME"
            description = "A lab agent"
            "#,
            None,
        )
        .unwrap();
        let route = routes(&roster, "reader")[0];
        let resolved = route.resolve(&Env::default()).unwrap();
        assert_eq!(resolved.model, "model-$HOME");
        assert_eq!(resolved.env, [("PASSWORD".into(), "pa$word".into())]);
        assert_eq!(resolved.args, ["--price=$5"]);
        assert_eq!(route.listed_model(&Env::default()), "model-$HOME");
    }

    #[test]
    fn every_agent_name_makes_a_valid_run_id() {
        let roster = built_in();
        let others = ["a", "lab-claude", "x9-"].map(named);
        for name in roster.names().into_iter().chain(&others) {
            for token in [0, 0xab_cdef, u32::MAX] {
                let id = RunId::new(name, token);
                assert_eq!(RunId::parse(id.as_str()), Ok(id.clone()), "{id}");
            }
        }
    }
}
