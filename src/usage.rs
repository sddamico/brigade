//! Reads an account's quotas from its harness without spending a run:
//! Claude Code's `/usage`, `agy usage` and the Codex app server's rate
//! limits. They count every session on the account, not just brigade's.

use crate::accounts::{Covers, Quota, Window};
use crate::harness::{BuiltIn, Harness};
use crate::invocation::claude_reset;
use crate::json;
use crate::process::pid;
use crate::roster::{Account, Roster};
use crate::settings::Settings;
use crate::time::utc_epoch;
use crate::vars::{Env, NeededBy, Resolved, UnsetVar};
use serde_json::{Value, json};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Why an account's quotas or a server's models couldn't be read.
#[derive(Debug)]
pub enum ReadError {
    /// The read was never tried.
    Unset(UnsetVar),
    Failed(String),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Unset(unset) => f.write_str(&unset.message_for(None)),
            ReadError::Failed(error) => f.write_str(error),
        }
    }
}

/// The harness an account's quotas can be read from: its own, when that's a
/// built-in one. A custom harness has no way to report usage.
pub fn readable(account: &Account) -> Option<BuiltIn> {
    match account.harness {
        Some(Harness::BuiltIn(harness)) => Some(harness),
        Some(Harness::Custom(_)) | None => None,
    }
}

/// The account's quotas, as `harness`, the one `readable` gives, reports them
/// now, with the models they cover named as the roster's runs on the account
/// name them, where one is the same model. Reset times are read in the
/// machine's zone.
pub fn read(
    settings: &Settings,
    roster: &Roster,
    account: &Account,
    harness: BuiltIn,
    now: u64,
) -> Result<Vec<Quota>, ReadError> {
    let Resolved { env, args, .. } = account.resolve(&settings.env).map_err(ReadError::Unset)?;
    let quotas = harness_quotas(harness, env, args, settings.local_zone.as_deref(), now).map_err(ReadError::Failed)?;
    let model_ids = roster.model_ids(account, &settings.env);
    Ok(quotas
        .into_iter()
        .map(|quota| quota.naming_models_by(&model_ids))
        .collect())
}

fn harness_quotas(
    harness: BuiltIn,
    env: Vec<(String, String)>,
    args: Vec<String>,
    local_zone: Option<&str>,
    now: u64,
) -> Result<Vec<Quota>, String> {
    let program = harness.name();
    match harness {
        BuiltIn::Claude => {
            let out = output(
                Command::new(program).args(["-p", "/usage"]).args(&args).envs(env),
                &format!("`{program}`"),
                READ_TIMEOUT,
            )?;
            let quotas = claude_quotas(&out, local_zone, now);
            // A login with no subscription, or none at all, prints no windows.
            if quotas.is_empty() {
                return Err(
                    "Claude Code's /usage reported no usage windows; is the account logged in to a subscription?"
                        .into(),
                );
            }
            Ok(quotas)
        }
        BuiltIn::Agy => {
            let read = |how: &[&str]| {
                output(
                    Command::new(program).args(how).args(&args).envs(env.clone()),
                    &format!("`{program}`"),
                    READ_TIMEOUT,
                )
            };
            let out = match read(&["usage", "--output-format", "json"]) {
                // agy before 1.5.22 has no usage subcommand, only the /usage
                // command in print mode, which prints the same.
                Err(Failure::Failed { stderr, .. }) if stderr.contains("unexpected argument \"usage\"") => {
                    read(&["--print=/usage", "--output-format", "json"])
                }
                out => out,
            }?;
            agy_quotas(&out)
        }
        BuiltIn::Codex => codex_quotas(&codex_rate_limits(
            Command::new(program).arg("app-server").args(&args).envs(env),
        )?),
    }
}

/// The models an OpenAI-compatible server lists at `url` (`/v1/models`), which
/// for a local server is what it has loaded.
pub fn served_models(account: &str, url: &str, env: &Env) -> Result<Vec<String>, ReadError> {
    let url = NeededBy::ModelsUrl(account.to_owned())
        .expand(url, env)
        .map_err(ReadError::Unset)?;
    listed_models(&url).map_err(ReadError::Failed)
}

