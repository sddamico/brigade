use std::collections::BTreeMap;
use std::fmt;

/// The environment's variables as `main` read them at startup. Everything else
/// reads this snapshot, never the process's own environment.
#[derive(Clone, Default)]
pub struct Env(BTreeMap<String, String>);

impl Env {
    pub fn from_process() -> Self {
        #[expect(clippy::disallowed_methods, reason = "this is the one place that reads them")]
        let vars = std::env::vars_os();
        Self::from_pairs(vars.filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?))))
    }

    pub fn from_pairs(pairs: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>) -> Self {
        Self(
            pairs
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        )
    }

    pub fn var(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }
}

/// Names only: a roster passes credentials through variables.
impl fmt::Debug for Env {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// What a template with an unset variable belongs to.
#[derive(Clone, Debug, PartialEq)]
pub enum NeededBy {
    Route { agent: String, account: String },
    Account(String),
    Harness(String),
    ModelsUrl(String),
}

impl NeededBy {
    pub fn route(agent: &str, account: &str) -> Self {
        Self::Route {
            agent: agent.to_owned(),
            account: account.to_owned(),
        }
    }

    pub fn expand(&self, value: &str, env: &Env) -> Result<String, UnsetVar> {
        expand(value, env).map_err(|name| UnsetVar {
            name: name.to_owned(),
            needed_by: self.clone(),
            gap: VarGap::Unset,
        })
    }

    /// A route's model, expanded. The roster refuses a blank model, so one
    /// that expands to nothing is its first variable's doing.
    pub fn expand_model(&self, template: &str, env: &Env) -> Result<String, UnsetVar> {
        let model = self.expand(template, env)?;
        if !is_blank(&model) {
            return Ok(model);
        }
        #[expect(
            clippy::expect_used,
            reason = "check_model refuses a template that's blank by itself"
        )]
        let name = pieces(template)
            .into_iter()
            .find_map(|piece| match piece {
                Piece::Var(name) => Some(name),
                Piece::Text(_) => None,
            })
            .expect("a blank model came from a variable");
        Err(UnsetVar {
            name: name.to_owned(),
            needed_by: self.clone(),
            gap: VarGap::Blank,
        })
    }

    pub(crate) fn resolve<M>(
        &self,
        model: M,
        env: &BTreeMap<String, String>,
        args: &[String],
        vars: &Env,
    ) -> Result<Resolved<M>, UnsetVar> {
        Ok(Resolved {
            model,
            env: env
                .iter()
                .map(|(k, v)| Ok((k.clone(), self.expand(v, vars)?)))
                .collect::<Result<_, UnsetVar>>()?,
            args: args
                .iter()
                .map(|arg| self.expand(arg, vars))
                .collect::<Result<_, _>>()?,
        })
    }
}

#[derive(Debug, PartialEq)]
pub struct UnsetVar {
    pub name: String,
    pub needed_by: NeededBy,
    pub gap: VarGap,
}

/// Why a variable leaves a template without a value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VarGap {
    Unset,
    /// Set, but to nothing a route's model can be.
    Blank,
}

/// What a template lacks, as a refused run and a listing both say it.
pub fn needs(name: &str, gap: VarGap) -> String {
    let why = match gap {
        VarGap::Unset => "isn't set",
        VarGap::Blank => "is blank",
    };
    format!("needs ${name}, which {why}")
}

impl UnsetVar {
    /// What isn't set and what needs it, as a session in `mcp_host` reads it,
    /// or as the command line says it when there is none. A host may pass
    /// its MCP server fewer variables than the user's shell has, and nothing
    /// in the session can change which, so the fix is in the roster.
    pub fn message_for(&self, mcp_host: Option<&str>) -> String {
        match mcp_host {
            Some(host) => {
                format!(
                    "{self} in the environment {host} gave brigade's MCP server, so write the value into the roster"
                )
            }
            None => self.to_string(),
        }
    }
}

impl fmt::Display for UnsetVar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.needed_by {
            NeededBy::Route { agent, account } => write!(f, "`{agent}` on the {account} account"),
            NeededBy::Account(account) => write!(f, "the {account} account"),
            NeededBy::Harness(harness) => write!(f, "harness `{harness}`'s agents_dir"),
            NeededBy::ModelsUrl(account) => write!(f, "the {account} account's models_url"),
        }?;
        write!(f, " {}", needs(&self.name, self.gap))
    }
}

/// A route's model, env and args with their variables expanded: what its
/// harness starts with. An account has no model of its own.
#[derive(Debug, PartialEq)]
pub struct Resolved<M = String> {
    pub model: M,
    pub env: Vec<(String, String)>,
    pub args: Vec<String>,
}

/// Whether a model or description says nothing.
pub fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

