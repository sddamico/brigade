//! `brigade mcp`: brigade as an MCP server on stdio, for orchestrators that
//! call tools rather than run the CLI. Each tool runs the CLI itself, so tools
//! and commands behave alike. The server renews the lease of every run it
//! started, so a run lives as long as the session that started it. It speaks
//! protocol revision 2026-07-28 (`server/discover`, and the Events extension
//! for what happens to runs and limits) and the `initialize` handshake of the
//! revisions before it.

use crate::events::{self, Event, EventName};
use crate::roster::Roster;
use crate::run_id::RunId;
use crate::run_status::RunStatus;
use crate::runs::{self, RunDir, State};
use crate::settings::{MCP_HOST_VAR, Settings};
use crate::time::utc_timestamp;
use clap::ValueEnum;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MODERN: &str = "2026-07-28";
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const EVENTS: &str = "io.modelcontextprotocol/events";
const PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";
/// The longest one tool call waits. Codex gives an MCP tool call 60 seconds by
/// default.
const LONGEST_WAIT_SECS: u64 = 50;
/// How often the server renews its runs' leases, at most: a third of the lease.
const LEASE_RENEWAL: Duration = Duration::from_secs(10);
const EVENT_POLL: Duration = Duration::from_secs(1);
const HEARTBEAT_MS: (u64, u64, u64) = (5_000, 30_000, 120_000);
const MAX_EVENTS: usize = 100;

const INSTRUCTIONS: &str = "brigade starts named agents (Claude, GPT and Gemini models, and the user's own) \
    in their own CLIs. Call `agents` to see each agent, what it's best for and whether it can take a run now; \
    `run` to start one; then `wait` for its reply, or `next_event` to hear as runs finish and usage limits \
    change. Runs started here are cancelled about 90 seconds after this session ends.";

/// A JSON-RPC error.
struct Failure {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl Failure {
    fn new(code: i64, message: impl Into<String>) -> Failure {
        Failure {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn invalid(message: impl Into<String>) -> Failure {
        Failure::new(-32602, message)
    }
}

#[derive(Default)]
struct Reconciliation {
    last: Option<Instant>,
    reported: HashSet<String>,
}

struct Server {
    settings: Settings,
    /// brigade's own binary, which every tool runs.
    exe: PathBuf,
    /// Where runs start when the call names no directory: the directory the
    /// host started this server in.
    cwd: PathBuf,
    out: Mutex<io::Stdout>,
    /// The runs this server started, whose leases it renews.
    held: Mutex<BTreeSet<RunId>>,
    /// Requests the client cancelled, by their id.
    cancelled: Mutex<HashSet<String>>,
    closed: AtomicBool,
    reconciled: Mutex<Reconciliation>,
    /// The host, as it named itself.
    client: Mutex<Option<String>>,
}

pub fn serve(settings: Settings, exe: PathBuf, cwd: PathBuf) -> Result<(), String> {
    let server = Arc::new(Server {
        settings,
        exe,
        cwd,
        out: Mutex::new(io::stdout()),
        held: Mutex::new(BTreeSet::new()),
        cancelled: Mutex::new(HashSet::new()),
        closed: AtomicBool::new(false),
        reconciled: Mutex::default(),
        client: Mutex::new(None),
    });
    let leases = Arc::clone(&server);
    std::thread::spawn(move || leases.hold_leases());
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(message) => Arc::clone(&server).receive(message),
            Err(error) => server.send(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": format!("not JSON: {error}") },
            })),
        }
    }
    server.closed.store(true, Ordering::SeqCst);
    Ok(())
}