fn listed_models(url: &str) -> Result<Vec<String>, String> {
    let out = output(
        Command::new("curl").args(["--silent", "--show-error", "--fail", "--max-time", "10", url]),
        &format!("`curl {url}`"),
        READ_TIMEOUT,
    )?;
    let v: Value = serde_json::from_str(out.trim()).map_err(|_| format!("{url} didn't list models as JSON"))?;
    let ids: Vec<String> = json::at(&v, &["data"])
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str().map(String::from))
        .collect();
    if ids.is_empty() {
        return Err(format!("{url} listed no models"));
    }
    Ok(ids)
}

/// Runs `command`, which messages call `ran`, and returns what it printed.
/// The read is over when the program exits or `timeout` runs out, and either
/// way everything it started is stopped then: a read leaves nothing running.
fn output(command: &mut Command, ran: &str, timeout: Duration) -> Result<String, Failure> {
    let started = Instant::now();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| Failure::Other(format!("can't run {ran}: {e}")))?;
    #[expect(clippy::expect_used, reason = "it was just spawned with this piped")]
    let stdout = read_to_end(child.stdout.take().expect("stdout is piped"));
    #[expect(clippy::expect_used, reason = "it was just spawned with this piped")]
    let stderr = read_to_end(child.stderr.take().expect("stderr is piped"));
    let exited = loop {
        if has_exited(&child) {
            break true;
        }
        if started.elapsed() >= timeout {
            break false;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let status = stop_group(&mut child);
    let timed_out = || Failure::Other(format!("{ran} didn't report usage within {}s", timeout.as_secs()));
    if !exited {
        return Err(timed_out());
    }
    let left = || timeout.saturating_sub(started.elapsed());
    let (Ok(stdout), Ok(stderr)) = (stdout.recv_timeout(left()), stderr.recv_timeout(left())) else {
        return Err(timed_out());
    };
    if !status.is_some_and(|status| status.success()) && stdout.trim().is_empty() {
        return Err(Failure::Failed {
            ran: ran.to_string(),
            stderr,
        });
    }
    Ok(stdout)
}

/// Why `output` got no usage.
#[derive(Debug, PartialEq)]
enum Failure {
    /// The program exited unsuccessfully without printing anything.
    Failed { ran: String, stderr: String },
    /// It couldn't start, or didn't finish in time.
    Other(String),
}

impl From<Failure> for String {
    fn from(failure: Failure) -> String {
        match failure {
            Failure::Failed { ran, stderr } => {
                let said = stderr
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("no output");
                format!("{ran} failed: {}", said.trim())
            }
            Failure::Other(message) => message,
        }
    }
}

/// Reads `pipe` to its end on a thread of its own, so the read can give up on
/// it at its deadline, and a program that fills one pipe isn't stuck waiting.
fn read_to_end(mut pipe: impl Read + Send + 'static) -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        #[expect(
            clippy::let_underscore_must_use,
            reason = "what was read before the pipe broke is still what the program said"
        )]
        let _ = pipe.read_to_end(&mut bytes);
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a reader past its deadline has stopped listening"
        )]
        let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    rx
}

/// Whether `child` has exited, leaving it unreaped: until `stop_group` reaps
/// it, its pid, and so its process group's id, can't go to another process.
fn has_exited(child: &Child) -> bool {
    // SAFETY: an all-zero siginfo_t is a valid one, and waitid with WNOHANG
    // and WNOWAIT only reads the child's state.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let read = libc::waitid(
            libc::P_PID,
            child.id(),
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        read == 0 && info.si_pid() != 0
    }
}

/// Stops a program started in a process group of its own, and everything it
/// started, which a kill of the program alone would leave running. The
/// program must not have been reaped yet; this reaps it and returns how it
/// exited.
fn stop_group(child: &mut Child) -> Option<ExitStatus> {
    // SAFETY: killpg only sends a signal. The group is the child's own, and
    // its id can't be reused while the child is unreaped.
    unsafe {
        libc::killpg(pid(child.id()), libc::SIGKILL);
    }
    child.wait().ok()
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
fn agy_quotas(text: &str) -> Result<Vec<Quota>, String> {
    let v: Value = serde_json::from_str(text.trim()).map_err(|_| "agy didn't print its usage as JSON".to_string())?;
    let groups = json::at(&v, &["command", "data", "groups"])
        .as_array()
        .ok_or("agy's usage has no model groups")?;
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
                    .collect()
            })
            .unwrap_or_default();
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
                covers: if models.is_empty() {
                    Covers::All
                } else {
                    Covers::Models(models.clone())
                },
            });
        }
    }
    Ok(quotas)
}