/// A template's literal text and the variables it reads, in order.
enum Piece<'a> {
    Text(&'a str),
    Var(&'a str),
}

/// `$NAME` and `${NAME}` are variables. `$$` is one `$` of text, so a
/// credential can hold one. A lone `$` is text.
fn pieces(value: &str) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let mut rest = value;
    while let Some((before, after)) = rest.split_once('$') {
        pieces.push(Piece::Text(before));
        if let Some(escaped) = after.strip_prefix('$') {
            pieces.push(Piece::Text("$"));
            rest = escaped;
            continue;
        }
        let (name, tail) = match after.strip_prefix('{') {
            Some(braced) => braced.split_once('}').unwrap_or(("", after)),
            None => {
                let end = after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after.len());
                after.split_at_checked(end).unwrap_or((after, ""))
            }
        };
        if name.is_empty() {
            pieces.push(Piece::Text("$"));
            rest = after;
            continue;
        }
        pieces.push(Piece::Var(name));
        rest = tail;
    }
    pieces.push(Piece::Text(rest));
    pieces
}

/// Expands a template's variables from the environment, or names the first
/// unset one.
pub(crate) fn expand<'a>(value: &'a str, env: &Env) -> Result<String, &'a str> {
    pieces(value)
        .into_iter()
        .map(|piece| match piece {
            Piece::Text(text) => Ok(text),
            Piece::Var(name) => env.var(name).ok_or(name),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::roster::Roster;

    const ROSTER: &str = r#"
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
        let roster = Roster::from_test_toml(ROSTER);
        let vars = Env::from_pairs([("MODEL", "example-model"), ("SERVER", "https://example.org")]);
        let route = roster.routes("reader")[0].resolve(&vars).unwrap();
        assert_eq!(route.model, "example-model");
        assert_eq!(route.env, [("ENDPOINT".into(), "https://example.org/v1".into())]);
        assert_eq!(route.args, ["--endpoint=https://example.org"]);
    }

    #[test]
    fn an_unset_variable_is_named_with_the_route_or_account_that_needs_it() {
        let roster = Roster::from_test_toml(ROSTER);
        let vars = Env::from_pairs([("MODEL", "example-model")]);
        let route = roster.routes("reader")[0].resolve(&vars).unwrap_err();
        assert_eq!(
            route.to_string(),
            "`reader` on the lab account needs $SERVER, which isn't set"
        );
        let account = roster.accounts()[0].resolve(&vars).unwrap_err();
        assert_eq!(account.to_string(), "the lab account needs $SERVER, which isn't set");
    }

    #[test]
    fn a_model_its_variable_leaves_blank_is_refused_naming_the_variable() {
        let roster = Roster::from_test_toml(ROSTER);
        let route = roster.routes("reader")[0];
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
    fn an_unset_variable_names_the_mcp_host_whose_environment_lacked_it() {
        let unset = NeededBy::ModelsUrl("lab".into())
            .expand("$SERVER/v1/models", &Env::default())
            .unwrap_err();
        assert_eq!(
            unset.message_for(Some("Codex")),
            "the lab account's models_url needs $SERVER, which isn't set in the environment Codex gave brigade's \
             MCP server, so write the value into the roster"
        );
        assert_eq!(
            unset.message_for(None),
            "the lab account's models_url needs $SERVER, which isn't set",
            "the command line has the user's own environment"
        );
    }

    #[test]
    fn debugging_the_environment_only_lists_variable_names() {
        let vars = Env::from_pairs([("API_TOKEN", "private value")]);
        let debug = format!("{vars:?}");
        assert!(debug.contains("API_TOKEN"));
        assert!(!debug.contains("private value"));
    }

    #[test]
    fn expand_keeps_a_lone_dollar() {
        assert_eq!(expand("cost $ 5 ${", &Env::default()).unwrap(), "cost $ 5 ${");
    }

    #[test]
    fn a_doubled_dollar_is_one_literal_dollar_and_names_no_variable() {
        let vars = Env::from_pairs([("HOME", "/home/someone"), ("word", "unused")]);
        assert_eq!(expand("pa$$word", &vars).unwrap(), "pa$word");
        assert_eq!(expand("$$HOME $HOME", &vars).unwrap(), "$HOME /home/someone");
        assert_eq!(expand("$$${HOME}", &vars).unwrap(), "$/home/someone");
        assert_eq!(expand("cost $$$ 5", &Env::default()).unwrap(), "cost $$ 5");
    }

    #[test]
    fn a_route_whose_values_escape_a_dollar_needs_no_variable() {
        let roster = Roster::from_test_toml(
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
        );
        let route = roster.routes("reader")[0];
        let resolved = route.resolve(&Env::default()).unwrap();
        assert_eq!(resolved.model, "model-$HOME");
        assert_eq!(resolved.env, [("PASSWORD".into(), "pa$word".into())]);
        assert_eq!(resolved.args, ["--price=$5"]);
        assert_eq!(route.listed_model(&Env::default()), "model-$HOME");
    }
}
