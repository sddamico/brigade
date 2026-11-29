use std::collections::BTreeMap;
use std::fmt;

/// The environment's variables as `main` read them at startup. Everything else
/// reads this snapshot, never the process's own environment.
#[derive(Clone, Default)]
pub struct Env(BTreeMap<String, String>);

impl Env {
    pub fn from_process() -> Self {
        Self::from_pairs(
            std::env::vars_os().filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?))),
        )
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
        write!(f, " needs ${}, which isn't set", self.name)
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

/// Expands `$NAME` and `${NAME}` from the environment, or names the first
/// unset variable. A lone `$` is kept as is.
pub(crate) fn expand<'a>(value: &'a str, env: &Env) -> Result<String, &'a str> {
    let mut out = String::new();
    let mut rest = value;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let (name, tail) = match after.strip_prefix('{') {
            Some(braced) => match braced.find('}') {
                Some(end) => (&braced[..end], &braced[end + 1..]),
                None => ("", after),
            },
            None => {
                let end = after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after.len());
                (&after[..end], &after[end..])
            }
        };
        if name.is_empty() {
            out.push('$');
            rest = after;
            continue;
        }
        out.push_str(env.var(name).ok_or(name)?);
        rest = tail;
    }
    out.push_str(rest);
    Ok(out)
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
}