impl Server {
    fn send(&self, message: Value) {
        let mut out = self.out.lock().expect("stdout lock");
        let _ = writeln!(out, "{message}");
        let _ = out.flush();
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn receive(self: Arc<Self>, message: Value) {
        let Some(method) = message["method"].as_str().map(String::from) else {
            return; // A response to nothing this server asked.
        };
        let params = message.get("params").cloned().unwrap_or(json!({}));
        let Some(id) = message.get("id").cloned() else {
            if method == "notifications/cancelled" {
                let request = params["requestId"].to_string();
                self.cancelled.lock().expect("cancelled lock").insert(request);
            }
            return;
        };
        std::thread::spawn(move || {
            let reply = self.handle(&method, &params, &id);
            if self.is_cancelled(&id) {
                return;
            }
            let message = match reply {
                Ok(None) => return,
                Ok(Some(mut result)) => {
                    result["resultType"] = json!("complete");
                    json!({ "jsonrpc": "2.0", "id": id, "result": result })
                }
                Err(failure) => {
                    let mut error = json!({ "code": failure.code, "message": failure.message });
                    if let Some(data) = failure.data {
                        error["data"] = data;
                    }
                    json!({ "jsonrpc": "2.0", "id": id, "error": error })
                }
            };
            self.send(message);
        });
    }

    fn is_cancelled(&self, id: &Value) -> bool {
        self.cancelled.lock().expect("cancelled lock").contains(&id.to_string()) || self.closed.load(Ordering::SeqCst)
    }

    /// The result, or None for a request answered by notifications alone.
    fn handle(&self, method: &str, params: &Value, id: &Value) -> Result<Option<Value>, Failure> {
        let info = match method {
            "initialize" => &params["clientInfo"],
            _ => &params["_meta"]["io.modelcontextprotocol/clientInfo"],
        };
        if let Some(name) = info["title"].as_str().or(info["name"].as_str()) {
            *self.client.lock().expect("client lock") = Some(name.to_string());
        }
        if let Some(version) = params["_meta"][PROTOCOL_VERSION].as_str()
            && version != MODERN
        {
            return Err(Failure {
                code: -32022,
                message: "Unsupported protocol version".into(),
                data: Some(json!({ "supported": [MODERN], "requested": version })),
            });
        }
        let result = match method {
            "initialize" => {
                let asked = params["protocolVersion"].as_str().unwrap_or_default();
                let version = LEGACY.iter().find(|v| **v == asked).unwrap_or(&LEGACY[0]);
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": server_info(),
                    "instructions": INSTRUCTIONS,
                })
            }
            "server/discover" => json!({
                "supportedVersions": [MODERN],
                "capabilities": { "tools": {}, "extensions": { EVENTS: {} } },
                "_meta": { "io.modelcontextprotocol/serverInfo": server_info() },
                "instructions": INSTRUCTIONS,
                "ttlMs": 3_600_000,
                "cacheScope": "public",
            }),
            "ping" => json!({}),
            "tools/list" => json!({ "tools": tools(), "ttlMs": 3_600_000, "cacheScope": "public" }),
            "tools/call" => self.call(params)?,
            "events/list" => json!({ "events": event_types() }),
            "events/poll" => self.poll(params)?,
            "events/stream" => return self.stream(params, id).map(|()| None),
            _ => return Err(Failure::new(-32601, format!("brigade has no method {method}"))),
        };
        Ok(Some(result))
    }

    fn call(&self, params: &Value) -> Result<Value, Failure> {
        let name = params["name"].as_str().unwrap_or_default();
        let args = &params["arguments"];
        let text = |key: &str| args[key].as_str().filter(|s| !s.is_empty());
        let flag = |key: &str| args[key].as_bool().unwrap_or(false);
        let required = |key: &str| text(key).ok_or_else(|| Failure::invalid(format!("`{name}` needs `{key}`")));
        let run_id = || RunId::parse(required("run")?).map_err(|e| Failure::invalid(e.to_string()));
        let wait_secs = || {
            args["timeout"]
                .as_u64()
                .unwrap_or(LONGEST_WAIT_SECS)
                .min(LONGEST_WAIT_SECS)
        };
        let mut cli: Vec<String> = Vec::new();
        let mut task = None;
        match name {
            "agents" | "capacity" => {
                cli.extend([name.to_string(), "--json".into()]);
                if flag("refresh") {
                    cli.push("--refresh".into());
                }
            }
            "run" => {
                let agent = required("agent")?;
                task = Some(required("task")?.to_string());
                cli.extend(["run".into(), "--detach".into(), "--json".into()]);
                for key in ["model", "effort", "resume", "account", "fallback"] {
                    if let Some(value) = text(key) {
                        cli.extend([format!("--{key}"), value.to_string()]);
                    }
                }
                let cwd = text("cwd").map(PathBuf::from).unwrap_or_else(|| self.cwd.clone());
                cli.extend(["--cwd".into(), cwd.display().to_string()]);
                for (key, option) in [
                    ("write", "--write"),
                    ("worktree", "--worktree"),
                    ("no_fallback", "--no-fallback"),
                    ("wait", "--wait"),
                ] {
                    if flag(key) {
                        cli.push(option.into());
                    }
                }
                cli.push(agent.to_string());
            }
            "wait" => {
                let run = run_id()?;
                cli.extend(["wait".into(), run.to_string(), "--json".into()]);
                cli.extend(["--timeout".into(), wait_secs().to_string()]);
            }
            "cancel" => {
                let run = run_id()?;
                self.held.lock().expect("held lock").remove(&run);
                cli.extend(["cancel".into(), run.to_string(), "--json".into()]);
            }
            "runs" => {
                cli.extend(["runs".into(), "--json".into()]);
                if let Some(state) = text("state") {
                    cli.extend(["--state".into(), state.into()]);
                }
            }
            "next_event" => return self.next_event(text("cursor"), wait_secs()),
            _ => return Err(Failure::invalid(format!("brigade has no tool {name}"))),
        }
        let cursor = (name == "run").then(|| events::latest(&self.settings));
        let output = self.brigade(&cli, task.as_deref());
        let mut value = match output {
            Ok(value) => value,
            Err(error) => return Ok(tool_result(json!(error), true)),
        };
        if let Some(cursor) = cursor
            && let Some(run) = value["run"]["id"].as_str().and_then(|id| RunId::parse(id).ok())
        {
            renew(&self.settings, &run);
            self.held.lock().expect("held lock").insert(run);
            // Passing it to next_event catches the run finishing, however soon.
            value["cursor"] = json!(cursor.to_string());
        }
        Ok(tool_result(value, false))
    }

    /// Runs brigade's CLI and parses the JSON it prints, or returns what it
    /// said went wrong.
    fn brigade(&self, args: &[String], stdin: Option<&str>) -> Result<Value, String> {
        let mut command = Command::new(&self.exe);
        if let Some(client) = self.client.lock().expect("client lock").as_deref() {
            command.env(MCP_HOST_VAR, client);
        }
        let mut child = command
            .args(args)
            .current_dir(&self.cwd)
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("can't start {}: {e}", self.exe.display()))?;
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            let _ = pipe.write_all(text.as_bytes());
        }
        let output = child
            .wait_with_output()
            .map_err(|e| format!("brigade didn't finish: {e}"))?;
        serde_json::from_slice(&output.stdout).map_err(|_| {
            let said = String::from_utf8_lossy(&output.stderr);
            let said = said.trim();
            said.strip_prefix("brigade: ").unwrap_or(said).to_string()
        })
    }

    fn hold_leases(&self) {
        while !self.closed.load(Ordering::SeqCst) {
            let held: Vec<RunId> = self.held.lock().expect("held lock").iter().cloned().collect();
            for run in held {
                if !renew(&self.settings, &run) {
                    self.held.lock().expect("held lock").remove(&run);
                }
            }
            std::thread::sleep(LEASE_RENEWAL.min(self.settings.lease / 3));
        }
    }

    /// Brings the log's limit events up to date, at most once a second however
    /// many callers ask.
    fn reconcile(&self) {
        let mut reconciliation = self.reconciled.lock().expect("reconciled lock");
        if reconciliation.last.is_some_and(|at| at.elapsed() < EVENT_POLL) {
            return;
        }
        reconciliation.last = Some(Instant::now());
        let result = Roster::load(&self.settings.roster_file)
            .map_err(|e| e.to_string())
            .and_then(|roster| {
                events::reconcile(&self.settings, &roster, self.settings.now(), &|id| {
                    runs::is_going(&self.settings, id)
                })
            });
        if let Err(error) = result
            && reconciliation.reported.insert(error.clone())
        {
            eprintln!("brigade: couldn't reconcile limit events: {error}");
        }
    }

    fn next_event(&self, cursor: Option<&str>, wait_secs: u64) -> Result<Value, Failure> {
        self.reconcile();
        let Some(cursor) = cursor else {
            let latest = events::latest(&self.settings);
            return Ok(tool_result(
                json!({ "events": [], "cursor": latest.to_string() }),
                false,
            ));
        };
        let mut cursor = parse_cursor(cursor)?;
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        loop {
            let found: Vec<Event> = events::all(&self.settings)
                .into_iter()
                .filter(|e| e.id > cursor)
                .take(MAX_EVENTS)
                .collect();
            if !found.is_empty() || Instant::now() >= deadline || self.closed.load(Ordering::SeqCst) {
                cursor = found.last().map_or(cursor, |e| e.id);
                let occurrences: Vec<Value> = found.iter().map(occurrence).collect();
                return Ok(tool_result(
                    json!({ "events": occurrences, "cursor": cursor.to_string() }),
                    false,
                ));
            }
            std::thread::sleep(EVENT_POLL);
            self.reconcile();
        }
    }

    fn poll(&self, params: &Value) -> Result<Value, Failure> {
        let name = event_name(params)?;
        let Some(cursor) = params["cursor"].as_str() else {
            return Ok(json!({
                "events": [],
                "cursor": events::latest(&self.settings).to_string(),
                "truncated": false,
                "hasMore": false,
                "nextPollMs": 5_000,
            }));
        };
        let cursor = parse_cursor(cursor)?;
        let max_events = params["maxEvents"].as_u64().map_or(MAX_EVENTS, |n| n as usize).max(1);
        self.reconcile();
        let log = events::all(&self.settings);
        let (mut found, truncated) = matching(&log, name, cursor, max_age(params), self.settings.now());
        let has_more = found.len() > max_events;
        found.truncate(max_events);
        let next = match found.last() {
            Some(event) if has_more => event.id,
            _ => log.last().map_or(cursor, |e| e.id.max(cursor)),
        };
        let occurrences: Vec<Value> = found.iter().map(occurrence).collect();
        Ok(json!({
            "events": occurrences,
            "cursor": next.to_string(),
            "truncated": truncated,
            "hasMore": has_more,
            "nextPollMs": 5_000,
        }))
    }

    /// Pushes events of one name as notifications until the client cancels the
    /// request or goes away.
    fn stream(&self, params: &Value, id: &Value) -> Result<(), Failure> {
        let name = event_name(params)?;
        let mut cursor = match params["cursor"].as_str() {
            Some(cursor) => parse_cursor(cursor)?,
            None => events::latest(&self.settings),
        };
        let (low, default, high) = HEARTBEAT_MS;
        let heartbeat_ms = params["heartbeatMs"].as_u64().unwrap_or(default).clamp(low, high);
        let meta = json!({ SUBSCRIPTION_ID: id });
        self.reconcile();
        let log = events::all(&self.settings);
        let (mut pending, truncated) = matching(&log, name, cursor, max_age(params), self.settings.now());
        self.notify(
            "notifications/events/active",
            json!({
                "cursor": cursor.to_string(),
                "truncated": truncated,
                "heartbeatMs": heartbeat_ms,
                "_meta": meta,
            }),
        );
        // Every event up to here has been delivered or isn't this stream's.
        let mut seen = log.last().map_or(cursor, |e| e.id.max(cursor));
        let mut quiet_since = Instant::now();
        loop {
            if self.is_cancelled(id) {
                return Ok(());
            }
            for event in &pending {
                let mut params = occurrence(event);
                params["cursor"] = json!(event.id.to_string());
                params["_meta"] = meta.clone();
                self.notify("notifications/events/event", params);
                quiet_since = Instant::now();
            }
            cursor = seen;
            if quiet_since.elapsed() >= Duration::from_millis(heartbeat_ms) {
                self.notify(
                    "notifications/events/heartbeat",
                    json!({ "cursor": cursor.to_string(), "_meta": meta }),
                );
                quiet_since = Instant::now();
            }
            std::thread::sleep(EVENT_POLL);
            self.reconcile();
            let log = events::all(&self.settings);
            seen = log.last().map_or(cursor, |e| e.id.max(cursor));
            pending = matching(&log, name, cursor, None, self.settings.now()).0;
        }
    }
}

