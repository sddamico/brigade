//! brigade's tools: what each takes, how `tools/list` describes it, and the
//! backend calls it makes, which are the ones its command makes.

use super::connection::{Failure, Request};
use super::events::{Events, NextEventError};
use super::held::Held;
use super::host::Host;
use crate::options;
use crate::output::{heed, warn};
use crate::views;
use crate::views::capacity::{
    AccountStateView, AgentsReport, CapacityReport, Described, LimitHold, ReportFields, RouteStateView,
};
use crate::views::run::{CancelStatus, CancelView, RunView};
use crate::wording::{Kinded, Reader};
use brigade_backend::capacity::{self, RefreshFailure};
use brigade_backend::events;
use brigade_backend::json;
use brigade_backend::plan::{self, RunRequest};
use brigade_backend::roster_file::{self, LoadError};
use brigade_backend::runs::{self, CancelReason, RunDir};
use brigade_backend::settings::Settings;
use brigade_backend::standing::{self, Standing, standing};
use brigade_backend::time::DAY_SECS;
use brigade_domain::access::Access;
use brigade_domain::effort::Effort;
use brigade_domain::roster::Roster;
use brigade_domain::run_id::RunId;
use brigade_domain::run_status::RunStatus;
use brigade_domain::words::listing;
use serde::de::value::StrDeserializer;
use serde::de::{DeserializeOwned, EnumAccess, Error as _, Unexpected, VariantAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

/// The longest one tool call waits. Codex gives an MCP tool call 60 seconds by
/// default.
const LONGEST_WAIT_SECS: u64 = 50;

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

/// A `tools/call` request, with what the tools read and change.
pub(super) struct Call<'a> {
    pub(super) settings: &'a Settings,
    pub(super) host: &'a Host,
    pub(super) held: &'a Held,
    pub(super) events: &'a Events,
    pub(super) request: &'a Request,
}

