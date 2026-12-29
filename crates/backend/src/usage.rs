//! Reads an account's quotas from its harness without spending a run:
//! Claude Code's `/usage`, `agy usage` and the Codex app server's rate
//! limits. They count every session on the account, not just brigade's.

use crate::invocation::claude_reset;
use crate::json;
use crate::process::{Ended, run_until};
use crate::settings::Settings;
use crate::time::utc_epoch;
use brigade_domain::harness::{BuiltIn, Harness};
use brigade_domain::limits::{Covers, Quota, Window};
use brigade_domain::names::AccountName;
use brigade_domain::roster::{Account, Roster};
use brigade_domain::vars::{Env, NeededBy, Resolved, UnsetVar};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::process::Command;
use std::time::Duration;
use std::{fmt, io};

const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Who a read asks, by the program it runs for it.
#[derive(Clone, Debug, PartialEq)]
pub enum Asked {
    /// A harness, for its account's usage.
    Harness(&'static str),
    /// The model server at this URL, for the models it lists.
    ModelServer(String),
}

impl fmt::Display for Asked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Asked::Harness(program) => write!(f, "`{program}`"),
            Asked::ModelServer(url) => write!(f, "`curl {url}`"),
        }
    }
}

/// Why an account's quotas or a server's models couldn't be read.
#[derive(Debug)]
pub enum ReadError {
    /// The read was never tried.
    Unset(UnsetVar),
    NotStarted {
        asked: Asked,
        error: io::Error,
    },
    TimedOut {
        asked: Asked,
        after: Duration,
    },
    /// The program exited without what it was asked for.
    Failed {
        asked: Asked,
        stderr: String,
    },
    /// Claude Code printed no usage windows, as it does for a login with no
    /// subscription, or none at all.
    NoWindows,
    AgyNotJson,
    NoAgyGroups,
    /// This one of agy's model groups doesn't say which models it covers.
    UnnamedAgyModels {
        group: String,
    },
    /// The Codex app server exited without a reply, and without saying why.
    NoCodexReply,
    /// The Codex app server replied with this error.
    CodexRefused(Value),
    NoCodexLimits,
    ModelsNotJson {
        url: String,
    },
    NoModels {
        url: String,
    },
    /// Its caller said to stop.
    Stopped {
        asked: Asked,
    },
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Unset(unset) => unset.fmt(f),
            ReadError::NotStarted { asked, error } => write!(f, "can't run {asked}: {error}"),
            ReadError::TimedOut { asked, after } => {
                let what = match asked {
                    Asked::Harness(_) => "report usage",
                    Asked::ModelServer(_) => "list models",
                };
                write!(f, "{asked} didn't {what} within {}s", after.as_secs())
            }
            ReadError::Failed { asked, stderr } => {
                let said = stderr.lines().rev().map(str::trim).find(|line| !line.is_empty());
                write!(f, "{asked} failed: {}", said.unwrap_or("no output"))
            }
            ReadError::NoWindows => f.write_str(
                "Claude Code's /usage reported no usage windows; is the account logged in to a subscription?",
            ),
            ReadError::AgyNotJson => f.write_str("agy didn't print its usage as JSON"),
            ReadError::NoAgyGroups => f.write_str("agy's usage has no model groups"),
            ReadError::UnnamedAgyModels { group } => {
                write!(f, "agy's usage doesn't say which models its group `{group}` covers")
            }
            ReadError::NoCodexReply => f.write_str("the Codex app server didn't report rate limits"),
            ReadError::CodexRefused(error) => write!(f, "the Codex app server said: {error}"),
            ReadError::NoCodexLimits => f.write_str("the Codex app server's reply has no rate limits"),
            ReadError::ModelsNotJson { url } => write!(f, "{url} didn't list models as JSON"),
            ReadError::NoModels { url } => write!(f, "{url} listed no models"),
            ReadError::Stopped { asked } => write!(f, "{asked} was stopped before it answered"),
        }
    }
}