/// Renews a run's lease while it's waiting or running. False once it isn't.
fn renew(settings: &Settings, run: &RunId) -> bool {
    match RunDir::open(settings, run) {
        Ok((_, dir)) if matches!(dir.state(), State::Running | State::Waiting) => dir.renew_lease().is_ok(),
        _ => false,
    }
}

fn server_info() -> Value {
    json!({ "name": "brigade", "version": env!("CARGO_PKG_VERSION") })
}

fn tool_result(value: Value, is_error: bool) -> Value {
    let text = match &value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).expect("json values serialize"),
    };
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

fn parse_cursor(cursor: &str) -> Result<u64, Failure> {
    cursor
        .parse()
        .map_err(|_| Failure::invalid(format!("`{cursor}` isn't a cursor brigade gave")))
}

fn event_name(params: &Value) -> Result<EventName, Failure> {
    let name = params["name"].as_str().unwrap_or_default();
    let Some(event) = EventName::parse(name) else {
        return Err(Failure {
            code: -32023,
            message: format!("brigade has no event {name}"),
            data: Some(json!({ "kind": "event" })),
        });
    };
    if !params["arguments"].is_null() && !params["arguments"].as_object().is_some_and(|a| a.is_empty()) {
        return Err(Failure::invalid(format!("{name} takes no arguments")));
    }
    Ok(event)
}