impl Call<'_> {
    pub(super) fn answer(&self) -> Result<Value, Failure> {
        let params = &self.request.params;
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
            Tool::Wait => arguments(&given).and_then(|args| self.wait(args)),
            Tool::Cancel => arguments(&given).and_then(|args| self.cancel(args)),
            Tool::Runs => arguments(&given).and_then(|args| self.runs(args)),
            Tool::NextEvent => arguments(&given).and_then(|args| self.next_event(args)),
        };
        Ok(match done {
            Ok(value) => tool_result(value, false),
            Err(ToolError(error)) => {
                let message = error.message(Reader::Session {
                    host: &self.host.name(),
                });
                tool_result(json!({ "error": { "kind": error.kind(), "message": message } }), true)
            }
        })
    }

    fn roster(&self) -> Result<Roster, LoadError> {
        roster_file::load(&self.settings.roster_file)
    }

    /// What a refresh, if the call asks for one, couldn't read. It's let finish
    /// even once the session closes, as a request that was read is answered.
    fn refreshed(&self, roster: &Roster, args: RefreshToolArgs) -> Vec<RefreshFailure> {
        args.refresh
            .then(|| capacity::refresh(self.settings, roster, self.settings.now(), &|| false))
            .flatten()
            .unwrap_or_default()
    }

    fn agents(&self, args: RefreshToolArgs) -> Result<Value, ToolError> {
        let host = self.host.name();
        let roster = self.roster()?;
        let report = views::capacity::agents_report(
            self.settings,
            &roster,
            self.refreshed(&roster, args),
            Reader::Session { host: &host },
        )?;
        Ok(json::value(&report))
    }

    fn capacity(&self, args: RefreshToolArgs) -> Result<Value, ToolError> {
        let host = self.host.name();
        let roster = self.roster()?;
        let report = views::capacity::capacity_report(
            self.settings,
            &roster,
            self.refreshed(&roster, args),
            Reader::Session { host: &host },
        )?;
        Ok(json::value(&report))
    }

    fn clear_limits(&self, args: ClearLimitsToolArgs) -> Result<Value, ToolError> {
        let roster = self.roster()?;
        let cleared = capacity::clear(self.settings, &roster, &args.account)?;
        let report = views::capacity::cleared_report(
            self.settings,
            &roster,
            args.account,
            cleared,
            Reader::Session {
                host: &self.host.name(),
            },
        )?;
        Ok(json::value(&report))
    }

    fn run(&self, args: RunToolArgs) -> Result<Value, ToolError> {
        let cwd = self
            .host
            .run_cwd(args.cwd, self.request)
            .map_err(|refusal| InvalidArguments::of("cwd", refusal.message_for(&self.host.name())))?;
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
        let new_run = plan::plan(&roster, self.settings, request)?;
        let task = plan::task(&args.task)?;
        // Taken before the run starts, so passing it to next_event catches
        // the run finishing, however soon. A log that can't be read has no
        // cursor to give, which doesn't stop the run; `next_event` says why.
        let cursor = events::latest(self.settings).ok();
        let (record, dir) = heed(runs::start(self.settings, new_run, &task))?;
        self.held.add(record.id.clone());
        let host = self.host.name();
        let run = standing::started(self.settings, record, &dir);
        let mut started = json::value(&RunView::new(&run, Reader::Session { host: &host }));
        if let Some(cursor) = cursor {
            json::set(&mut started, "cursor", cursor.to_string());
        }
        Ok(started)
    }

    /// The run a call names.
    fn run_id(&self, given: &str) -> Result<RunId, InvalidArguments> {
        options::run_id(
            given,
            Reader::Session {
                host: &self.host.name(),
            },
        )
        .map_err(|problem| InvalidArguments::of("run", problem))
    }

    fn wait(&self, args: WaitToolArgs) -> Result<Value, ToolError> {
        let (_, dir) = RunDir::open(self.settings, &self.run_id(&args.run)?)?;
        let timeout = Duration::from_secs(wait_secs(args.timeout));
        heed(dir.wait(Some(timeout), &|| self.request.should_stop()));
        let run = self.standing(&dir)?;
        Ok(json::value(&RunView::new(
            &run,
            Reader::Session {
                host: &self.host.name(),
            },
        )))
    }

    fn cancel(&self, args: CancelToolArgs) -> Result<Value, ToolError> {
        let run = self.run_id(&args.run)?;
        self.held.let_go(&run);
        let (_, dir) = RunDir::open(self.settings, &run)?;
        let cancelled = heed(dir.cancel(CancelReason::User, runs::CANCEL_GRACE))?;
        let run = self.standing(&dir)?;
        Ok(json::value(&CancelView {
            run: RunView::new(
                &run,
                Reader::Session {
                    host: &self.host.name(),
                },
            ),
            cancel: CancelStatus::of(&cancelled, &run.state),
        }))
    }

    fn runs(&self, args: RunsToolArgs) -> Result<Value, ToolError> {
        let runs = standing::list_in(self.settings, args.state)?;
        Ok(json::value(&views::run::rows(&runs)))
    }

    fn next_event(&self, args: NextEventToolArgs) -> Result<Value, ToolError> {
        let within = Duration::from_secs(wait_secs(args.timeout));
        let reader = Reader::Session {
            host: &self.host.name(),
        };
        self.events
            .next(args.cursor.as_deref(), within, reader, self.request)
            .map_err(|error| match error {
                NextEventError::Cursor(problem) => InvalidArguments::of("cursor", problem).into(),
                NextEventError::Log(error) => error.into(),
            })
    }

    fn standing(&self, dir: &RunDir) -> Result<Standing, ToolError> {
        let run = standing(self.settings, dir)?;
        run.warning.iter().for_each(warn);
        Ok(run)
    }
}

/// The answer is on one line, since a host may cut a long one short or keep it
/// from its model: agy puts one of about 10 KB in a file instead.
fn tool_result(value: Value, is_error: bool) -> Value {
    let text = json::compact(&value);
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

/// Every tool, as `tools/list` gives them.
pub(super) fn list() -> Vec<Value> {
    Tool::ALL.into_iter().map(Tool::schema).collect()
}

impl Tool {
    /// The tool as `tools/list` describes it. Its `inputSchema` lists the
    /// fields of the struct `Call` reads its arguments into.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::keys;
    use crate::views::run::FollowUpView;
    use std::path::Path;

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
}