/// The harness an account's quotas can be read from: its own, when that's a
/// built-in one. A custom harness has no way to report usage.
fn readable(account: &Account) -> Option<BuiltIn> {
    match account.harness {
        Some(Harness::BuiltIn(harness)) => Some(harness),
        Some(Harness::Custom(_)) | None => None,
    }
}

/// The account's quotas as its harness reports them now, or None for an
/// account whose harness reports none. The models they cover are named as the
/// roster's runs on the account name them, where one is the same model. Reset
/// times are read in the machine's zone. The harness is stopped once `stopped`
/// says so.
pub(crate) fn read(
    settings: &Settings,
    roster: &Roster,
    account: &Account,
    now: u64,
    stopped: &dyn Fn() -> bool,
) -> Option<Result<Vec<Quota>, ReadError>> {
    let harness = readable(account)?;
    let own_zone = settings
        .own_zone()
        .map(|(name, zone)| (name.to_string(), zone.to_string()));
    let quotas = account
        .resolve(&settings.env)
        .map_err(ReadError::Unset)
        .and_then(|Resolved { env, args, .. }| {
            let env = own_zone.into_iter().chain(env).collect();
            harness_quotas(harness, env, args, settings.local_zone.as_deref(), now, stopped)
        });
    let model_ids = roster.model_ids(account, &settings.env);
    Some(quotas.map(|quotas| {
        quotas
            .into_iter()
            .map(|quota| quota.naming_models_by(&model_ids))
            .collect()
    }))
}

fn harness_quotas(
    harness: BuiltIn,
    env: Vec<(String, String)>,
    args: Vec<String>,
    local_zone: Option<&str>,
    now: u64,
    stopped: &dyn Fn() -> bool,
) -> Result<Vec<Quota>, ReadError> {
    let program = harness.name();
    let asked = Asked::Harness(program);
    match harness {
        BuiltIn::Claude => {
            let mut command = Command::new(program);
            command.args(["-p", "/usage"]).args(&args).envs(env);
            let quotas = claude_quotas(&output(&mut command, asked, READ_TIMEOUT, stopped)?, local_zone, now);
            if quotas.is_empty() {
                return Err(ReadError::NoWindows);
            }
            Ok(quotas)
        }
        BuiltIn::Agy => {
            let read = |how: &[&str]| {
                output(
                    Command::new(program).args(how).args(&args).envs(env.clone()),
                    asked.clone(),
                    READ_TIMEOUT,
                    stopped,
                )
            };
            let out = match read(&["usage", "--output-format", "json"]) {
                // agy before 1.5.22 has no usage subcommand, only the /usage
                // command in print mode, which prints the same.
                Err(ReadError::Failed { stderr, .. }) if stderr.contains("unexpected argument \"usage\"") => {
                    read(&["--print=/usage", "--output-format", "json"])
                }
                out => out,
            }?;
            agy_quotas(&out)
        }
        BuiltIn::Codex => {
            let mut server = Command::new(program);
            server.arg("app-server").args(&args).envs(env);
            codex_quotas(&codex_rate_limits(&mut server, READ_TIMEOUT, stopped)?)
        }
    }
}

/// The models an OpenAI-compatible server lists at `url` (`/v1/models`), which
/// for a local server is what it has loaded.
pub(crate) fn served_models(
    account: &AccountName,
    url: &str,
    env: &Env,
    stopped: &dyn Fn() -> bool,
) -> Result<Vec<String>, ReadError> {
    let url = NeededBy::ModelsUrl(account.clone())
        .expand(url, env)
        .map_err(ReadError::Unset)?;
    listed_models(url, stopped)
}

fn listed_models(url: String, stopped: &dyn Fn() -> bool) -> Result<Vec<String>, ReadError> {
    let out = output(
        Command::new("curl").args(["--silent", "--show-error", "--fail", "--max-time", "10", &url]),
        Asked::ModelServer(url.clone()),
        READ_TIMEOUT,
        stopped,
    )?;
    let Ok(v) = serde_json::from_str::<Value>(out.trim()) else {
        return Err(ReadError::ModelsNotJson { url });
    };
    let ids: Vec<String> = json::at(&v, &["data"])
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str().map(String::from))
        .collect();
    if ids.is_empty() {
        return Err(ReadError::NoModels { url });
    }
    Ok(ids)
}

