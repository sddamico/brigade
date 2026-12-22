//! A model server on localhost that speaks the three APIs the built-in
//! harnesses call: Anthropic's Messages, OpenAI's Responses and Gemini's
//! streamGenerateContent. It plays a script, one step per model request.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// In every task, so a request a harness makes for itself, such as one that
/// titles the session, doesn't take a step of the script.
pub const TASK: &str = "BRIGADE-HARNESS-TEST";

/// How long after a limited request the mock's usage limit resets.
pub const RESETS_IN: u64 = 2 * 60 * 60;

#[derive(Clone)]
pub enum Step {
    Say(&'static str),
    /// A call to one of the harness's tools, by the name and arguments it has
    /// there. Codex takes its tools as JavaScript, in `Codex`.
    Call(&'static str, Value),
    Codex(String),
    /// The account is out of usage.
    Limit,
    /// The request itself is refused, with this message.
    Refuse(&'static str),
}

pub struct Mock {
    pub url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Mock {
    /// Plays `script`, whose last step answers every request after it too.
    pub fn play(script: Vec<Step>) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (script, seen) = (script.clone(), Arc::clone(&seen));
                // A harness that hangs up early is the test's to report.
                std::thread::spawn(move || {
                    let _ = answer(stream, &script, &seen);
                });
            }
        });
        Mock { url, requests }
    }

