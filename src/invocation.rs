//! How a run becomes a command line for its harness's CLI, and how that CLI's
//! output becomes a reply.

use crate::accounts::Usage;
use crate::custom::{self, Parsed};
use crate::harness::{Access, Effort, Harness};
use crate::worktree::Worktree;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Prepended to read-only tasks. Claude Code and agy keep their shell on a
/// read-only run, so the agent is told as well as restricted.
pub const READ_ONLY_NOTE: &str =
    "This is a read-only run: investigate and report back, but don't create, edit or delete files.\n\n";

const CLAUDE_EDIT_TOOLS: &str = "Edit,Write,NotebookEdit";
const AGY_READ_ONLY_SETTINGS: &str = r#"{"permissions":{"deny":["write_file(*)","edit_file(*)"]}}"#;

/// What a command line is made from: the route's harness, model, env and
/// args, and the run's choices.
pub struct Request<'a> {
    pub harness: &'a Harness,
    /// The route's model unless the call overrides it, before $VAR expansion.
    pub model: &'a str,
    /// The route's env and args, before $VAR expansion.
    pub env: &'a BTreeMap<String, String>,
    pub args: &'a [String],
    /// None leaves the effort to the harness's own default.
    pub effort: Option<Effort>,
    pub access: Access,
    pub cwd: &'a Path,
    pub resume: Option<&'a str>,
    pub task: &'a str,
    /// Where Codex writes its final message (`codex exec -o`).
    pub last_message_file: &'a Path,
    pub worktree: Option<&'a Worktree>,
}

#[derive(Debug, PartialEq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub stdin: String,
}

#[derive(Debug, PartialEq)]
pub struct UnsetVar(pub String);

#[derive(Debug, PartialEq)]
pub struct Reply {
    pub session: Option<String>,
    pub message: String,
}

pub fn build(req: &Request, var: &dyn Fn(&str) -> Option<String>) -> Result<Invocation, UnsetVar> {
    let model = expand(req.model, var)?;
    let extra = req.args.iter().map(|a| expand(a, var)).collect::<Result<Vec<_>, _>>()?;
    let env = req
        .env
        .iter()
        .map(|(k, v)| Ok((k.clone(), expand(v, var)?)))
        .collect::<Result<Vec<_>, UnsetVar>>()?;
    let prompt = match (req.access, req.worktree) {
        (Access::ReadOnly, _) => format!("{READ_ONLY_NOTE}{}", req.task),
        (Access::Write, Some(worktree)) => format!("{}{}", worktree_note(worktree), req.task),
        (Access::Write, None) => req.task.to_string(),
    };
    let read_only = req.access == Access::ReadOnly;

    let mut args = Vec::new();
    let mut stdin = String::new();
    let effort = req.effort.map(|e| e.as_str());
    match req.harness {
        Harness::Custom(custom) => {
            let cwd = req.cwd.to_string_lossy();
            let call = custom::Args {
                model: &model,
                effort: req.effort,
                access: req.access,
                resume: req.resume,
                cwd: &cwd,
            };
            let (line, prompt_in_args) = custom.args(&call, &prompt);
            args.extend(line);
            args.extend(extra);
            if !prompt_in_args {
                stdin = prompt;
            }
        }
        Harness::Claude => {
            args.extend(strings(&["-p", "--model", &model]));
            if let Some(effort) = effort {
                args.extend(strings(&["--effort", effort]));
            }
            args.extend(strings(&[
                "--output-format",
                "stream-json",
                "--verbose",
                "--dangerously-skip-permissions",
            ]));
            if read_only {
                args.extend(strings(&["--disallowedTools", CLAUDE_EDIT_TOOLS]));
            }
            if let Some(session) = req.resume {
                args.extend(strings(&["--resume", session]));
            }
            args.extend(extra);
            stdin = prompt;
        }
        Harness::Codex => {
            let cwd = req.cwd.to_string_lossy();
            let last_message = req.last_message_file.to_string_lossy();
            args.extend(strings(&["exec", "-m", &model]));
            if let Some(effort) = effort {
                args.extend(["-c".to_string(), format!("model_reasoning_effort={effort}")]);
            }
            args.extend(strings(&[
                "-C",
                &cwd,
                "--skip-git-repo-check",
                "--json",
                "-o",
                &last_message,
            ]));
            if read_only {
                args.extend(strings(&["-s", "read-only"]));
            } else {
                args.push("--dangerously-bypass-approvals-and-sandbox".into());
            }
            args.extend(extra);
            // exec's own flags only apply when they come before `resume`.
            if let Some(session) = req.resume {
                args.extend(strings(&["resume", session]));
            }
            args.push("-".into());
            stdin = prompt;
        }
        Harness::Agy => {
            // agy has no stdin prompt, and a bare `-p <prompt>` is rejected when
            // the prompt starts with a dash.
            args.push(format!("--print={prompt}"));
            args.extend(strings(&["--model", &model]));
            if let Some(effort) = effort {
                args.extend(strings(&["--effort", effort]));
            }
            args.extend(strings(&["--output-format", "json", "--dangerously-skip-permissions"]));
            if read_only {
                args.extend(strings(&["--settings", AGY_READ_ONLY_SETTINGS]));
            }
            if let Some(session) = req.resume {
                args.extend(strings(&["--conversation", session]));
            }
            args.extend(extra);
        }
    }
    Ok(Invocation {
        program: req.harness.program().to_string(),
        args,
        env,
        cwd: req.cwd.to_path_buf(),
        stdin,
    })
}