/// What `command` printed by the time it exited. One that failed may still
/// have printed what it was asked for.
fn output(
    command: &mut Command,
    asked: Asked,
    timeout: Duration,
    stopped: &dyn Fn() -> bool,
) -> Result<String, ReadError> {
    match run_until(command, None, |_| None::<Infallible>, timeout, stopped) {
        Ok(Ended::Answered(never)) => match never {},
        Ok(Ended::Exited {
            success,
            stdout,
            stderr,
        }) => match success || !stdout.trim().is_empty() {
            true => Ok(stdout),
            false => Err(ReadError::Failed { asked, stderr }),
        },
        Ok(Ended::TimedOut) => Err(ReadError::TimedOut { asked, after: timeout }),
        Ok(Ended::Stopped) => Err(ReadError::Stopped { asked }),
        Err(error) => Err(ReadError::NotStarted { asked, error }),
    }
}

/// Claude Code's `/usage` text: "Current week (all models): 37% used · resets
/// Dec 2, 2am (America/New_York)". A window named after a model covers that
/// model alone.
fn claude_quotas(text: &str, local_zone: Option<&str>, now: u64) -> Vec<Quota> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let (name, rest) = line.split_once(": ")?;
            if !name.starts_with("Current ") {
                return None;
            }
            let (used, resets) = rest.split_once("% used")?;
            let used: f64 = used.trim().parse().ok()?;
            let resets_at = resets
                .split_once("resets ")
                .and_then(|(_, when)| claude_reset(when, now, local_zone));
            let covers = name
                .split_once('(')
                .map(|(_, model)| model.trim_end_matches(')').to_lowercase())
                .filter(|model| model != "all models")
                .map_or(Covers::All, |model| Covers::Models(vec![model]));
            Some(Quota {
                // The name says how long the window is.
                name: name.to_string(),
                window: Window::Unnamed,
                used: used / 100.0,
                resets_at,
                covers,
            })
        })
        .collect()
}