fn max_age(params: &Value) -> Option<Duration> {
    params["maxAgeMs"].as_u64().map(Duration::from_millis)
}

/// The events named `name` after `cursor`, and whether any after it are gone:
/// pruned from the log, or older than `max_age` at `now`.
fn matching(log: &[Event], name: EventName, cursor: u64, max_age: Option<Duration>, now: u64) -> (Vec<Event>, bool) {
    let pruned = log.first().is_some_and(|first| first.id > cursor + 1);
    let oldest = max_age.map(|age| now.saturating_sub(age.as_secs()));
    let mut too_old = false;
    let found = log
        .iter()
        .filter(|e| e.id > cursor && e.kind.name() == name)
        .filter(|e| {
            let keep = oldest.is_none_or(|oldest| e.at >= oldest);
            too_old |= !keep;
            keep
        })
        .cloned()
        .collect();
    (found, pruned || too_old)
}

fn occurrence(event: &Event) -> Value {
    json!({
        "eventId": event.id.to_string(),
        "name": event.kind.name(),
        "timestamp": utc_timestamp(event.at),
        "data": event.kind.data(),
    })
}

fn tools() -> Value {
    let refresh = json!({
        "type": "boolean",
        "description": "Read every account's quotas from its harness first: free, but takes a few seconds",
    });
    let run = json!({ "type": "string", "description": "The run's id, as `run` or `runs` gave it" });
    let timeout = json!({
        "type": "integer",
        "minimum": 0,
        "maximum": LONGEST_WAIT_SECS,
        "description": format!("Seconds to wait, at most {LONGEST_WAIT_SECS} (the default)"),
    });
    json!([
        {
            "name": "agents",
            "title": "Agents",
            "description": "Every brigade agent: its `description` (what it is), what it's best for, its benchmark (an \
                intelligence score, and the cost and minutes of one benchmark task), and its routes, each with the \
                `product` it runs in there and its `state` (free; full, so a run \
                waits for a slot; limited, with `limit.until` or `limit.retry_at`; or probing, while run `limit.probe` \
                tries a limit whose backoff ran out and other runs wait for it) and the quotas covering it. Start here to pick an agent \
                for a task.",
            "inputSchema": { "type": "object", "properties": { "refresh": refresh } },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "capacity",
            "title": "Capacity",
            "description": "Every account: its `state` (free; full; limited or probing, with the `limit` on the \
                whole account; every_model_limited; no_agents), its agents and what holds each back, runs going \
                against its max_runs, and its quotas.",
            "inputSchema": { "type": "object", "properties": { "refresh": refresh } },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "run",
            "title": "Start a run",
            "description": "Hands a task to an agent and returns at once with the run's id and a `cursor`. Collect \
                the reply with `wait`, or pass the cursor to `next_event` to hear when it finishes. The agent knows \
                only what the task says, so write it for a colleague new to the work. Runs are read-only unless \
                `write` is set. A run that hits a usage limit ends as limited, says when the limit resets, and \
                moves to another account offering the agent if there is one.",
            "inputSchema": {
                "type": "object",
                "required": ["agent", "task"],
                "properties": {
                    "agent": { "type": "string", "description": "An agent's name, from `agents`" },
                    "task": { "type": "string", "description": "The whole task, as the agent should read it" },
                    "cwd": { "type": "string", "description": "Absolute path of the directory to run in; defaults to the directory this server started in" },
                    "write": { "type": "boolean", "description": "Let the agent change files" },
                    "worktree": { "type": "boolean", "description": "With `write`, run in a new git worktree on branch brigade/<run id>; brigade commits the changes there" },
                    "model": { "type": "string", "description": "A model id to use instead of the agent's own" },
                    "effort": { "type": "string", "enum": ["low", "medium", "high", "xhigh", "max", "ultra"] },
                    "resume": { "type": "string", "description": "A session a previous run gave, to continue it; pass the same `cwd`" },
                    "account": { "type": "string", "description": "Run on this account's route alone" },
                    "fallback": { "type": "string", "description": "An agent to take over if this one hits its usage limit" },
                    "no_fallback": { "type": "boolean", "description": "Don't switch to the roster's fallback agent on a usage limit" },
                    "wait": { "type": "boolean", "description": "Wait for a limited agent's limit to reset instead of ending as limited" },
                },
            },
        },
        {
            "name": "wait",
            "title": "Wait for a run",
            "description": "Waits for a run to finish and returns its reply (`status` done, with `message` and \
                `session`), or how it failed, was limited or cancelled. A run still going comes back with status \
                running or waiting; call again.",
            "inputSchema": {
                "type": "object",
                "required": ["run"],
                "properties": { "run": run, "timeout": timeout },
            },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "cancel",
            "title": "Cancel a run",
            "description": "Stops a run and everything its agent started. `cancel: \"still_stopping\"` means the run is still ending; `wait` gives its outcome.",
            "inputSchema": { "type": "object", "required": ["run"], "properties": { "run": run } },
            "annotations": { "destructiveHint": true },
        },
        {
            "name": "runs",
            "title": "Runs",
            "description": "Every run brigade has kept (a week's worth), oldest first, with its agent, account and state.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "state": { "type": "string", "enum": RunStatus::value_variants() },
                },
            },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": "next_event",
            "title": "Next event",
            "description": "Waits for something to happen and returns it: run_finished (a run's state: done, \
                failed, limited or cancelled), limit_hit (an account or model ran out of usage, until when) or \
                limit_lifted (it can take runs again). Pass the `cursor` from the last `run` or `next_event` \
                result; without one, it returns a cursor for now at once.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cursor": { "type": "string", "description": "The cursor from the last `run` or `next_event` result" },
                    "timeout": timeout,
                },
            },
            "annotations": { "readOnlyHint": true },
        },
    ])
}