#[derive(Debug, PartialEq)]
pub enum ParseFailure {
    /// The account the harness runs on is out of usage. The message says when
    /// it resets, when the harness says.
    Limited(String),
    /// The harness reported its own error, which already says what went wrong.
    Reported(String),
    /// The harness left no usable result; its stderr may explain why.
    NoResult(String),
}

/// Briefs often give paths in the user's checkout, and an agent that follows
/// them changes the checkout instead of its worktree.
fn worktree_note(worktree: &Worktree) -> String {
    format!(
        "You're working in a git worktree made for this task, at {} on branch {}. {} is the user's own \
         checkout of the same repo: don't run commands in it or change anything there, even where this task \
         gives paths in it. Every file is at the same place relative to the repo root here, so use this \
         worktree's copy.\n\n",
        worktree.path.display(),
        worktree.branch,
        worktree.checkout.display(),
    )
}

/// Reads the harness's final output. `last_message` is the file Codex wrote its
/// final message to, when it wrote one.
pub fn parse(
    harness: &Harness,
    stdout: &str,
    stderr: &str,
    last_message: Option<&str>,
    succeeded: bool,
) -> Result<Reply, ParseFailure> {
    match harness {
        Harness::Custom(custom) => match custom::parse(custom, stdout, stderr, succeeded) {
            Parsed::Reply { session, message } => Ok(Reply { session, message }),
            Parsed::Limited(error) => Err(ParseFailure::Limited(error)),
            Parsed::Failed(error) => Err(ParseFailure::Reported(error)),
            Parsed::NoResult(error) => Err(ParseFailure::NoResult(error)),
        },
        Harness::Claude => {
            // stream-json, read for its final `result` event, which carries what
            // `--output-format json` would have printed.
            let v = events(stdout)
                .filter(|v| v["type"] == "result")
                .last()
                .ok_or_else(|| ParseFailure::NoResult("Claude Code didn't print a result".to_string()))?;
            let session = v["session_id"].as_str().map(String::from);
            let result = v["result"].as_str().unwrap_or_default().to_string();
            let subtype = v["subtype"].as_str().unwrap_or("no result");
            if v["is_error"].as_bool() == Some(true) || subtype != "success" {
                let error = if result.is_empty() {
                    format!("Claude Code ended with {subtype}")
                } else {
                    result
                };
                return Err(if v["api_error"] == "rate_limit" {
                    ParseFailure::Limited(error)
                } else {
                    ParseFailure::Reported(error)
                });
            }
            Ok(Reply {
                session,
                message: result,
            })
        }
        Harness::Codex => {
            let mut session = None;
            let mut completed = false;
            let mut failure = None;
            let mut last_agent_message = None;
            for v in stdout
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            {
                match v["type"].as_str() {
                    Some("thread.started") => session = v["thread_id"].as_str().map(String::from),
                    Some("turn.completed") => completed = true,
                    Some("turn.failed") => {
                        failure = Some(v["error"]["message"].as_str().unwrap_or("the turn failed").to_string())
                    }
                    Some("error") => failure = v["message"].as_str().map(String::from),
                    // Item-level errors (a plugin's hook config failing to parse,
                    // say) are warnings; the turn carries on.
                    Some("item.completed") if v["item"]["type"] == "agent_message" => {
                        last_agent_message = v["item"]["text"].as_str().map(String::from)
                    }
                    _ => {}
                }
            }
            if !completed {
                return Err(match failure {
                    // Codex's JSON events carry only the message, not the error's kind.
                    Some(failure)
                        if failure.contains("hit your usage limit") || failure.contains("429 Too Many Requests") =>
                    {
                        ParseFailure::Limited(failure)
                    }
                    Some(failure) => ParseFailure::Reported(failure),
                    None => ParseFailure::NoResult("Codex stopped before finishing the turn".to_string()),
                });
            }
            let message = last_message
                .filter(|m| !m.trim().is_empty())
                .map(String::from)
                .or(last_agent_message)
                .unwrap_or_default();
            Ok(Reply {
                session,
                message: message.trim_end().to_string(),
            })
        }
        Harness::Agy => {
            let v: Value = serde_json::from_str(stdout.trim())
                .map_err(|_| ParseFailure::NoResult("Antigravity didn't print a JSON result".to_string()))?;
            let session = v["conversation_id"].as_str().map(String::from);
            let status = v["status"].as_str().unwrap_or("no status");
            if status != "SUCCESS" {
                // agy's error JSON is only a message ("Your AI credits balance is
                // too low to continue."), so the AGY_ERROR line on stderr carries
                // the status; a transport error names it in the message instead.
                let error_text = v["error"].as_str().unwrap_or_default();
                let limited = agy_error(stderr).is_some_and(|e| e["status"] == "RESOURCE_EXHAUSTED")
                    || AGY_LIMIT_SIGNS.iter().any(|sign| error_text.contains(sign));
                return Err(match v["error"].as_str() {
                    Some(error) if limited => ParseFailure::Limited(error.to_string()),
                    Some(error) => ParseFailure::Reported(error.to_string()),
                    None => ParseFailure::NoResult(format!("Antigravity ended with {status}")),
                });
            }
            let message = v["response"].as_str().unwrap_or_default().trim_end().to_string();
            Ok(Reply { session, message })
        }
    }
}

