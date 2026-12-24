//! `brigade mcp`: brigade as an MCP server on stdio, for orchestrators that
//! call tools rather than run the CLI. Each tool makes the library calls its
//! command makes, so tools and commands behave alike. The server renews the
//! lease of every run it started, so a run lives as long as the session that
//! started it. It speaks protocol revision 2026-07-28 (`server/discover`, and
//! the Events extension for what happens to runs and limits) and the
//! `initialize` handshake of the revisions before it.

use crate::access::Access;
use crate::accounts::Unreadable;
use crate::capacity;
use crate::effort::Effort;
use crate::events::{self, Event, EventName, LogError};
use crate::json;
use crate::limits::At;
use crate::options;
use crate::output::{heed, say, warn};
use crate::plan::{self, RunRequest};
use crate::roster::Roster;
use crate::roster_file::{self, LoadError};
use crate::run_id::RunId;
use crate::run_status::RunStatus;
use crate::runs::{self, CancelReason, KeepError, RunDir, State, Warned, Warning};
use crate::settings::Settings;
use crate::standing::{self, Standing, standing};
use crate::time::DAY_SECS;
use crate::views;
use crate::views::capacity::{
    AccountStateView, AgentsReport, CapacityReport, Described, LimitHold, ReportFields, RouteStateView,
};
use crate::views::event::EventView;
use crate::views::run::{CancelStatus, CancelView, RunView};
use crate::wording::{Kinded, Reader};
use crate::words::listing;
use serde::de::value::StrDeserializer;
use serde::de::{DeserializeOwned, EnumAccess, Error as _, Unexpected, VariantAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::io::{self, BufRead, Write};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MODERN: &str = "2026-07-28";
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const EVENTS: &str = "io.modelcontextprotocol/events";
const PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";

const JSONRPC_PARSE_ERROR: i64 = -32700;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_INVALID_PARAMS: i64 = -32602;
const JSONRPC_INTERNAL_ERROR: i64 = -32603;
/// MCP's own codes, from revision 2026-07-28 and its Events extension.
const UNSUPPORTED_VERSION: i64 = -32022;
const UNKNOWN_EVENT: i64 = -32023;

/// How long a client may keep what the server said about itself and its tools.
const CACHE_TTL_MS: u64 = 3_600_000;
/// How soon a client that polls for events should ask again.
const NEXT_POLL_MS: u64 = 5_000;
/// The longest one tool call waits. Codex gives an MCP tool call 60 seconds by
/// default.
const LONGEST_WAIT_SECS: u64 = 50;
/// How often the server renews its runs' leases, at most: a third of the lease.
const LEASE_RENEWAL: Duration = Duration::from_secs(10);
const EVENT_POLL: Duration = Duration::from_secs(1);
const HEARTBEAT_MS: (u64, u64, u64) = (5_000, 30_000, 120_000);
const MAX_EVENTS: usize = 100;
/// How long a `run` waits for the host to list its roots. The answer comes
/// from the host's own process, with no network or person in the way, so one
/// that hasn't come by then won't: Claude Code declares roots and doesn't
/// answer in print mode. The refusal that follows tells the session to pass
/// `cwd`, so a session pays the wait about once.
const ROOTS_ANSWER: Duration = Duration::from_secs(2);
const CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";

fn instructions(lease: Duration) -> String {
    format!(
        "brigade starts named agents (Claude, GPT and Gemini models, and the user's own) in their own CLIs. Call \
         `agents` to see each agent, what it's best for and whether it can take a run now; `run` to start one; \
         then `wait` for its reply, or `next_event` to hear as runs finish and usage limits change. Runs started \
         here are cancelled about {} seconds after this session ends. A tool that can't do what it was asked \
         returns an `error` with a `kind` and a `message`; `invalid_arguments` means the call itself was wrong.",
        lease.as_secs()
    )
}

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
        Failure::new(JSONRPC_INVALID_PARAMS, message)
    }
}

impl From<LogError> for Failure {
    fn from(error: LogError) -> Failure {
        Failure::new(JSONRPC_INTERNAL_ERROR, error.to_string())
    }
}

/// Why a tool couldn't do what it was asked, which goes back in its result
/// so the model that called it can put the call right.
struct ToolError(Box<dyn Kinded>);

impl<E: Kinded + 'static> From<E> for ToolError {
    fn from(error: E) -> ToolError {
        ToolError(Box::new(error))
    }
}

/// The call's arguments aren't ones the tool takes: one of the wrong type, one
/// it doesn't have, or a value it can't read.
struct InvalidArguments {
    /// The argument at fault, when the problem is with one the call gave.
    argument: Option<String>,
    problem: String,
}

impl InvalidArguments {
    fn of(argument: &str, problem: String) -> InvalidArguments {
        InvalidArguments {
            argument: Some(argument.into()),
            problem,
        }
    }
}

impl Kinded for InvalidArguments {
    fn kind(&self) -> &'static str {
        "invalid_arguments"
    }

    fn message(&self, _: Reader<'_>) -> String {
        match &self.argument {
            Some(argument) => format!("`{argument}`: {}", self.problem),
            None => self.problem.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Tool {
    Agents,
    Capacity,
    ClearLimits,
    Run,
    Wait,
    Cancel,
    Runs,
    NextEvent,
}

impl Tool {
    const ALL: [Tool; 8] = [
        Tool::Agents,
        Tool::Capacity,
        Tool::ClearLimits,
        Tool::Run,
        Tool::Wait,
        Tool::Cancel,
        Tool::Runs,
        Tool::NextEvent,
    ];

    fn parse(name: &str) -> Option<Tool> {
        Tool::deserialize(StrDeserializer::<serde::de::value::Error>::new(name)).ok()
    }
}

/// What `agents` and `capacity` take.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(deny_unknown_fields)]
struct RefreshToolArgs {
    #[serde(default)]
    refresh: bool,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(deny_unknown_fields)]
struct ClearLimitsToolArgs {
    account: String,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(deny_unknown_fields)]
struct RunToolArgs {
    agent: String,
    task: String,
    #[serde(default, deserialize_with = "blank_is_none")]
    cwd: Option<PathBuf>,
    #[serde(default)]
    write: bool,
    #[serde(default)]
    worktree: bool,
    #[serde(default, deserialize_with = "blank_is_none")]
    model: Option<String>,
    #[serde(default, deserialize_with = "effort")]
    #[cfg_attr(test, serde(serialize_with = "as_name"))]
    effort: Option<Effort>,
    #[serde(default, deserialize_with = "blank_is_none")]
    resume: Option<String>,
    #[serde(default, deserialize_with = "blank_is_none")]
    account: Option<String>,
    #[serde(default, deserialize_with = "blank_is_none")]
    fallback: Option<String>,
    #[serde(default)]
    no_fallback: bool,
    #[serde(default)]
    wait: bool,
}

/// `run` is read as a `RunId` by the tool, so a refusal can point at where
/// the session's run ids come from.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(deny_unknown_fields)]
struct WaitToolArgs {
    run: String,
    #[serde(default, deserialize_with = "seconds")]
    timeout: Option<u64>,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(deny_unknown_fields)]
struct CancelToolArgs {
    run: String,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(deny_unknown_fields)]
struct RunsToolArgs {
    #[serde(default, deserialize_with = "run_status")]
    #[cfg_attr(test, serde(serialize_with = "as_name"))]
    state: Option<RunStatus>,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(deny_unknown_fields)]
struct NextEventToolArgs {
    #[serde(default, deserialize_with = "blank_is_none")]
    cursor: Option<String>,
    #[serde(default, deserialize_with = "seconds")]
    timeout: Option<u64>,
}

fn blank_is_none<'de, D: Deserializer<'de>, T: DeserializeOwned>(deserializer: D) -> Result<Option<T>, D::Error> {
    given(deserializer, serde_json::from_value)
}

fn effort<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Effort>, D::Error> {
    named(deserializer, options::effort)
}

fn run_status<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<RunStatus>, D::Error> {
    named(deserializer, options::run_status)
}

/// One of a fixed set of values, by the name `read` knows it by. It's read as
/// serde reads an enum, so what isn't a name is refused in serde's words too.
fn named<'de, D: Deserializer<'de>, T>(
    deserializer: D,
    read: fn(&str) -> Result<T, String>,
) -> Result<Option<T>, D::Error> {
    struct Name<T>(fn(&str) -> Result<T, String>);
    impl<'de, T> Visitor<'de> for Name<T> {
        type Value = T;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a name")
        }

        fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<T, A::Error> {
            let (name, rest) = data.variant::<String>()?;
            let named = self.0(&name).map_err(A::Error::custom)?;
            rest.unit_variant()?;
            Ok(named)
        }
    }
    given(deserializer, |value| value.deserialize_enum("", &[], Name(read)))
}

/// An option's value as `read` reads it. No option's value is an empty
/// string, so one means the option was left out.
fn given<'de, D: Deserializer<'de>, T>(
    deserializer: D,
    read: impl FnOnce(Value) -> serde_json::Result<T>,
) -> Result<Option<T>, D::Error> {
    match Option::<Value>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Value::String(text)) if text.is_empty() => Ok(None),
        Some(value) => read(value).map(Some).map_err(D::Error::custom),
    }
}