    /// The model requests that took a step, in order.
    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

fn answer(stream: TcpStream, script: &[Step], seen: &Mutex<Vec<Value>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split_whitespace().nth(1).unwrap_or_default().to_string();
    let mut length = 0;
    loop {
        line.clear();
        reader.read_line(&mut line)?;
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let mut body: Value = serde_json::from_slice(&body).unwrap_or_default();
    // Gemini's API has the model in the path alone.
    if let (Some(fields), Some((_, model))) = (body.as_object_mut(), path.split_once("/models/")) {
        fields.insert("model".into(), model.split(':').next().into());
    }

    let reply = match api(&path) {
        None => Reply::json(200, json!({"data": [], "models": []})),
        Some(api) => {
            let step = if body.to_string().contains(TASK) {
                let mut seen = seen.lock().unwrap();
                seen.push(body.clone());
                script[(seen.len() - 1).min(script.len() - 1)].clone()
            } else {
                Step::Say("ok")
            };
            api(&step, &body)
        }
    };
    let mut stream = reader.into_inner();
    write!(
        stream,
        "HTTP/1.1 {} Mock\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n",
        reply.status,
        reply.content_type,
        reply.body.len()
    )?;
    for (name, value) in reply.headers {
        write!(stream, "{name}: {value}\r\n")?;
    }
    write!(stream, "\r\n{}", reply.body)
}

type Api = fn(&Step, &Value) -> Reply;

fn api(path: &str) -> Option<Api> {
    let path = path.split('?').next().unwrap_or_default();
    if path.ends_with("/v1/messages") {
        Some(messages)
    } else if path.ends_with("/responses") {
        Some(responses)
    } else if path.ends_with(":streamGenerateContent") {
        Some(generate_content)
    } else {
        None
    }
}

struct Reply {
    status: u16,
    content_type: &'static str,
    headers: Vec<(&'static str, String)>,
    body: String,
}

impl Reply {
    fn json(status: u16, body: Value) -> Reply {
        Reply {
            status,
            content_type: "application/json",
            headers: Vec::new(),
            body: body.to_string(),
        }
    }

    /// Server-sent events, each named by its `type` when it has one.
    fn events(events: &[Value]) -> Reply {
        let body = events
            .iter()
            .map(|event| match event["type"].as_str() {
                Some(name) => format!("event: {name}\ndata: {event}\n\n"),
                None => format!("data: {event}\n\n"),
            })
            .collect();
        Reply {
            status: 200,
            content_type: "text/event-stream",
            headers: Vec::new(),
            body,
        }
    }
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn messages(step: &Step, request: &Value) -> Reply {
    let (block, delta, stop) = match step {
        Step::Say(text) => (
            json!({"type": "text", "text": ""}),
            json!({"type": "text_delta", "text": text}),
            "end_turn",
        ),
        Step::Call(name, input) => (
            json!({"type": "tool_use", "id": format!("toolu_{}", request["messages"].as_array().map_or(0, Vec::len)),
                   "name": name, "input": {}}),
            json!({"type": "input_json_delta", "partial_json": input.to_string()}),
            "tool_use",
        ),
        Step::Limit => {
            let reset = (now() + RESETS_IN).to_string();
            let mut reply = Reply::json(
                429,
                json!({"type": "error", "error": {"type": "rate_limit_error", "message": "limited"}}),
            );
            reply.headers = vec![
                ("anthropic-ratelimit-unified-status", "rejected".into()),
                ("anthropic-ratelimit-unified-representative-claim", "five_hour".into()),
                ("anthropic-ratelimit-unified-reset", reset.clone()),
                ("anthropic-ratelimit-unified-5h-status", "rejected".into()),
                ("anthropic-ratelimit-unified-5h-reset", reset),
                ("anthropic-ratelimit-unified-5h-utilization", "1.0".into()),
                ("anthropic-ratelimit-unified-overage-status", "rejected".into()),
            ];
            return reply;
        }
        Step::Refuse(message) => {
            return Reply::json(
                400,
                json!({"type": "error", "error": {"type": "invalid_request_error", "message": message}}),
            );
        }
        Step::Codex(_) => panic!("a Codex step in a Claude Code script"),
    };
    Reply::events(&[
        json!({"type": "message_start", "message": {
            "id": "msg_mock", "type": "message", "role": "assistant", "model": request["model"], "content": [],
            "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": block}),
        json!({"type": "content_block_delta", "index": 0, "delta": delta}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null},
               "usage": {"output_tokens": 1}}),
        json!({"type": "message_stop"}),
    ])
}

fn responses(step: &Step, request: &Value) -> Reply {
    let turn = request["input"].as_array().map_or(0, Vec::len);
    let item = match step {
        Step::Say(text) => json!({"type": "message", "role": "assistant", "id": format!("msg_{turn}"),
                                  "content": [{"type": "output_text", "text": text}]}),
        Step::Codex(script) => json!({"type": "custom_tool_call", "id": format!("ctc_{turn}"),
                                      "call_id": format!("call_{turn}"), "name": "exec", "input": script}),
        Step::Limit => {
            return Reply::json(
                429,
                json!({"error": {"type": "usage_limit_reached", "message": "limited", "plan_type": "pro",
                                 "resets_at": now() + RESETS_IN}}),
            );
        }
        Step::Refuse(message) => {
            return Reply::json(
                400,
                json!({"error": {"type": "invalid_request_error", "message": message}}),
            );
        }
        Step::Call(..) => panic!("Codex takes its tool calls as Step::Codex"),
    };
    Reply::events(&[
        json!({"type": "response.created", "response": {"id": "resp_mock"}}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {"id": "resp_mock", "usage": {
            "input_tokens": 1, "input_tokens_details": null, "output_tokens": 1, "output_tokens_details": null,
            "total_tokens": 2}}}),
    ])
}

fn generate_content(step: &Step, _request: &Value) -> Reply {
    let part = match step {
        Step::Say(text) => json!({"text": text}),
        Step::Call(name, args) => json!({"functionCall": {"name": name, "args": args}}),
        Step::Limit => {
            // A daily quota: agy retries a limit that says it lifts soon.
            return Reply::json(
                429,
                json!({"error": {"code": 429, "status": "RESOURCE_EXHAUSTED",
                    "message": "You exceeded your current quota.",
                    "details": [
                        {"@type": "type.googleapis.com/google.rpc.QuotaFailure", "violations": [
                            {"quotaId": "GenerateRequestsPerDayPerProjectPerModel"}]},
                        {"@type": "type.googleapis.com/google.rpc.RetryInfo",
                         "retryDelay": format!("{RESETS_IN}s")}]}}),
            );
        }
        Step::Refuse(message) => {
            return Reply::json(
                400,
                json!({"error": {"code": 400, "status": "INVALID_ARGUMENT", "message": message}}),
            );
        }
        Step::Codex(_) => panic!("a Codex step in an agy script"),
    };
    Reply::events(&[json!({
        "candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP", "index": 0}],
        "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2}})])
}