/// The harness's latest word on its account's usage. Only Claude Code reports
/// it with every run, in its stream's `rate_limit_event`.
/// The session the harness reported, whether or not the run succeeded, so a
/// failed or limited run's conversation can still be found.
/// How agy's error message says a usage limit was hit when no AGY_ERROR line
/// came with it.
const AGY_LIMIT_SIGNS: [&str; 3] = [
    "RESOURCE_EXHAUSTED",
    "Resource has been exhausted",
    "exhausted your quota",
];

pub fn session(harness: &Harness, stdout: &str) -> Option<String> {
    match harness {
        Harness::Custom(custom) => custom::session(custom, stdout),
        Harness::Claude => events(stdout).find_map(|v| v["session_id"].as_str().map(String::from)),
        Harness::Codex => events(stdout)
            .find(|v| v["type"] == "thread.started")
            .and_then(|v| v["thread_id"].as_str().map(String::from)),
        Harness::Agy => serde_json::from_str::<Value>(stdout.trim())
            .ok()
            .and_then(|v| v["conversation_id"].as_str().map(String::from)),
    }
}

pub fn usage(harness: &Harness, stdout: &str) -> Option<Usage> {
    if *harness != Harness::Claude {
        return None;
    }
    let info = events(stdout)
        .filter(|v| v["type"] == "rate_limit_event")
        .last()?
        .get("rate_limit_info")?
        .clone();
    let window = info["rateLimitType"].as_str().map(String::from);
    let utilization = window
        .as_deref()
        .and_then(|w| info["unifiedWindows"][w]["utilization"].as_f64());
    Some(Usage {
        at: 0,
        status: info["status"].as_str()?.to_string(),
        window,
        utilization,
        resets_at: info["resetsAt"].as_u64(),
    })
}

fn events(stdout: &str) -> impl Iterator<Item = Value> + '_ {
    stdout.lines().filter_map(|line| serde_json::from_str(line).ok())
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