#[cfg(test)]
fn as_name<T: fmt::Display, S: serde::Serializer>(value: &Option<T>, serializer: S) -> Result<S::Ok, S::Error> {
    value.as_ref().map(T::to_string).serialize(serializer)
}

/// A number of seconds, refused in words a model reads rather than as `u64`.
fn seconds<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    struct Seconds;
    impl Visitor<'_> for Seconds {
        type Value = u64;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a whole number of seconds")
        }

        fn visit_u64<E: serde::de::Error>(self, seconds: u64) -> Result<u64, E> {
            Ok(seconds)
        }

        fn visit_i64<E: serde::de::Error>(self, seconds: i64) -> Result<u64, E> {
            u64::try_from(seconds).map_err(|_| E::invalid_value(Unexpected::Signed(seconds), &self))
        }
    }
    Option::<Value>::deserialize(deserializer)?
        .map(|given| given.deserialize_u64(Seconds).map_err(D::Error::custom))
        .transpose()
}

/// A tool's arguments as it takes them, from the object the call gave.
fn arguments<T: DeserializeOwned>(given: &Value) -> Result<T, ToolError> {
    serde_path_to_error::deserialize(given).map_err(|error| {
        let argument = error.path().iter().next().is_some().then(|| error.path().to_string());
        let problem = error.into_inner().to_string();
        ToolError::from(InvalidArguments { argument, problem })
    })
}

/// How long a tool call waits when it asks for `timeout` seconds.
fn wait_secs(timeout: Option<u64>) -> u64 {
    timeout.unwrap_or(LONGEST_WAIT_SECS).min(LONGEST_WAIT_SECS)
}

#[derive(Default)]
struct Reconciliation {
    last: Option<Instant>,
    reported: HashSet<String>,
    unreadable: Vec<Unreadable>,
}

struct Server {
    settings: Settings,
    out: Mutex<io::Stdout>,
    /// The runs this server started, whose leases it renews.
    held: Mutex<BTreeSet<RunId>>,
    /// Requests the client cancelled, by their id.
    cancelled: Mutex<HashSet<String>>,
    closed: AtomicBool,
    reconciled: Mutex<Reconciliation>,
    /// The host, as it named itself.
    client: Mutex<Option<String>>,
    /// Whether the host offers its roots, the directories it works in, as
    /// its `initialize` or the latest request that named its capabilities
    /// said.
    offers_roots: AtomicBool,
    /// The requests this server sent the client and awaits answers to, by id.
    asked: Mutex<HashMap<String, mpsc::Sender<Value>>>,
    last_asked: AtomicU64,
}

pub fn serve(settings: Settings) -> Result<(), String> {
    let server = Arc::new(Server {
        settings,
        out: Mutex::new(io::stdout()),
        held: Mutex::new(BTreeSet::new()),
        cancelled: Mutex::new(HashSet::new()),
        closed: AtomicBool::new(false),
        reconciled: Mutex::default(),
        client: Mutex::new(None),
        offers_roots: AtomicBool::new(false),
        asked: Mutex::default(),
        last_asked: AtomicU64::new(0),
    });
    let leases = Arc::clone(&server);
    std::thread::spawn(move || leases.hold_leases());
    let mut requests: Vec<JoinHandle<()>> = Vec::new();
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(message) => {
                requests.retain(|request| !request.is_finished());
                requests.extend(Arc::clone(&server).receive(message));
            }
            Err(error) => server.send(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": JSONRPC_PARSE_ERROR, "message": format!("not JSON: {error}") },
            })),
        }
    }
    // A client may send its requests and close stdin at once. Each request
    // read is answered, and the ones that wait stop waiting.
    server.closed.store(true, Ordering::SeqCst);
    lock(&server.asked).clear();
    for request in requests {
        if request.join().is_err() {
            say("brigade: a request ended without an answer\n");
        }
    }
    Ok(())
}