fn event_types() -> Value {
    let model = json!({ "type": "string", "description": "The model it's on; absent when it's on the whole account" });
    let no_arguments = json!({ "type": "object", "properties": {}, "additionalProperties": false });
    json!([
        {
            "name": "run_finished",
            "description": "A run ended: done, failed, limited or cancelled. `wait` on it for the reply.",
            "delivery": ["poll", "push"],
            "inputSchema": no_arguments,
            "payloadSchema": {
                "type": "object",
                "required": ["run", "agent", "account", "state"],
                "properties": {
                    "run": { "type": "string" },
                    "agent": { "type": "string" },
                    "account": { "type": "string" },
                    "state": { "type": "string", "enum": RunStatus::FINISHED },
                },
            },
        },
        {
            "name": "limit_hit",
            "description": "An account, or one model on it, ran out of usage. Runs there end as limited until it lifts.",
            "delivery": ["poll", "push"],
            "inputSchema": no_arguments,
            "payloadSchema": {
                "type": "object",
                "required": ["account"],
                "properties": {
                    "account": { "type": "string" },
                    "model": model,
                    "until": { "type": "integer", "description": "When it resets, in Unix seconds, if the harness said" },
                    "message": { "type": "string", "description": "The harness's message, for a limit a run hit" },
                    "quota": {
                        "type": "object",
                        "description": "The quota that is used up, in place of `message`, for a limit brigade read \
                            from the account's usage",
                        "required": ["name"],
                        "properties": {
                            "name": { "type": "string", "description": "The harness's name for the quota" },
                            "window": {
                                "type": "object",
                                "description": "Its window: `minutes`, or `named` in the harness's own word",
                                "properties": { "minutes": { "type": "integer" }, "named": { "type": "string" } },
                            },
                        },
                    },
                },
            },
        },
        {
            "name": "limit_lifted",
            "description": "A limit reset, was cleared, or its backoff ran out so one run may try it: the account or \
                model takes runs again. A run that then probes the limit brings a new limit_hit.",
            "delivery": ["poll", "push"],
            "inputSchema": no_arguments,
            "payloadSchema": {
                "type": "object",
                "required": ["account"],
                "properties": { "account": { "type": "string" }, "model": model },
            },
        },
    ])
}