/// agy's `/usage` JSON: model groups, each with weekly and five-hour buckets.
fn agy_quotas(text: &str) -> Result<Vec<Quota>, ReadError> {
    let v: Value = serde_json::from_str(text.trim()).map_err(|_| ReadError::AgyNotJson)?;
    let groups = json::at(&v, &["command", "data", "groups"])
        .as_array()
        .ok_or(ReadError::NoAgyGroups)?;
    let mut quotas = Vec::new();
    for group in groups {
        let name = group["name"].as_str().unwrap_or("models");
        let models: Vec<String> = group["description"]
            .as_str()
            .and_then(|d| d.split_once(": "))
            .map(|(_, list)| {
                list.split(", ")
                    .filter(|m| !m.contains('('))
                    .map(|m| m.trim().to_lowercase().replace(' ', "-"))
                    .filter(|m| !m.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if models.is_empty() {
            return Err(ReadError::UnnamedAgyModels {
                group: name.to_string(),
            });
        }
        for bucket in group["buckets"].as_array().into_iter().flatten() {
            if bucket["disabled"].as_bool() == Some(true) {
                continue;
            }
            let Some(remaining) = bucket["remaining_fraction"].as_f64() else {
                continue;
            };
            quotas.push(Quota {
                name: name.to_string(),
                window: bucket["window"]
                    .as_str()
                    .map_or(Window::Unnamed, |window| Window::Named(window.to_string())),
                used: 1.0 - remaining,
                // A window with no reset comes with the epoch itself.
                resets_at: bucket["reset_time"].as_str().and_then(utc_epoch).filter(|&at| at > 0),
                covers: Covers::Models(models.clone()),
            });
        }
    }
    Ok(quotas)
}

/// Asks the Codex app server `server` starts for the account's rate limits.
fn codex_rate_limits(server: &mut Command, timeout: Duration, stopped: &dyn Fn() -> bool) -> Result<Value, ReadError> {
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"clientInfo": {"name": "brigade", "version": env!("CARGO_PKG_VERSION")}}}),
        json!({"jsonrpc": "2.0", "method": "initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "account/rateLimits/read"}),
    ];
    let input = requests.iter().map(|request| format!("{request}\n")).collect();
    let reply = |line: &str| {
        serde_json::from_str::<Value>(line)
            .ok()
            .filter(|reply| json::at(reply, &["id"]) == 2)
    };
    let asked = Asked::Harness(BuiltIn::Codex.name());
    match run_until(server, Some(input), reply, timeout, stopped) {
        Ok(Ended::Answered(reply)) => match reply.get("result") {
            Some(result) => Ok(result.clone()),
            None => Err(ReadError::CodexRefused(json::at(&reply, &["error"]).clone())),
        },
        Ok(Ended::Exited { stderr, .. }) => Err(match stderr.trim().is_empty() {
            true => ReadError::NoCodexReply,
            false => ReadError::Failed { asked, stderr },
        }),
        Ok(Ended::TimedOut) => Err(ReadError::TimedOut { asked, after: timeout }),
        Ok(Ended::Stopped) => Err(ReadError::Stopped { asked }),
        Err(error) => Err(ReadError::NotStarted { asked, error }),
    }
}

/// The app server's limits: a five-hour and a weekly window per limit, for
/// every model unless the limit names one. When the backend refuses ordinary
/// usage, such as once a workspace's credits run out, the account is used up
/// whatever the windows say. Codex gives no time that ends, and tells clients
/// not to read one from the windows, so it holds runs for a backoff.
fn codex_quotas(result: &Value) -> Result<Vec<Quota>, ReadError> {
    let limits = result["rateLimitsByLimitId"]
        .as_object()
        .ok_or(ReadError::NoCodexLimits)?;
    let mut quotas = Vec::new();
    if result["ordinaryUsageAllowed"] == false {
        let reason = limits.values().find_map(|limit| limit["rateLimitReachedType"].as_str());
        quotas.push(Quota {
            name: match reason {
                Some(reason) => format!("ordinary usage ({})", reason.replace('_', " ")),
                None => "ordinary usage".to_string(),
            },
            window: Window::Unnamed,
            used: 1.0,
            resets_at: None,
            covers: Covers::All,
        });
    }
    for (id, limit) in limits {
        let covers = limit["normalModelSlug"]
            .as_str()
            .map_or(Covers::All, |slug| Covers::Models(vec![slug.to_string()]));
        for key in ["primary", "secondary"] {
            let window = &limit[key];
            let Some(used) = window["usedPercent"].as_f64() else {
                continue;
            };
            quotas.push(Quota {
                name: id.clone(),
                window: match window["windowDurationMins"].as_u64() {
                    Some(mins) => Window::Minutes(mins),
                    None => Window::Named(key.to_string()),
                },
                used: used / 100.0,
                resets_at: window["resetsAt"].as_u64(),
                covers: covers.clone(),
            });
        }
    }
    Ok(quotas)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::is_alive;
    use crate::time::{local_epoch, local_time};
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Instant;

    fn models(names: &[&str]) -> Covers {
        Covers::Models(names.iter().map(|name| name.to_string()).collect())
    }

    /// Whether the process whose pid is in `file` is gone, waiting a little
    /// for its new parent to reap it.
    fn gone(file: &std::path::Path) -> bool {
        let pid: i32 = fs::read_to_string(file).unwrap().trim().parse().unwrap();
        let started = Instant::now();
        while is_alive(pid) {
            if started.elapsed() > Duration::from_secs(5) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    #[test]
    fn reads_claudes_usage_text() {
        let text = include_str!("../../../tests/fixtures/claude/usage.stdout");
        let now = local_epoch(2026, 10, 27, 22, 0).unwrap();
        let quotas = claude_quotas(text, None, now);
        assert_eq!(quotas.len(), 2);
        assert_eq!(
            (quotas[0].name.as_str(), &quotas[0].window),
            ("Current week (all models)", &Window::Unnamed)
        );
        assert_eq!(quotas[0].covers, Covers::All);
        assert!((quotas[0].used - 0.37).abs() < 1e-9);
        assert_eq!(
            local_time(quotas[0].resets_at.unwrap()).get(..16),
            Some("2026-12-02 02:00")
        );
        assert_eq!(quotas[1].covers, models(&["fable"]));
    }

    #[test]
    fn reads_agys_usage_groups() {
        let text = include_str!("../../../tests/fixtures/agy/usage.stdout");
        let quotas = agy_quotas(text).unwrap();
        assert_eq!(quotas.len(), 2, "the disabled bucket is left out");
        assert_eq!(
            (quotas[0].name.as_str(), &quotas[0].window),
            ("Gemini Models", &Window::Named("weekly".into()))
        );
        assert!((quotas[0].used - 0.42).abs() < 1e-9, "0.58 remaining");
        assert_eq!(quotas[0].resets_at, Some(1_900_000_000));
        assert_eq!(
            quotas[0].covers,
            models(&["gemini-neon", "gemini-helium", "gemini-carbon"])
        );
        assert_eq!(quotas[1].covers, models(&["claude-opus-5.5"]));
    }

    #[test]
    fn a_sliver_of_agy_quota_left_isnt_read_as_used_up() {
        let text = include_str!("../../../tests/fixtures/agy/usage.stdout").replacen(
            r#""remaining_fraction":0.58,"#,
            r#""remaining_fraction":0.00004,"#,
            1,
        );
        let quotas = agy_quotas(&text).unwrap();
        assert!(quotas[0].used < 1.0, "{}", quotas[0].used);
        assert!((quotas[1].used - 0.07).abs() < 1e-9, "0.93 remaining");
    }

    #[test]
    fn a_usage_read_that_times_out_stops_the_harnesss_whole_group() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child");
        let mut harness = Command::new("sh");
        harness.args(["-c", r#"sleep 30 & echo $! > "$0"; wait"#]).arg(&child);
        let read = output(&mut harness, Asked::Harness("sh"), Duration::from_secs(1), &|| false);
        assert_eq!(read.unwrap_err().to_string(), "`sh` didn't report usage within 1s");
        assert!(gone(&child), "the harness's child is still running");
    }

    #[test]
    fn a_usage_read_is_over_when_the_harness_exits_and_leaves_nothing_running() {
        let timeout = Duration::from_secs(5);
        // The first child keeps the harness's stdout open; the second doesn't.
        for left in ["sleep 30", "sleep 30 > /dev/null 2>&1"] {
            let dir = tempfile::tempdir().unwrap();
            let child = dir.path().join("child");
            let mut harness = Command::new("sh");
            harness
                .args(["-c", &format!(r#"echo usage; {left} & echo $! > "$0""#)])
                .arg(&child);
            let started = Instant::now();
            let read = output(&mut harness, Asked::Harness("sh"), timeout, &|| false);
            assert_eq!(read.unwrap(), "usage\n", "{left}");
            assert!(
                started.elapsed() < timeout,
                "{left}: the read waited for the harness's child"
            );
            assert!(gone(&child), "{left}: the harness's child is still running");
        }
    }

    #[test]
    fn a_codex_server_that_gives_no_rate_limits_says_why() {
        for (server, timeout, why) in [
            (
                "echo starting >&2; echo 'not logged in' >&2; exit 1",
                READ_TIMEOUT,
                "`codex` failed: not logged in",
            ),
            ("exit 1", READ_TIMEOUT, "the Codex app server didn't report rate limits"),
            (
                "exec sleep 30",
                Duration::from_secs(1),
                "`codex` didn't report usage within 1s",
            ),
            (
                r#"echo '{"id":2,"error":{"message":"signed out"}}'; exec sleep 30"#,
                READ_TIMEOUT,
                r#"the Codex app server said: {"message":"signed out"}"#,
            ),
        ] {
            let read = codex_rate_limits(Command::new("sh").args(["-c", server]), timeout, &|| false);
            assert_eq!(read.unwrap_err().to_string(), why, "{server}");
        }
    }

    #[test]
    fn an_agy_group_with_no_models_to_read_is_an_error() {
        let text = include_str!("../../../tests/fixtures/agy/usage.stdout");
        let listed = "Models within this group: Claude Opus 5.5";
        for unreadable in [
            "",
            "Models within this group: ",
            "Models within this group - Claude Opus 5.5",
        ] {
            let read = agy_quotas(&text.replace(listed, unreadable));
            assert_eq!(
                read.unwrap_err().to_string(),
                "agy's usage doesn't say which models its group `Claude and GPT models` covers",
                "{unreadable}"
            );
        }
    }

    #[test]
    fn reading_codexs_rate_limits_stops_everything_the_app_server_started() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child");
        let mut server = Command::new("sh");
        server
            .args([
                "-c",
                r#"sleep 30 & echo $! > "$0"; head -n 3 > /dev/null; echo '{"id":2,"result":{}}'; wait"#,
            ])
            .arg(&child);
        assert_eq!(
            codex_rate_limits(&mut server, READ_TIMEOUT, &|| false).unwrap(),
            json!({})
        );
        assert!(gone(&child), "the app server's child is still running");
    }

    #[test]
    fn a_models_url_that_answers_with_an_error_status_says_so() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/models", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert_ne!(stream.read(&mut [0; 4096]).unwrap(), 0);
            stream
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found")
                .unwrap();
        });
        let read = listed_models(url.clone(), &|| false).unwrap_err().to_string();
        assert!(
            read.starts_with(&format!("`curl {url}` failed: ")) && read.contains("404"),
            "{read}"
        );
    }

    #[test]
    fn codex_windows_are_stored_in_minutes() {
        let text = include_str!("../../../tests/fixtures/codex/usage.stdout");
        let reply: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        let quotas = codex_quotas(&reply["result"]).unwrap();
        let windows: Vec<(&str, &Window)> = quotas.iter().map(|q| (q.name.as_str(), &q.window)).collect();
        assert_eq!(
            windows,
            [("codex", &Window::Minutes(300)), ("codex", &Window::Minutes(10_080))]
        );
        assert_eq!((quotas[0].used, quotas[0].resets_at), (1.0, Some(1_900_000_000)));
        assert_eq!(quotas[1].covers, Covers::All);
    }

    #[test]
    fn codex_refusing_ordinary_usage_uses_up_the_account_whatever_its_windows_say() {
        let text = include_str!("../../../tests/fixtures/codex/blocked-usage.stdout");
        let reply: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        let quotas = codex_quotas(&reply["result"]).unwrap();
        let blocked = &quotas[0];
        assert_eq!(blocked.name, "ordinary usage (workspace owner credits depleted)");
        assert_eq!(
            (blocked.used, blocked.resets_at, &blocked.covers),
            (1.0, None, &Covers::All)
        );
        assert!(quotas[1..].iter().all(|q| q.used < 1.0), "every window has room");
    }

    #[test]
    fn codex_allowing_ordinary_usage_or_not_saying_adds_no_quota() {
        for allowed in [json!(true), Value::Null] {
            let result = json!({"ordinaryUsageAllowed": allowed, "rateLimitsByLimitId": {}});
            assert_eq!(codex_quotas(&result).unwrap(), []);
        }
    }

    #[test]
    fn a_usage_read_gives_up_at_its_timeout() {
        let started = Instant::now();
        assert!(
            output(
                Command::new("sleep").arg("60"),
                Asked::Harness("sleep"),
                Duration::from_secs(1),
                &|| false
            )
            .is_err()
        );
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn an_agy_window_that_resets_at_the_epoch_has_no_reset_time() {
        let text = include_str!("../../../tests/fixtures/agy/used-up-usage.stdout");
        let quotas = agy_quotas(&text.replace("2030-03-17T17:46:40Z", "1970-01-01T00:00:00Z")).unwrap();
        assert!(!quotas.is_empty());
        assert!(quotas.iter().all(|quota| quota.resets_at.is_none()), "{quotas:?}");
    }
}