/// What `mutex` guards, even after a thread panicked holding it: one request
/// that fails mustn't stop the leases being renewed, which would cancel every
/// run this server started.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Server {
    fn send(&self, message: Value) {
        let mut out = lock(&self.out);
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a client that has gone closes stdin too, which ends the server"
        )]
        let _ = writeln!(out, "{message}").and_then(|()| out.flush());
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// Handles a request in a thread of its own, which it returns.
    fn receive(self: Arc<Self>, message: Value) -> Option<JoinHandle<()>> {
        let Some(method) = json::at(&message, &["method"]).as_str().map(String::from) else {
            let asked = lock(&self.asked).remove(&json::at(&message, &["id"]).to_string());
            if let Some(asker) = asked {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the asker may have stopped waiting for the answer"
                )]
                let _ = asker.send(message);
            }
            return None;
        };
        let params = message.get("params").cloned().unwrap_or(json!({}));
        let Some(id) = message.get("id").cloned() else {
            if method == "notifications/cancelled" {
                let request = json::at(&params, &["requestId"]).to_string();
                lock(&self.cancelled).insert(request);
            }
            return None;
        };
        Some(std::thread::spawn(move || {
            let reply = self.handle(&method, &params, &id);
            if self.is_cancelled(&id) {
                return;
            }
            let message = match reply {
                Ok(None) => return,
                Ok(Some(mut result)) => {
                    json::set(&mut result, "resultType", "complete");
                    json!({ "jsonrpc": "2.0", "id": id, "result": result })
                }
                Err(failure) => {
                    let mut error = json!({ "code": failure.code, "message": failure.message });
                    if let Some(data) = failure.data {
                        json::set(&mut error, "data", data);
                    }
                    json!({ "jsonrpc": "2.0", "id": id, "error": error })
                }
            };
            self.send(message);
        }))
    }

    /// Whether the client cancelled request `id`, which then gets no reply.
    fn is_cancelled(&self, id: &Value) -> bool {
        lock(&self.cancelled).contains(&id.to_string())
    }

    /// Whether request `id` should stop waiting: it was cancelled, or the
    /// client closed the session.
    fn should_stop(&self, id: &Value) -> bool {
        self.is_cancelled(id) || self.closed.load(Ordering::SeqCst)
    }

    /// The result, or None for a request answered by notifications alone.
    fn handle(&self, method: &str, params: &Value, id: &Value) -> Result<Option<Value>, Failure> {
        let info = match method {
            "initialize" => &params["clientInfo"],
            _ => json::at(params, &["_meta", "io.modelcontextprotocol/clientInfo"]),
        };
        if let Some(name) = info["title"].as_str().or(info["name"].as_str()) {
            *lock(&self.client) = Some(name.to_string());
        }
        let capabilities = match method {
            "initialize" => &params["capabilities"],
            _ => json::at(params, &["_meta", CLIENT_CAPABILITIES]),
        };
        if capabilities.is_object() {
            let offers_roots = capabilities["roots"].is_object();
            self.offers_roots.store(offers_roots, Ordering::SeqCst);
        }
        if let Some(version) = json::at(params, &["_meta", PROTOCOL_VERSION]).as_str()
            && version != MODERN
        {
            return Err(Failure {
                code: UNSUPPORTED_VERSION,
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
                    "instructions": instructions(self.settings.lease),
                })
            }
            "server/discover" => json!({
                "supportedVersions": [MODERN],
                "capabilities": { "tools": {}, "extensions": { EVENTS: {} } },
                "_meta": { "io.modelcontextprotocol/serverInfo": server_info() },
                "instructions": instructions(self.settings.lease),
                "ttlMs": CACHE_TTL_MS,
                "cacheScope": "public",
            }),
            "ping" => json!({}),
            "tools/list" => json!({ "tools": tools(), "ttlMs": CACHE_TTL_MS, "cacheScope": "public" }),
            "tools/call" => self.call(params, id)?,
            "events/list" => json!({ "events": event_types() }),
            "events/poll" => self.poll(params)?,
            "events/stream" => return self.stream(params, id).map(|()| None),
            _ => {
                return Err(Failure::new(
                    JSONRPC_METHOD_NOT_FOUND,
                    format!("brigade has no method {method}"),
                ));
            }
        };
        Ok(Some(result))
    }

    /// `id` is the request's: `wait` and `next_event` stop when the client
    /// cancels it.
    fn call(&self, params: &Value, id: &Value) -> Result<Value, Failure> {
        let name = params["name"].as_str().unwrap_or_default();
        let tool = Tool::parse(name).ok_or_else(|| Failure::invalid(format!("brigade has no tool {name}")))?;
        // A call whose arguments aren't an object isn't a tool call at all.
        // What's wrong inside the object is the tool's to say, in its result.
        let given = match &params["arguments"] {
            Value::Null => json!({}),
            given @ Value::Object(_) => given.clone(),
            Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_) => {
                return Err(Failure::invalid(format!("`{name}` takes its arguments as an object")));
            }
        };
        let done = match tool {
            Tool::Agents => arguments(&given).and_then(|args| self.agents(args)),
            Tool::Capacity => arguments(&given).and_then(|args| self.capacity(args)),
            Tool::ClearLimits => arguments(&given).and_then(|args| self.clear_limits(args)),
            Tool::Run => arguments(&given).and_then(|args| self.run(args)),
            Tool::Wait => arguments(&given).and_then(|args| self.wait(args, id)),
            Tool::Cancel => arguments(&given).and_then(|args| self.cancel(args)),
            Tool::Runs => arguments(&given).and_then(|args| self.runs(args)),
            Tool::NextEvent => arguments(&given).and_then(|args| self.next_event(args, id)),
        };
        Ok(match done {
            Ok(value) => tool_result(value, false),
            Err(ToolError(error)) => {
                let message = error.message(Reader::Session { host: &self.host() });
                tool_result(json!({ "error": { "kind": error.kind(), "message": message } }), true)
            }
        })
    }

    /// The host, as it named itself. A host that didn't still gets messages
    /// worded for a tool call rather than for the command line.
    fn host(&self) -> String {
        let named = lock(&self.client).clone();
        named.unwrap_or_else(|| "the MCP host".into())
    }

    fn roster(&self) -> Result<Roster, LoadError> {
        roster_file::load(&self.settings.roster_file)
    }

    fn agents(&self, args: RefreshToolArgs) -> Result<Value, ToolError> {
        let host = self.host();
        let report = views::capacity::agents_report(
            &self.settings,
            &self.roster()?,
            args.refresh,
            Reader::Session { host: &host },
        )?;
        Ok(json::value(&report))
    }

    fn capacity(&self, args: RefreshToolArgs) -> Result<Value, ToolError> {
        let host = self.host();
        let report = views::capacity::capacity_report(
            &self.settings,
            &self.roster()?,
            args.refresh,
            Reader::Session { host: &host },
        )?;
        Ok(json::value(&report))
    }

    fn clear_limits(&self, args: ClearLimitsToolArgs) -> Result<Value, ToolError> {
        let roster = self.roster()?;
        let cleared = capacity::clear(&self.settings, &roster, &args.account)?;
        let report = views::capacity::cleared_report(
            &self.settings,
            &roster,
            args.account,
            cleared,
            Reader::Session { host: &self.host() },
        )?;
        Ok(json::value(&report))
    }

    fn run(&self, args: RunToolArgs) -> Result<Value, ToolError> {
        let cwd = run_cwd(args.cwd, || self.roots())
            .map_err(|refusal| InvalidArguments::of("cwd", refusal.message_for(&self.host())))?;
        let roster = self.roster()?;
        let request = RunRequest {
            fallback: options::fallback_choice(args.fallback, args.no_fallback)?,
            cwd,
            agent: args.agent,
            model: args.model,
            effort: args.effort,
            access: Access::of(args.write),
            worktree: args.worktree,
            resume: args.resume,
            account: args.account,
            wait: args.wait,
        };
        let new_run = plan::plan(&roster, &self.settings, request)?;
        let task = plan::task(&args.task)?;
        // Taken before the run starts, so passing it to next_event catches
        // the run finishing, however soon. A log that can't be read has no
        // cursor to give, which doesn't stop the run; `next_event` says why.
        let cursor = events::latest(&self.settings).ok();
        let (record, dir) = heed(runs::start(&self.settings, new_run, &task))?;
        lock(&self.held).insert(record.id.clone());
        let host = self.host();
        let run = standing::started(&self.settings, record, &dir);
        let mut started = json::value(&RunView::new(&run, Reader::Session { host: &host }));
        if let Some(cursor) = cursor {
            json::set(&mut started, "cursor", cursor.to_string());
        }
        Ok(started)
    }

    /// The directories the host works in, as its MCP roots name them. Asked
    /// afresh each time, so a change of roots needs no tracking. Revision
    /// 2026-07-28 deprecates roots and would ask through an input_required
    /// result, but hosts speaking it (agy, Claude Code) still declare roots
    /// and agy answers a plain `roots/list`, so that's how it's asked in
    /// every revision.
    fn roots(&self) -> Roots {
        if !self.offers_roots.load(Ordering::SeqCst) {
            return Roots::NotOffered;
        }
        let id = json!(self.last_asked.fetch_add(1, Ordering::SeqCst).saturating_add(1));
        let (asker, answer) = mpsc::channel();
        lock(&self.asked).insert(id.to_string(), asker);
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": "roots/list" }));
        let answer = answer.recv_timeout(ROOTS_ANSWER);
        lock(&self.asked).remove(&id.to_string());
        let roots = match answer {
            Ok(answer) if json::at(&answer, &["result", "roots"]).is_array() => {
                json::at(&answer, &["result", "roots"]).clone()
            }
            Ok(answer) => {
                say(format_args!(
                    "brigade: {} didn't list its roots: {}\n",
                    self.host(),
                    json::at(&answer, &["error"])
                ));
                return Roots::Unlisted;
            }
            Err(_) => {
                say(format_args!("brigade: {} didn't list its roots in time\n", self.host()));
                return Roots::Unlisted;
            }
        };
        Roots::Listed(
            roots
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|root| root["uri"].as_str().and_then(file_path))
                .collect(),
        )
    }

    /// The run a call names.
    fn run_id(&self, given: &str) -> Result<RunId, InvalidArguments> {
        options::run_id(given, Reader::Session { host: &self.host() })
            .map_err(|problem| InvalidArguments::of("run", problem))
    }

    fn wait(&self, args: WaitToolArgs, id: &Value) -> Result<Value, ToolError> {
        let (_, dir) = RunDir::open(&self.settings, &self.run_id(&args.run)?)?;
        let timeout = Duration::from_secs(wait_secs(args.timeout));
        heed(dir.wait(Some(timeout), &|| self.should_stop(id)));
        let run = self.standing(&dir)?;
        Ok(json::value(&RunView::new(&run, Reader::Session { host: &self.host() })))
    }

    fn cancel(&self, args: CancelToolArgs) -> Result<Value, ToolError> {
        let run = self.run_id(&args.run)?;
        lock(&self.held).remove(&run);
        let (_, dir) = RunDir::open(&self.settings, &run)?;
        let cancelled = heed(dir.cancel(CancelReason::User, runs::CANCEL_GRACE))?;
        let run = self.standing(&dir)?;
        Ok(json::value(&CancelView {
            run: RunView::new(&run, Reader::Session { host: &self.host() }),
            cancel: CancelStatus::of(&cancelled, &run.state),
        }))
    }

    fn runs(&self, args: RunsToolArgs) -> Result<Value, ToolError> {
        let runs = standing::list_in(&self.settings, args.state)?;
        Ok(json::value(&views::run::rows(&runs)))
    }

    fn standing(&self, dir: &RunDir) -> Result<Standing, ToolError> {
        let run = standing(&self.settings, dir)?;
        run.warning.iter().for_each(warn);
        Ok(run)
    }

    fn hold_leases(&self) {
        while !self.closed.load(Ordering::SeqCst) {
            let held: Vec<RunId> = lock(&self.held).iter().cloned().collect();
            for run in held {
                if !hold(&self.settings, &run) {
                    lock(&self.held).remove(&run);
                }
            }
            std::thread::sleep(
                self.settings
                    .lease
                    .checked_div(3)
                    .map_or(LEASE_RENEWAL, |third| LEASE_RENEWAL.min(third)),
            );
        }
    }

    /// Brings the log's limit events up to date. A request for events reads
    /// the log only after this, so what it gets is never behind the limits
    /// `capacity` would show it. Returns the accounts whose state can't be
    /// read, which it can't say that of.
    fn reconcile(&self) -> Vec<Unreadable> {
        let mut reconciliation = lock(&self.reconciled);
        self.reconcile_with(&mut reconciliation);
        reconciliation.unreadable.clone()
    }

    /// The same for a request that is waiting and looks again: at most once a
    /// second however many of them wait.
    fn reconcile_if_due(&self) -> Vec<Unreadable> {
        let mut reconciliation = lock(&self.reconciled);
        if reconciliation.last.is_none_or(|at| at.elapsed() >= EVENT_POLL) {
            self.reconcile_with(&mut reconciliation);
        }
        reconciliation.unreadable.clone()
    }

    fn reconcile_with(&self, reconciliation: &mut Reconciliation) {
        reconciliation.last = Some(Instant::now());
        let result = self.roster().map_err(|e| e.to_string()).and_then(|roster| {
            let alive = |id: &RunId| runs::is_going(&self.settings, id);
            events::reconcile(&self.settings, &roster, At::new(self.settings.now(), &alive)).map_err(|e| e.to_string())
        });
        let (unreadable, errors) = match result {
            Ok(unreadable) => {
                let errors = unreadable.iter().map(|u| u.message(Reader::CommandLine)).collect();
                (unreadable, errors)
            }
            Err(error) => (Vec::new(), vec![error]),
        };
        reconciliation.unreadable = unreadable;
        for error in errors {
            if reconciliation.reported.insert(error.clone()) {
                say(format_args!("brigade: couldn't reconcile limit events: {error}\n"));
            }
        }
    }

    fn next_event(&self, args: NextEventToolArgs, id: &Value) -> Result<Value, ToolError> {
        let mut unreadable = self.reconcile();
        let host = self.host();
        let page = |events: &[Event], cursor: u64, truncated: bool, unreadable: &[Unreadable]| {
            let occurrences: Vec<Value> = events.iter().map(occurrence).collect();
            let mut reply = json!({
                "events": occurrences,
                "cursor": cursor.to_string(),
                "truncated": truncated,
            });
            if !unreadable.is_empty() {
                let accounts: Vec<Value> = unreadable
                    .iter()
                    .map(|u| json!({ "account": u.account, "message": u.message(Reader::Session { host: &host }) }))
                    .collect();
                json::set(&mut reply, "unreadable_accounts", json!(accounts));
            }
            reply
        };
        let Some(cursor) = args.cursor else {
            return Ok(page(&[], events::latest(&self.settings)?, false, &unreadable));
        };
        let cursor = parse_cursor(&cursor).map_err(|problem| InvalidArguments::of("cursor", problem))?;
        let (started, timeout) = (Instant::now(), Duration::from_secs(wait_secs(args.timeout)));
        loop {
            let found = events::after(&self.settings, cursor, None, MAX_EVENTS, None, self.settings.now())?;
            if !found.events.is_empty() || started.elapsed() >= timeout || self.should_stop(id) {
                return Ok(page(&found.events, found.next, found.truncated, &unreadable));
            }
            std::thread::sleep(EVENT_POLL);
            unreadable = self.reconcile_if_due();
        }
    }

    fn poll(&self, params: &Value) -> Result<Value, Failure> {
        let name = event_name(params)?;
        let Some(cursor) = params["cursor"].as_str() else {
            return Ok(json!({
                "events": [],
                "cursor": events::latest(&self.settings)?.to_string(),
                "truncated": false,
                "hasMore": false,
                "nextPollMs": NEXT_POLL_MS,
            }));
        };
        let cursor = parse_cursor(cursor).map_err(Failure::invalid)?;
        let max_events = params["maxEvents"]
            .as_u64()
            .map_or(MAX_EVENTS, |n| usize::try_from(n).unwrap_or(usize::MAX))
            .max(1);
        self.reconcile();
        let now = self.settings.now();
        let page = events::after(&self.settings, cursor, Some(name), max_events, max_age(params), now)?;
        let occurrences: Vec<Value> = page.events.iter().map(occurrence).collect();
        Ok(json!({
            "events": occurrences,
            "cursor": page.next.to_string(),
            "truncated": page.truncated,
            "hasMore": page.has_more,
            "nextPollMs": NEXT_POLL_MS,
        }))
    }

    /// Pushes events of one name as notifications until the client cancels the
    /// request or goes away.
    fn stream(&self, params: &Value, id: &Value) -> Result<(), Failure> {
        let name = event_name(params)?;
        let mut cursor = match params["cursor"].as_str() {
            Some(cursor) => parse_cursor(cursor).map_err(Failure::invalid)?,
            None => events::latest(&self.settings)?,
        };
        let (low, default, high) = HEARTBEAT_MS;
        let heartbeat_ms = params["heartbeatMs"].as_u64().unwrap_or(default).clamp(low, high);
        let meta = json!({ SUBSCRIPTION_ID: id });
        // A stream pushes every event there is, however many.
        let after = |cursor: u64, max_age: Option<Duration>| {
            self.reconcile_if_due();
            events::after(
                &self.settings,
                cursor,
                Some(name),
                usize::MAX,
                max_age,
                self.settings.now(),
            )
        };
        self.reconcile();
        let mut page = after(cursor, max_age(params))?;
        self.notify(
            "notifications/events/active",
            json!({
                "cursor": cursor.to_string(),
                "truncated": page.truncated,
                "heartbeatMs": heartbeat_ms,
                "_meta": meta,
            }),
        );
        let mut quiet_since = Instant::now();
        loop {
            if self.should_stop(id) {
                return Ok(());
            }
            for event in &page.events {
                let mut params = occurrence(event);
                json::set(&mut params, "cursor", event.id.to_string());
                json::set(&mut params, "_meta", meta.clone());
                self.notify("notifications/events/event", params);
                quiet_since = Instant::now();
            }
            // Every event up to here has been delivered or isn't this stream's.
            cursor = page.next;
            if quiet_since.elapsed() >= Duration::from_millis(heartbeat_ms) {
                self.notify(
                    "notifications/events/heartbeat",
                    json!({ "cursor": cursor.to_string(), "_meta": meta }),
                );
                quiet_since = Instant::now();
            }
            std::thread::sleep(EVENT_POLL);
            page = after(cursor, None)?;
        }
    }
}