/// Expands `$NAME` and `${NAME}` from `var`. A lone `$` is kept as is.
pub fn expand(value: &str, var: &dyn Fn(&str) -> Option<String>) -> Result<String, UnsetVar> {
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
        out.push_str(&var(name).ok_or_else(|| UnsetVar(name.to_string()))?);
        rest = tail;
    }
    out.push_str(rest);
    Ok(out)
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// The parts of a request a route gives.
    struct Route {
        harness: Harness,
        model: String,
        env: BTreeMap<String, String>,
        args: Vec<String>,
    }

    fn route(harness: Harness, model: &str) -> Route {
        Route {
            harness,
            model: model.into(),
            env: BTreeMap::new(),
            args: Vec::new(),
        }
    }

    fn base_request(route: &Route) -> Request<'_> {
        Request {
            harness: &route.harness,
            model: &route.model,
            env: &route.env,
            args: &route.args,
            effort: Some(Effort::High),
            access: Access::ReadOnly,
            cwd: Path::new("/repo"),
            resume: None,
            task: "do it",
            last_message_file: Path::new("/runs/r/last-message.txt"),
            worktree: None,
        }
    }

    fn invocation(route: &Route, access: Access, resume: Option<&str>) -> Invocation {
        let req = Request {
            access,
            resume,
            ..base_request(route)
        };
        build(&req, &|_| None).unwrap()
    }

    fn has_pair(args: &[String], flag: &str, value: &str) -> bool {
        args.windows(2).any(|w| w[0] == flag && w[1] == value)
    }

    #[test]
    fn codex_read_only_runs_in_the_read_only_sandbox() {
        let inv = invocation(&route(Harness::Codex, "example-model"), Access::ReadOnly, None);
        assert!(has_pair(&inv.args, "-s", "read-only"));
        assert!(!inv.args.iter().any(|a| a.contains("bypass")));
        assert!(has_pair(&inv.args, "-c", "model_reasoning_effort=high"));
        assert!(inv.stdin.starts_with(READ_ONLY_NOTE));
    }

    #[test]
    fn codex_write_bypasses_the_sandbox_and_sends_the_task_unchanged() {
        let inv = invocation(&route(Harness::Codex, "example-model"), Access::Write, None);
        assert!(
            inv.args
                .contains(&"--dangerously-bypass-approvals-and-sandbox".to_string())
        );
        assert!(!inv.args.contains(&"-s".to_string()));
        assert_eq!(inv.stdin, "do it");
    }

    #[test]
    fn codex_resume_comes_after_exec_flags_and_before_the_stdin_prompt() {
        let inv = invocation(&route(Harness::Codex, "example-model"), Access::Write, Some("thread-1"));
        let n = inv.args.len();
        assert_eq!(&inv.args[n - 3..], ["resume", "thread-1", "-"]);
        let resume_at = n - 3;
        for flag in ["-m", "-C", "-o", "--json", "--dangerously-bypass-approvals-and-sandbox"] {
            let at = inv.args.iter().position(|a| a == flag).unwrap();
            assert!(at < resume_at, "{flag} must precede resume");
        }
    }

    #[test]
    fn claude_read_only_removes_the_edit_tools_alongside_agent_args() {
        let mut a = route(Harness::Claude, "example-model");
        a.args = vec!["--disallowedTools".into(), "WebSearch".into()];
        let inv = invocation(&a, Access::ReadOnly, Some("s-1"));
        assert!(has_pair(&inv.args, "--disallowedTools", CLAUDE_EDIT_TOOLS));
        assert!(has_pair(&inv.args, "--disallowedTools", "WebSearch"));
        assert!(has_pair(&inv.args, "--resume", "s-1"));
        assert!(inv.stdin.ends_with("do it"));
    }

    #[test]
    fn claude_write_keeps_the_edit_tools() {
        let inv = invocation(&route(Harness::Claude, "example-model"), Access::Write, None);
        assert!(!inv.args.contains(&"--disallowedTools".to_string()));
    }

    #[test]
    fn agy_takes_the_prompt_in_the_print_flag_and_denies_writes_when_read_only() {
        let inv = invocation(&route(Harness::Agy, "example-model"), Access::ReadOnly, Some("c-1"));
        assert_eq!(inv.args[0], format!("--print={READ_ONLY_NOTE}do it"));
        assert!(has_pair(&inv.args, "--settings", AGY_READ_ONLY_SETTINGS));
        assert!(has_pair(&inv.args, "--conversation", "c-1"));
        assert!(has_pair(&inv.args, "--effort", "high"));
        assert!(inv.stdin.is_empty());

        let write = invocation(&route(Harness::Agy, "example-model"), Access::Write, None);
        assert!(!write.args.contains(&"--settings".to_string()));
    }

    #[test]
    fn agent_model_env_and_args_expand_variables() {
        let mut a = route(Harness::Claude, "$LAB_MODEL");
        a.env.insert("ANTHROPIC_BASE_URL".into(), "${LAB_SERVER}/v1".into());
        let req = Request {
            effort: None,
            access: Access::Write,
            ..base_request(&a)
        };
        let vars = |name: &str| match name {
            "LAB_MODEL" => Some("local".to_string()),
            "LAB_SERVER" => Some("http://box:8787".to_string()),
            _ => None,
        };
        let inv = build(&req, &vars).unwrap();
        assert!(has_pair(&inv.args, "--model", "local"));
        assert_eq!(
            inv.env,
            vec![("ANTHROPIC_BASE_URL".to_string(), "http://box:8787/v1".to_string())]
        );

        assert_eq!(build(&req, &|_| None), Err(UnsetVar("LAB_MODEL".into())));
    }

    #[test]
    fn expand_keeps_a_lone_dollar() {
        assert_eq!(expand("cost $ 5 ${", &|_| None).unwrap(), "cost $ 5 ${");
    }

    #[test]
    fn parses_claude_success_and_error() {
        let ok = include_str!("../tests/fixtures/claude/reply.stdout");
        assert_eq!(
            parse(&Harness::Claude, ok, "", None, true),
            Ok(Reply {
                session: Some("claude-session".into()),
                message: "claude reply".into()
            })
        );
        let err = include_str!("../tests/fixtures/claude/error.stdout");
        assert_eq!(
            parse(&Harness::Claude, err, "", None, true),
            Err(ParseFailure::Reported("Claude Code ended with error_max_turns".into()))
        );
    }

    #[test]
    fn parses_codex_and_ignores_item_errors() {
        let out = include_str!("../tests/fixtures/codex/reply.stdout");
        assert_eq!(
            parse(&Harness::Codex, out, "", Some("from file\n"), true),
            Ok(Reply {
                session: Some("codex-thread".into()),
                message: "from file".into()
            })
        );
        assert_eq!(
            parse(&Harness::Codex, out, "", None, true).unwrap().message,
            "from stream"
        );
    }

    #[test]
    fn codex_without_a_completed_turn_is_a_failure() {
        let out = include_str!("../tests/fixtures/codex/error.stdout");
        assert_eq!(
            parse(&Harness::Codex, out, "", None, true),
            Err(ParseFailure::Reported("model not found".into()))
        );
    }

    #[test]
    fn parses_agy_success_and_error() {
        let ok = include_str!("../tests/fixtures/agy/reply.stdout");
        assert_eq!(
            parse(&Harness::Agy, ok, "", None, true),
            Ok(Reply {
                session: Some("agy-conversation".into()),
                message: "agy reply".into()
            })
        );
        let err = include_str!("../tests/fixtures/agy/error.stdout");
        assert_eq!(
            parse(&Harness::Agy, err, "", None, true),
            Err(ParseFailure::Reported("model not available".into()))
        );
    }

    #[test]
    fn without_an_effort_no_harness_gets_an_effort_flag() {
        for harness in [Harness::Claude, Harness::Codex, Harness::Agy] {
            let a = route(harness.clone(), "m");
            let req = Request {
                model: "override-model",
                effort: None,
                access: Access::Write,
                ..base_request(&a)
            };
            let inv = build(&req, &|_| None).unwrap();
            assert!(
                !inv.args
                    .iter()
                    .any(|arg| arg == "--effort" || arg.starts_with("model_reasoning_effort")),
                "{harness}: {:?}",
                inv.args
            );
            let flag = if harness == Harness::Codex { "-m" } else { "--model" };
            assert!(has_pair(&inv.args, flag, "override-model"), "{harness}: {:?}", inv.args);
        }
    }
    /// The messages are the ones each CLI printed when it hit a real limit.
    #[test]
    fn usage_limits_are_told_apart_from_other_failures() {
        let claude = include_str!("../tests/fixtures/claude/limited.stdout");
        assert_eq!(
            parse(&Harness::Claude, claude, "", None, true),
            Err(ParseFailure::Limited(
                "You've hit your session limit · resets 1am (America/New_York)".into()
            ))
        );

        let codex = include_str!("../tests/fixtures/codex/limited.stdout");
        let codex_limit = "You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at Nov 14th, 2030 7:50 AM.";
        assert_eq!(
            parse(&Harness::Codex, codex, "", None, true),
            Err(ParseFailure::Limited(codex_limit.into()))
        );

        let agy = include_str!("../tests/fixtures/agy/limited.stdout");
        let agy_stderr = include_str!("../tests/fixtures/agy/limited.stderr");
        assert_eq!(
            parse(&Harness::Agy, agy, agy_stderr, None, true),
            Err(ParseFailure::Limited(
                "Your AI credits balance is too low to continue.".into()
            ))
        );
        assert_eq!(
            parse(
                &Harness::Agy,
                agy,
                "error: Your AI credits balance is too low to continue.\n",
                None,
                true
            ),
            Err(ParseFailure::Reported(
                "Your AI credits balance is too low to continue.".into()
            ))
        );
    }
}
