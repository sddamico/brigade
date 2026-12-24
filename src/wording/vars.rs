use super::{Kinded, Reader};
use brigade_domain::vars::UnsetVar;

impl Kinded for UnsetVar {
    fn kind(&self) -> &'static str {
        "unset_var"
    }

    /// A host may pass its MCP server fewer variables than the user's shell
    /// has, and nothing in the session can change which, so the fix is in the
    /// roster.
    fn message(&self, reader: Reader<'_>) -> String {
        match reader {
            Reader::Session { host } => format!(
                "{self} in the environment {host} gave brigade's MCP server, so write the value into the roster"
            ),
            Reader::CommandLine => self.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::named;
    use brigade_domain::vars::{Env, NeededBy};

    #[test]
    fn an_unset_variable_names_the_mcp_host_whose_environment_lacked_it() {
        let unset = NeededBy::ModelsUrl(named("lab"))
            .expand("$SERVER/v1/models", &Env::default())
            .unwrap_err();
        assert_eq!(
            unset.message(Reader::Session { host: "Codex" }),
            "the lab account's models_url needs $SERVER, which isn't set in the environment Codex gave brigade's \
             MCP server, so write the value into the roster"
        );
        assert_eq!(
            unset.message(Reader::CommandLine),
            "the lab account's models_url needs $SERVER, which isn't set",
            "the command line has the user's own environment"
        );
    }
}