/// Keeps a run alive though nobody waits on it, and says whether to go on
/// holding it. One whose worker died gets a thread of its own to be reaped
/// in: that can take longer than the other runs' leases last.
fn hold(settings: &Settings, run: &RunId) -> bool {
    let Ok((_, dir)) = RunDir::open(settings, run) else {
        return false;
    };
    let state = dir.state();
    let going = matches!(state, State::Running | State::Waiting);
    let lost = state == State::Lost;
    let run = run.clone();
    let keep = move || say_unkept(&run, dir.keep_alive(state));
    if lost {
        std::thread::spawn(keep);
    } else {
        keep();
    }
    going
}

fn say_unkept(run: &RunId, kept: Warned<(State, Option<KeepError>)>) {
    let (_, error) = heed(kept);
    match error {
        None => {}
        Some(KeepError::Lease(error)) => say(format_args!("brigade: couldn't renew run {run}'s lease: {error}\n")),
        Some(KeepError::Reap(error)) => say(format_args!(
            "brigade: couldn't reap run {run}, whose worker died: {error}\n"
        )),
        Some(KeepError::Log(error)) => warn(&Warning::OutcomeUnlogged(error)),
    }
}

/// Why a `run` that names no usable directory is refused.
#[derive(Debug, PartialEq)]
enum CwdRefusal {
    Relative(PathBuf),
    RootsNotOffered,
    RootsUnlisted,
    NoRoot,
    SeveralRoots(Vec<PathBuf>),
}