/// Asks the Codex app server `server` starts for the account's rate limits.
fn codex_rate_limits(server: &mut Command) -> Result<Value, String> {
    let program = server.get_program().to_string_lossy().into_owned();
    let mut child = server
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("can't run `{program}`: {e}"))?;
    #[expect(clippy::expect_used, reason = "it was just spawned with this piped")]
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"clientInfo": {"name": "brigade", "version": env!("CARGO_PKG_VERSION")}}}),
        json!({"jsonrpc": "2.0", "method": "initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "account/rateLimits/read"}),
    ];
    for request in requests {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a server that has exited doesn't reply, which is what gets reported"
        )]
        let _ = writeln!(stdin, "{request}");
    }
    #[expect(clippy::expect_used, reason = "it was just spawned with this piped")]
    let stdout = child.stdout.take().expect("stdout is piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && json::at(&v, &["id"]) == 2
            {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "a reader past its deadline has stopped listening"
                )]
                let _ = tx.send(v);
                return;
            }
        }
    });
    let reply = rx.recv_timeout(READ_TIMEOUT);
    drop(stdin);
    stop_group(&mut child);
    let reply = reply.map_err(|_| "the Codex app server didn't report rate limits".to_string())?;
    match reply.get("result") {
        Some(result) => Ok(result.clone()),
        None => Err(format!("the Codex app server said: {}", json::at(&reply, &["error"]))),
    }
}

/// The app server's limits: a five-hour and a weekly window per limit, for
/// every model unless the limit names one. When the backend refuses ordinary
/// usage, such as once a workspace's credits run out, the account is used up
/// whatever the windows say. Codex gives no time that ends, and tells clients
/// not to read one from the windows, so it holds runs for a backoff.
fn codex_quotas(result: &Value) -> Result<Vec<Quota>, String> {
    let limits = result["rateLimitsByLimitId"]
        .as_object()
        .ok_or("the Codex app server's reply has no rate limits")?;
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
    use crate::time::{local_epoch_for_tests, local_time};
    use std::fs;
    use std::net::TcpListener;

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
        let text = include_str!("../tests/fixtures/claude/usage.stdout");
        let now = local_epoch_for_tests(2026, 10, 27, 22, 0);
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
        let text = include_str!("../tests/fixtures/agy/usage.stdout");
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
        let text = include_str!("../tests/fixtures/agy/usage.stdout").replacen(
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
        let read = output(&mut harness, "`sh`", Duration::from_secs(1));
        assert_eq!(
            read.map_err(String::from),
            Err("`sh` didn't report usage within 1s".to_string())
        );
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
            let read = output(&mut harness, "`sh`", timeout);
            assert_eq!(read, Ok("usage\n".to_string()), "{left}");
            assert!(
                started.elapsed() < timeout,
                "{left}: the read waited for the harness's child"
            );
            assert!(gone(&child), "{left}: the harness's child is still running");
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
        assert_eq!(codex_rate_limits(&mut server), Ok(json!({})));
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
        let read = listed_models(&url).unwrap_err();
        assert!(
            read.starts_with(&format!("`curl {url}` failed: ")) && read.contains("404"),
            "{read}"
        );
    }

    #[test]
    fn codex_windows_are_stored_in_minutes() {
        let text = include_str!("../tests/fixtures/codex/usage.stdout");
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
        let text = include_str!("../tests/fixtures/codex/blocked-usage.stdout");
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
        assert!(output(Command::new("sleep").arg("60"), "`sleep`", Duration::from_secs(1)).is_err());
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn an_agy_window_that_resets_at_the_epoch_has_no_reset_time() {
        let text = include_str!("../tests/fixtures/agy/used-up-usage.stdout");
        let quotas = agy_quotas(&text.replace("2030-03-17T17:46:40Z", "1970-01-01T00:00:00Z")).unwrap();
        assert!(!quotas.is_empty());
        assert!(quotas.iter().all(|quota| quota.resets_at.is_none()), "{quotas:?}");
    }
}
