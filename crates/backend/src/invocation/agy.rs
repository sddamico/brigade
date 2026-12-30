//! How agy runs, and how its JSON result is read.

use super::{HarnessLimit, LimitScope, Output, ParseFailure, Read, Reply, Request, session_id, strings};
use crate::json;
use brigade_domain::access::Access;
use brigade_domain::effort::Effort;
use serde_json::Value;

const READ_ONLY_SETTINGS: &str = r#"{"permissions":{"deny":["write_file(*)","edit_file(*)"]}}"#;

/// The options for a model and an effort.
pub(super) fn on_model(model: &str, effort: Option<Effort>) -> Vec<String> {
    let mut args = strings(&["--model", model]);
    if let Some(effort) = effort {
        args.extend(strings(&["--effort", effort.as_str()]));
    }
    args
}

/// The command line for a run, with the prompt in it: agy has no stdin prompt,
/// and a bare `-p <prompt>` is rejected when the prompt starts with a dash.
pub(super) fn args(req: &Request, prompt: &str) -> Vec<String> {
    let mut args = vec![format!("--print={prompt}")];
    args.extend(on_model(&req.resolved.model, req.effort));
    args.extend(strings(&["--output-format", "json", "--dangerously-skip-permissions"]));
    if req.access == Access::ReadOnly {
        args.extend(strings(&["--settings", READ_ONLY_SETTINGS]));
    }
    if let Some(session) = req.resume {
        args.extend(strings(&["--conversation", session]));
    }
    args.extend_from_slice(&req.resolved.args);
    args
}

/// agy's JSON result. It doesn't say what a limit covers, so one is taken to be
/// the model's.
pub(super) fn reply(output: &Output) -> Read {
    let Ok(v) = serde_json::from_str::<Value>(output.stdout.trim()) else {
        return (
            Err(ParseFailure::NoResult(
                "Antigravity didn't print a JSON result".to_string(),
            )),
            None,
        );
    };
    let session = session_id(json::at(&v, &["conversation_id"]));
    let status = json::at(&v, &["status"]).as_str().unwrap_or("no status");
    if status != "SUCCESS" {
        // agy's error JSON is only a message ("Your AI credits balance is too
        // low to continue."), so the AGY_ERROR line on stderr carries the
        // status; a transport error names it in the message instead.
        let error_text = json::at(&v, &["error"]).as_str().unwrap_or_default();
        let is_limit = agy_error(&output.stderr).is_some_and(|e| json::at(&e, &["status"]) == "RESOURCE_EXHAUSTED")
            || LIMIT_SIGNS.iter().any(|sign| error_text.contains(sign));
        let failure = match json::at(&v, &["error"]).as_str() {
            Some(error) if is_limit => ParseFailure::Limited(HarnessLimit {
                message: error.to_string(),
                scope: LimitScope::Model,
                resets_at: None,
            }),
            Some(error) => ParseFailure::Reported(signed_out(&output.stderr).unwrap_or(error).to_string()),
            None => ParseFailure::NoResult(format!("Antigravity ended with {status}")),
        };
        return (Err(failure), session);
    }
    let result = match json::at(&v, &["response"]).as_str() {
        Some(response) => Ok(Reply {
            message: response.trim_end().to_string(),
        }),
        None => Err(ParseFailure::NoResult(
            "Antigravity's result had no response".to_string(),
        )),
    };
    (result, session)
}

/// How agy's error message says a usage limit was hit when no AGY_ERROR line
/// came with it.
const LIMIT_SIGNS: [&str; 3] = [
    "RESOURCE_EXHAUSTED",
    "Resource has been exhausted",
    "exhausted your quota",
];

/// How agy says on stderr that nobody is signed in, and what to run. Its JSON
/// has only "authentication failed or timed out".
fn signed_out(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .filter_map(|line| line.strip_prefix("Error: "))
        .find(|said| said.starts_with("authentication required"))
}

/// The structured `AGY_ERROR: {...}` line agy prints on stderr when a turn
/// fails.
fn agy_error(stderr: &str) -> Option<Value> {
    stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("AGY_ERROR: "))
        .and_then(|json| serde_json::from_str(json).ok())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{AGY, has_pair, invocation, output, parsed, route};
    use super::*;
    use crate::invocation::READ_ONLY_NOTE;

    #[test]
    fn agy_takes_the_prompt_in_the_print_flag_and_denies_writes_when_read_only() {
        let inv = invocation(&route(AGY, "example-model"), Access::ReadOnly, Some("c-1"));
        assert_eq!(inv.args[0], format!("--print={READ_ONLY_NOTE}do it"));
        assert!(has_pair(&inv.args, "--settings", READ_ONLY_SETTINGS));
        assert!(has_pair(&inv.args, "--conversation", "c-1"));
        assert!(has_pair(&inv.args, "--effort", "high"));
        assert_eq!(inv.stdin, None);

        let write = invocation(&route(AGY, "example-model"), Access::Write, None);
        assert!(!write.args.contains(&"--settings".to_string()));
    }

    #[test]
    fn parses_agy_success_and_error() {
        let ok = parsed(&AGY, include_str!("../../../../tests/fixtures/agy/reply.stdout"));
        assert_eq!(
            (ok.result, ok.session.as_deref()),
            (
                Ok(Reply {
                    message: "agy reply".into()
                }),
                Some("agy-conversation")
            )
        );
        let err = include_str!("../../../../tests/fixtures/agy/error.stdout");
        assert_eq!(
            parsed(&AGY, err).result,
            Err(ParseFailure::Reported("model not available".into()))
        );
    }

    #[test]
    fn a_signed_out_agy_says_how_to_sign_in() {
        let output = Output {
            stderr: include_str!("../../../../tests/fixtures/agy/signed-out.stderr").into(),
            ..output(include_str!("../../../../tests/fixtures/agy/signed-out.stdout"))
        };
        assert_eq!(
            reply(&output).0,
            Err(ParseFailure::Reported(
                "authentication required. Run 'agy login' or 'agy' to log in, then retry.".into()
            ))
        );
    }
}