/// What the host said when asked for its roots.
enum Roots {
    NotOffered,
    /// It offers roots, and answered with an error or not in time.
    Unlisted,
    Listed(Vec<PathBuf>),
}

impl CwdRefusal {
    fn message_for(&self, host: &str) -> String {
        let give = "give the absolute path of the directory to run in";
        let instead = format!("without one, brigade runs in the one directory {host} names as an MCP root");
        match self {
            CwdRefusal::Relative(cwd) => format!("`{}` isn't an absolute path; {give}", cwd.display()),
            CwdRefusal::RootsNotOffered => format!("{give}; {instead}, and it doesn't offer roots"),
            CwdRefusal::RootsUnlisted => format!("{give}; {instead}, and it didn't list them when asked"),
            CwdRefusal::NoRoot => format!("{give}; {instead}, and it names none"),
            CwdRefusal::SeveralRoots(roots) => {
                let roots: Vec<String> = roots.iter().map(|root| root.display().to_string()).collect();
                format!("{give}; {instead}, and it names {}: {}", roots.len(), roots.join(", "))
            }
        }
    }
}

/// Where a run starts: the absolute `cwd` the call gives, or else the one
/// directory the host works in. Never the server's own directory, which is
/// wherever the host keeps its plugins.
fn run_cwd(given: Option<PathBuf>, roots: impl FnOnce() -> Roots) -> Result<PathBuf, CwdRefusal> {
    match given {
        Some(cwd) if cwd.is_absolute() => Ok(cwd),
        Some(cwd) => Err(CwdRefusal::Relative(cwd)),
        None => match roots() {
            Roots::NotOffered => Err(CwdRefusal::RootsNotOffered),
            Roots::Unlisted => Err(CwdRefusal::RootsUnlisted),
            Roots::Listed(roots) => match <[PathBuf; 1]>::try_from(roots) {
                Ok([root]) => Ok(root),
                Err(roots) if roots.is_empty() => Err(CwdRefusal::NoRoot),
                Err(roots) => Err(CwdRefusal::SeveralRoots(roots)),
            },
        },
    }
}

/// The path a root's `file://` URI names on this machine. MCP has roots be
/// file URIs; any other names no directory here.
fn file_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return None;
    }
    let mut bytes = Vec::with_capacity(path.len());
    let mut chars = path.bytes();
    while let Some(byte) = chars.next() {
        if byte == b'%' {
            let hex = [chars.next()?, chars.next()?];
            bytes.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            bytes.push(byte);
        }
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

fn server_info() -> Value {
    json!({ "name": "brigade", "version": env!("CARGO_PKG_VERSION") })
}

fn tool_result(value: Value, is_error: bool) -> Value {
    let text = json::pretty(&value);
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

fn parse_cursor(cursor: &str) -> Result<u64, String> {
    cursor
        .parse()
        .map_err(|_| format!("`{cursor}` isn't a cursor brigade gave"))
}

fn event_name(params: &Value) -> Result<EventName, Failure> {
    let name = params["name"].as_str().unwrap_or_default();
    let Some(event) = EventName::parse(name) else {
        return Err(Failure {
            code: UNKNOWN_EVENT,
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

fn occurrence(event: &Event) -> Value {
    json::value(&EventView::new(event))
}

fn tools() -> Vec<Value> {
    Tool::ALL.into_iter().map(Tool::schema).collect()
}

impl Tool {
    /// The tool as `tools/list` describes it. Its `inputSchema` lists the
    /// fields of the struct `call` reads its arguments into.
    fn schema(self) -> Value {
        let refresh = json!({
            "type": "boolean",
            "description": "First read every account's quotas from its harness, and the models each `models_url` \
                lists: free, but takes a few seconds",
        });
        let run = json!({ "type": "string", "description": "The run's id, as `run` or `runs` gave it" });
        let timeout = json!({
            "type": "integer",
            "minimum": 0,
            "maximum": LONGEST_WAIT_SECS,
            "description": format!("Seconds to wait, at most {LONGEST_WAIT_SECS} (the default)"),
        });
        let mut schema = match self {
            Tool::Agents => json!({
                "name": self,
                "title": "Agents",
                "description": format!(
                    "Every brigade agent, in `{}`: its `description` (what it is), what it's best for, its \
                     benchmark (an intelligence score, and the cost and minutes of one benchmark task), and its \
                     routes, each with the `product` it runs in there and its `state` ({}) and the \
                     quotas covering it. An agent's `free` is true when a run would start now: one of its routes \
                     is free, or they are all limited and one of its fallback's is free, and none of them, or of \
                     its fallback's, is unset_var. {} Start here \
                     to pick an agent for a task.",
                    AgentsReport::FIELDS.primary,
                    described_semicolon_list(&RouteStateView::described()),
                    described_companion_fields(&AgentsReport::FIELDS),
                ),
                "inputSchema": { "type": "object", "properties": { "refresh": refresh } },
                "annotations": { "readOnlyHint": true },
            }),
            Tool::Capacity => json!({
                "name": self,
                "title": "Capacity",
                "description": format!(
                    "Every account, in `{}`: its `state` ({}), its agents and what holds each back (a limit, \
                     or unset_var with the `var` it needs), runs going against its max_runs, its quotas, and in \
                     `other_limits` the limits on models no route uses, each with its `state` ({}) \
                     and `limit`: `model`, `since`, `message` or `quota`, and `until`, `retry_at` or `probe`. \
                     {}",
                    CapacityReport::FIELDS.primary,
                    described_semicolon_list(&AccountStateView::described()),
                    listing(&LimitHold::state_names(), "or"),
                    described_companion_fields(&CapacityReport::FIELDS),
                ),
                "inputSchema": { "type": "object", "properties": { "refresh": refresh } },
                "annotations": { "readOnlyHint": true },
            }),
            Tool::ClearLimits => json!({
                "name": self,
                "title": "Clear an account's limits",
                "description": "Forgets the limits and used-up quotas brigade recorded for an account, so runs \
                    start on it again. Call it only when the user asks (say, \
                    once credits are topped up) or when an error says the account's state can't be read, which \
                    it replaces: a limit that still holds ends the next run on it. Returns `cleared`, with the \
                    `account` and the `outcome`: forgot (with the number of `limits` and used-up `quotas` it \
                    forgot, and `used_up_window`) or replaced (the state brigade couldn't read, with its `file` \
                    and `error`); then every account in `accounts`, as `capacity` gives them.",
                "inputSchema": {
                    "type": "object",
                    "required": ["account"],
                    "properties": {
                        "account": { "type": "string", "description": "The account, as `capacity` names it" },
                    },
                },
                "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true },
            }),
            Tool::Run => json!({
                "name": self,
                "title": "Start a run",
                "description": "Hands a task to an agent and returns at once with the run's id and a `cursor`. \
                    Collect the reply with `wait`, or pass the cursor to `next_event` to hear when it finishes. The \
                    agent knows only what the task says, so write it for a colleague new to the work. Runs are \
                    read-only unless `write` is set. A run that hits a usage limit moves to another account \
                    offering the agent if there is one; once every one is limited, it hands the task to the agent's \
                    fallback, and without one it ends as limited and says when the limit resets. To continue a \
                    run's session, pass everything in its result's `follow_up` with the new `task`. A run that \
                    can't start comes back as an `error` with a `kind` and a `message`.",
                "inputSchema": {
                    "type": "object",
                    "required": ["agent", "task"],
                    "properties": {
                        "agent": { "type": "string", "description": "An agent's name, from `agents`" },
                        "task": { "type": "string", "description": "The whole task, as the agent should read it" },
                        "cwd": {
                            "type": "string",
                            "description": "Absolute path of the directory to run in. Leave it out only when the \
                                host names exactly one workspace directory as an MCP root, which the run then \
                                starts in",
                        },
                        "write": { "type": "boolean", "description": "Let the agent change files" },
                        "worktree": {
                            "type": "boolean",
                            "description": "With `write`, run in a new git worktree on branch brigade/<run id>; \
                                brigade commits the changes there. The run's `worktree` `state` is off_branch when \
                                the agent left its work where brigade can't put it on that branch, with the \
                                `commit` that has it",
                        },
                        "model": {
                            "type": "string",
                            "description": "A model id to use instead of the agent's own, passed to its harness as \
                                written",
                        },
                        "effort": {
                            "type": "string",
                            "enum": Effort::ALL.map(Effort::as_str),
                            "description": "Reasoning effort; defaults to the agent's roster effort, or else the \
                                harness's own default",
                        },
                        "resume": {
                            "type": "string",
                            "description": "A session a previous run gave, to continue it; pass the rest of that run's \
                                `follow_up` too",
                        },
                        "account": {
                            "type": "string",
                            "description": "Run on this account's route alone. A usage limit there still hands the \
                                task to the fallback, unless `no_fallback`",
                        },
                        "fallback": {
                            "type": "string",
                            "description": "An agent to take over once every route of this one hits a usage limit, \
                                in place of the roster's fallback",
                        },
                        "no_fallback": {
                            "type": "boolean",
                            "description": "Don't switch to the roster's fallback agent on a usage limit",
                        },
                        "wait": {
                            "type": "boolean",
                            "description": "Wait until one of its routes has capacity instead of ending as limited",
                        },
                    },
                },
            }),
            Tool::Wait => json!({
                "name": self,
                "title": "Wait for a run",
                "description": "Waits for a run to finish and returns its reply (`status` done, with `message`, \
                    `session` and `follow_up`, the `run` arguments that continue the session), or how it failed, \
                    was limited or cancelled. A run still going comes back with status running or waiting; call \
                    again.",
                "inputSchema": {
                    "type": "object",
                    "required": ["run"],
                    "properties": { "run": run, "timeout": timeout },
                },
                "annotations": { "readOnlyHint": true },
            }),
            Tool::Cancel => json!({
                "name": self,
                "title": "Cancel a run",
                "description": "Stops a run and everything its harness started. `cancel: \"still_stopping\"` \
                    means the run is still ending; `wait` gives its outcome.",
                "inputSchema": { "type": "object", "required": ["run"], "properties": { "run": run } },
                "annotations": { "destructiveHint": true },
            }),
            Tool::Runs => json!({
                "name": self,
                "title": "Runs",
                "description": format!(
                    "Every run brigade has kept ({} days' worth), oldest first, with its agent, account and state.",
                    runs::KEEP_RUNS.as_secs() / DAY_SECS
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "state": {
                            "type": "string",
                            "enum": RunStatus::ALL.map(RunStatus::as_str),
                            "description": format!("Only runs in this state. {}", described_states()),
                        },
                    },
                },
                "annotations": { "readOnlyHint": true },
            }),
            Tool::NextEvent => json!({
                "name": self,
                "title": "Next event",
                "description": "Waits for something to happen and returns it: run_finished (a run's state: done, \
                    failed, limited or cancelled), limit_hit (an account or model ran out of usage, or its limit \
                    changed, and when it lifts) or limit_lifted (it can take runs again). Pass the `cursor` from the \
                    last `run` or `next_event` result; without one, it returns a cursor for now at once. \
                    `truncated` means events after the cursor were dropped from the log before this call.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "cursor": {
                            "type": "string",
                            "description": "The cursor from the last `run` or `next_event` result",
                        },
                        "timeout": timeout,
                    },
                },
                "annotations": { "readOnlyHint": true },
            }),
        };
        // Every tool's arguments struct refuses names it doesn't have.
        if let Some(input) = schema.get_mut("inputSchema") {
            json::set(input, "additionalProperties", false);
        }
        schema
    }
}

/// Every state a run can be in and what it means.
fn described_states() -> String {
    RunStatus::ALL
        .map(|status| format!("`{status}`: {}.", status.described()))
        .join(" ")
}

/// Output states for a parenthetical list: `` `a`: ...; `b`: ...; or `c`: ... ``.
fn described_semicolon_list(states: &[Described]) -> String {
    let items: Vec<String> = states
        .iter()
        .map(|state| format!("`{}`: {}", state.name, state.meaning))
        .collect();
    match items.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{}; or {last}", rest.join("; ")),
    }
}

/// Sentences for a report's companion fields: `` `a` lists .... `b` lists .... ``.
fn described_companion_fields(fields: &ReportFields) -> String {
    fields
        .rest
        .iter()
        .map(|field| format!("`{}` lists {}.", field.name, field.described))
        .collect::<Vec<_>>()
        .join(" ")
}

fn event_types() -> Vec<Value> {
    EventName::ALL.into_iter().map(event_type).collect()
}

/// An event as `events/list` describes it. Its `payloadSchema` lists the
/// fields `views::event` gives the event.
fn event_type(name: EventName) -> Value {
    let model = json!({ "type": "string", "description": "The model it's on; absent when it's on the whole account" });
    let (description, payload) = match name {
        EventName::RunFinished => (
            "A run ended: done, failed, limited or cancelled. `wait` on it for the reply.",
            json!({
                "type": "object",
                "required": ["run", "agent", "account", "state"],
                "properties": {
                    "run": { "type": "string" },
                    "agent": { "type": "string" },
                    "account": { "type": "string" },
                    "state": { "type": "string", "enum": RunStatus::FINISHED.map(RunStatus::as_str) },
                },
            }),
        ),
        EventName::LimitHit => (
            "An account, or one model on it, ran out of usage. Runs there end as limited until it lifts: at its \
             reset time `until`; at `retry_at`, when its backoff runs out and one run may try it; or when run \
             `probe`, which is trying it, ends. Logged again when the limit changes before it lifts: a new reset \
             time or cause, a probe trying it, or a probe limited again, which doubles the backoff.",
            json!({
                "type": "object",
                "required": ["account"],
                "properties": {
                    "account": { "type": "string" },
                    "model": model,
                    "until": {
                        "type": "integer",
                        "description": "When it resets, in Unix seconds, as the harness said",
                    },
                    "retry_at": {
                        "type": "integer",
                        "description": "With no reset time from the harness, when its backoff runs out and one run \
                            may try it, in Unix seconds",
                    },
                    "probe": {
                        "type": "string",
                        "description": "The run trying it now that its backoff ran out; the rest wait until it \
                            ends",
                    },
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
            }),
        ),
        EventName::LimitLifted => (
            "A limit reset, was cleared, or its backoff ran out so one run may try it: the account or model takes \
             runs again. A run that then probes the limit brings a new limit_hit.",
            json!({
                "type": "object",
                "required": ["account"],
                "properties": { "account": { "type": "string" }, "model": model },
            }),
        ),
    };
    json!({
        "name": name.as_str(),
        "description": description,
        "delivery": ["poll", "push"],
        "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
        "payloadSchema": payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Kind;
    use crate::limits::{Cause, Lifts, Scope, UsedUp, Window};
    use crate::views::event::EventDataView;
    use crate::views::run::FollowUpView;
    use std::path::Path;

    fn keys(object: &Value) -> BTreeSet<&str> {
        object
            .as_object()
            .unwrap_or_else(|| panic!("not an object: {object}"))
            .keys()
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn a_wait_longer_than_a_tool_call_may_take_is_cut_to_the_limit() {
        assert_eq!(wait_secs(Some(600)), LONGEST_WAIT_SECS);
        assert_eq!(wait_secs(Some(5)), 5);
        assert_eq!(
            wait_secs(None),
            LONGEST_WAIT_SECS,
            "a call that names none waits as long as it may"
        );
    }

    #[test]
    fn a_request_that_panics_leaves_its_locks_to_the_others() {
        let held = Mutex::new(1);
        std::thread::scope(|scope| {
            let panicked = scope.spawn(|| {
                let _held = lock(&held);
                panic!("a request failed");
            });
            assert!(panicked.join().is_err());
        });
        assert_eq!(*lock(&held), 1);
    }

    #[test]
    fn a_root_is_the_local_path_its_file_uri_names() {
        let path = |uri: &str| file_path(uri).map(|path| path.display().to_string());
        assert_eq!(path("file:///home/me/my%20repo").as_deref(), Some("/home/me/my repo"));
        assert_eq!(path("file://localhost/work").as_deref(), Some("/work"));
        assert_eq!(path("file://server/share"), None, "on another machine");
        assert_eq!(path("https://example.com/work"), None);
        assert_eq!(path("file:///work%2"), None, "a broken escape");
    }

    /// The tool's arguments with every one of them given.
    fn every_argument(tool: Tool) -> Value {
        let run = || "sol-000001".to_string();
        match tool {
            Tool::Agents | Tool::Capacity => json::value(&RefreshToolArgs { refresh: true }),
            Tool::ClearLimits => json::value(&ClearLimitsToolArgs {
                account: "codex".into(),
            }),
            Tool::Run => json::value(&RunToolArgs {
                agent: "sol".into(),
                task: "go".into(),
                cwd: Some("/work".into()),
                write: true,
                worktree: true,
                model: Some("example-model-30b".into()),
                effort: Some(Effort::High),
                resume: Some("session-1".into()),
                account: Some("codex".into()),
                fallback: Some("opus".into()),
                no_fallback: true,
                wait: true,
            }),
            Tool::Wait => json::value(&WaitToolArgs {
                run: run(),
                timeout: Some(5),
            }),
            Tool::Cancel => json::value(&CancelToolArgs { run: run() }),
            Tool::Runs => json::value(&RunsToolArgs {
                state: Some(RunStatus::Running),
            }),
            Tool::NextEvent => json::value(&NextEventToolArgs {
                cursor: Some("7".into()),
                timeout: Some(5),
            }),
        }
    }

    fn takes(tool: Tool, given: &Value) -> bool {
        match tool {
            Tool::Agents | Tool::Capacity => arguments::<RefreshToolArgs>(given).is_ok(),
            Tool::ClearLimits => arguments::<ClearLimitsToolArgs>(given).is_ok(),
            Tool::Run => arguments::<RunToolArgs>(given).is_ok(),
            Tool::Wait => arguments::<WaitToolArgs>(given).is_ok(),
            Tool::Cancel => arguments::<CancelToolArgs>(given).is_ok(),
            Tool::Runs => arguments::<RunsToolArgs>(given).is_ok(),
            Tool::NextEvent => arguments::<NextEventToolArgs>(given).is_ok(),
        }
    }

    #[test]
    fn each_tools_schema_lists_exactly_the_arguments_it_takes() {
        for tool in Tool::ALL {
            let schema = tool.schema();
            let input = &schema["inputSchema"];
            let every = every_argument(tool);
            assert_eq!(keys(&input["properties"]), keys(&every), "{tool:?}");
            assert!(takes(tool, &every), "{tool:?} doesn't take what its schema lists");

            let required: Vec<&str> = input["required"]
                .as_array()
                .map(|names| names.iter().map(|name| name.as_str().unwrap()).collect())
                .unwrap_or_default();
            let mut only_required = every.clone();
            only_required
                .as_object_mut()
                .unwrap()
                .retain(|name, _| required.contains(&name.as_str()));
            assert!(
                takes(tool, &only_required),
                "{tool:?} needs more than its schema requires"
            );
            for name in required {
                let mut without = only_required.clone();
                without.as_object_mut().unwrap().remove(name);
                assert!(
                    !takes(tool, &without),
                    "{tool:?} doesn't need `{name}`, which its schema requires"
                );
            }
        }
    }

    #[test]
    fn a_follow_up_and_a_task_are_a_call_the_run_tool_takes() {
        let follow_up = json::value(&FollowUpView {
            agent: "sol",
            account: "codex",
            resume: "session-1",
            cwd: Path::new("/work"),
            model: Some("example-model-30b"),
            effort: Some(Effort::High.as_str()),
            write: true,
        });
        let schema = Tool::Run.schema();
        let listed = keys(&schema["inputSchema"]["properties"]);
        assert!(keys(&follow_up).is_subset(&listed), "{follow_up}");

        let mut call = follow_up.clone();
        json::set(&mut call, "task", "go on");
        let Ok(args) = arguments::<RunToolArgs>(&call) else {
            panic!("refused {call}");
        };
        let read = json::value(&args);
        for name in keys(&call) {
            assert_eq!(read[name], call[name], "`{name}`");
        }
    }

    #[test]
    fn every_tool_argument_is_described_and_the_schema_refuses_the_rest() {
        for tool in Tool::ALL {
            let input = &tool.schema()["inputSchema"];
            for (name, property) in input["properties"].as_object().unwrap() {
                let described = property["description"].as_str().unwrap_or_default();
                assert!(!described.is_empty(), "{tool:?}'s `{name}` has no description");
            }
            assert_eq!(input["additionalProperties"], false, "{tool:?}");
            let mut more = every_argument(tool);
            more["unlisted"] = json!(true);
            assert!(!takes(tool, &more), "{tool:?} takes an argument its schema refuses");
        }
    }

    #[test]
    fn an_argument_of_the_wrong_type_is_named_in_the_refusal() {
        let refusal = |given: Value| match arguments::<WaitToolArgs>(&given) {
            Err(ToolError(error)) => (error.kind(), error.message(Reader::Session { host: "Codex" })),
            Ok(_) => panic!("took {given}"),
        };
        let wait = |timeout: Value| json!({ "run": "sol-000001", "timeout": timeout });
        assert_eq!(
            refusal(wait(json!(-1))),
            (
                "invalid_arguments",
                "`timeout`: invalid value: integer `-1`, expected a whole number of seconds".into()
            )
        );
        assert_eq!(
            refusal(wait(json!(1.5))).1,
            "`timeout`: invalid type: floating point `1.5`, expected a whole number of seconds"
        );
        assert_eq!(
            refusal(json!({ "run": 7 })).1,
            "`run`: invalid type: integer `7`, expected a string"
        );
        let run = json!({ "agent": "sol", "task": "go", "write": "true" });
        match arguments::<RunToolArgs>(&run) {
            Err(ToolError(error)) => assert_eq!(
                error.message(Reader::Session { host: "Codex" }),
                "`write`: invalid type: string \"true\", expected a boolean"
            ),
            Ok(_) => panic!("took a string for a boolean"),
        }
    }

    /// The refusal of a call whose `argument` is `given`, or None when the
    /// tool takes it.
    fn refusal_of<T: DeserializeOwned>(required: Value, argument: &str, given: Value) -> Option<String> {
        let mut call = required;
        json::set(&mut call, argument, given);
        match arguments::<T>(&call) {
            Ok(_) => None,
            Err(ToolError(error)) => Some(error.message(Reader::Session { host: "Codex" })),
        }
    }

    #[test]
    fn an_effort_or_state_that_isnt_one_is_refused_with_the_ones_there_are() {
        let effort = |given| refusal_of::<RunToolArgs>(json!({ "agent": "sol", "task": "go" }), "effort", given);
        let state = |given| refusal_of::<RunsToolArgs>(json!({}), "state", given);
        for effort in [json!("low"), json!(""), json!(null)].map(effort) {
            assert_eq!(effort, None);
        }
        for state in [json!("lost"), json!(""), json!(null)].map(state) {
            assert_eq!(state, None);
        }
        assert_eq!(
            effort(json!("extreme")).unwrap(),
            "`effort`: unknown variant `extreme`, expected one of `low`, `medium`, `high`, `xhigh`, `max`, `ultra`"
        );
        assert_eq!(
            state(json!("Done")).unwrap(),
            "`state`: unknown variant `Done`, expected one of `waiting`, `running`, `done`, `failed`, `limited`, \
             `cancelled`, `lost`"
        );
        for (given, problem) in [
            (json!(3), "invalid type: integer `3`, expected string or map"),
            (json!(-3), "invalid type: integer `-3`, expected string or map"),
            (json!(1.5), "invalid type: floating point `1.5`, expected string or map"),
            (json!(true), "invalid type: boolean `true`, expected string or map"),
            (json!(["low"]), "invalid type: sequence, expected string or map"),
            (json!({}), "invalid value: map, expected map with a single key"),
        ] {
            assert_eq!(effort(given.clone()).unwrap(), format!("`effort`: {problem}"));
            assert_eq!(state(given).unwrap(), format!("`state`: {problem}"));
        }
    }

    /// Events of one name that between them have every field it can have.
    fn events_named(name: EventName) -> Vec<Kind> {
        let on_a_model = || Scope::Model("example-model-30b".into());
        match name {
            EventName::RunFinished => vec![Kind::RunFinished {
                run: RunId::parse("sol-000001").unwrap(),
                agent: "sol".into(),
                account: "codex".into(),
                state: RunStatus::Done,
            }],
            EventName::LimitHit => vec![
                Kind::LimitHit {
                    account: "agy".into(),
                    scope: on_a_model(),
                    lifts: Lifts::Until(9_000),
                    cause: Cause::Message("out of usage".into()),
                },
                Kind::LimitHit {
                    account: "agy".into(),
                    scope: on_a_model(),
                    lifts: Lifts::Probe(RunId::parse("neon-000001").unwrap()),
                    cause: Cause::Message("out of usage".into()),
                },
                Kind::LimitHit {
                    account: "agy".into(),
                    scope: Scope::Account,
                    lifts: Lifts::RetryAt(2_800),
                    cause: Cause::Quota(UsedUp {
                        name: "example quota".into(),
                        window: Window::Minutes(300),
                    }),
                },
            ],
            EventName::LimitLifted => vec![
                Kind::LimitLifted {
                    account: "agy".into(),
                    scope: on_a_model(),
                },
                Kind::LimitLifted {
                    account: "agy".into(),
                    scope: Scope::Account,
                },
            ],
        }
    }

    #[test]
    fn each_events_payload_schema_lists_the_fields_the_event_has() {
        for name in EventName::ALL {
            let schema = event_type(name);
            let payload = &schema["payloadSchema"];
            let data: Vec<Value> = events_named(name)
                .iter()
                .map(|kind| {
                    assert_eq!(kind.name(), name);
                    json::value(&EventDataView::of(kind))
                })
                .collect();
            let had: BTreeSet<&str> = data.iter().flat_map(keys).collect();
            assert_eq!(keys(&payload["properties"]), had, "{name:?}");
            for required in payload["required"].as_array().unwrap() {
                let required = required.as_str().unwrap();
                assert!(
                    data.iter().all(|data| data.get(required).is_some()),
                    "not every {name:?} has `{required}`"
                );
            }
        }
    }
}
