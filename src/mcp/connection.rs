//! JSON-RPC as MCP speaks it on stdio, a message to a line: it reads requests,
//! has each answered in a thread of its own, takes cancellations, and asks the
//! other end things in turn. What the requests mean is its caller's to say.

use super::lock;
use brigade_backend::json;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

const PARSE_ERROR: i64 = -32700;
pub(super) const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;

/// A JSON-RPC error.
pub(super) struct Failure {
    pub(super) code: i64,
    pub(super) message: String,
    pub(super) data: Option<Value>,
}

impl Failure {
    pub(super) fn new(code: i64, message: impl Into<String>) -> Failure {
        Failure {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub(super) fn invalid(message: impl Into<String>) -> Failure {
        Failure::new(INVALID_PARAMS, message)
    }

    pub(super) fn internal(message: impl Into<String>) -> Failure {
        Failure::new(INTERNAL_ERROR, message)
    }
}

pub(super) struct Connection {
    out: Mutex<Box<dyn Write + Send>>,
    /// Requests the client cancelled, by their id.
    cancelled: Mutex<HashSet<String>>,
    closed: AtomicBool,
    /// The requests this end sent the client and awaits answers to, by id.
    asked: Mutex<HashMap<String, mpsc::Sender<Value>>>,
    last_asked: AtomicU64,
}

impl Connection {
    pub(super) fn new(out: impl Write + Send + 'static) -> Connection {
        Connection {
            out: Mutex::new(Box::new(out)),
            cancelled: Mutex::default(),
            closed: AtomicBool::new(false),
            asked: Mutex::default(),
            last_asked: AtomicU64::new(0),
        }
    }

    /// Reads `input` to its end, answering each request with what `handle`
    /// makes of it: a result, or None for one answered by notifications alone.
    /// Returns once every request has ended, with how many it saw end without
    /// an answer because their thread panicked.
    pub(super) fn serve(
        self: &Arc<Self>,
        input: impl BufRead,
        handle: impl Fn(&Request) -> Result<Option<Value>, Failure> + Send + Sync + 'static,
    ) -> usize {
        let handle = Arc::new(handle);
        let mut requests: Vec<JoinHandle<()>> = Vec::new();
        for line in input.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(&line) {
                Ok(message) => {
                    requests.retain(|request| !request.is_finished());
                    requests.extend(self.receive(message).map(|request| {
                        let handle = Arc::clone(&handle);
                        std::thread::spawn(move || {
                            let reply = handle(&request);
                            request.answer(reply);
                        })
                    }));
                }
                Err(error) => self.send(json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": PARSE_ERROR, "message": format!("not JSON: {error}") },
                })),
            }
        }
        // A client may send its requests and close its end at once. Each
        // request read is answered, and the ones that wait stop waiting.
        self.closed.store(true, Ordering::SeqCst);
        lock(&self.asked).clear();
        requests.into_iter().filter_map(|request| request.join().err()).count()
    }

    /// Whether the client closed the session.
    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn send(&self, message: Value) {
        let mut out = lock(&self.out);
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a client that has gone closes its end too, which ends the session"
        )]
        let _ = writeln!(out, "{message}").and_then(|()| out.flush());
    }

    /// The request in `message`, unless it's an answer or a notification,
    /// which it takes.
    fn receive(self: &Arc<Self>, message: Value) -> Option<Request> {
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
        Some(Request {
            connection: Arc::clone(self),
            id,
            method,
            params,
        })
    }
}

/// A request from the client, and what answering one may take of the
/// connection it came on.
pub(super) struct Request {
    connection: Arc<Connection>,
    id: Value,
    pub(super) method: String,
    pub(super) params: Value,
}

impl Request {
    pub(super) fn id(&self) -> &Value {
        &self.id
    }

    /// Whether to stop waiting: the client cancelled the request, or closed
    /// the session.
    pub(super) fn should_stop(&self) -> bool {
        self.is_cancelled() || self.connection.is_closed()
    }

    pub(super) fn notify(&self, method: &str, params: Value) {
        self.connection
            .send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// The client's answer to a request for `method`, whether a result or an
    /// error, or None when it hasn't come `within` that long or the session
    /// closed first.
    pub(super) fn ask(&self, method: &str, within: Duration) -> Option<Value> {
        let connection = &self.connection;
        let id = json!(connection.last_asked.fetch_add(1, Ordering::SeqCst).saturating_add(1));
        let (asker, answer) = mpsc::channel();
        lock(&connection.asked).insert(id.to_string(), asker);
        connection.send(json!({ "jsonrpc": "2.0", "id": id, "method": method }));
        let answer = answer.recv_timeout(within);
        lock(&connection.asked).remove(&id.to_string());
        answer.ok()
    }

    /// Whether the client cancelled the request, which then gets no answer.
    fn is_cancelled(&self) -> bool {
        lock(&self.connection.cancelled).contains(&self.id.to_string())
    }

    fn answer(self, reply: Result<Option<Value>, Failure>) {
        if self.is_cancelled() {
            return;
        }
        let message = match reply {
            Ok(None) => return,
            Ok(Some(mut result)) => {
                json::set(&mut result, "resultType", "complete");
                json!({ "jsonrpc": "2.0", "id": self.id, "result": result })
            }
            Err(failure) => {
                let mut error = json!({ "code": failure.code, "message": failure.message });
                if let Some(data) = failure.data {
                    json::set(&mut error, "data", data);
                }
                json!({ "jsonrpc": "2.0", "id": self.id, "error": error })
            }
        };
        self.connection.send(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, PipeWriter};

    /// How long anything that should happen gets.
    const SOON: Duration = Duration::from_secs(60);

    /// The other end of a connection.
    struct Client {
        to: PipeWriter,
        from: mpsc::Receiver<Value>,
        serving: JoinHandle<usize>,
    }

    impl Client {
        fn of(handle: impl Fn(&Request) -> Result<Option<Value>, Failure> + Send + Sync + 'static) -> Client {
            let (input, to) = std::io::pipe().unwrap();
            let (output, out) = std::io::pipe().unwrap();
            let serving =
                std::thread::spawn(move || Arc::new(Connection::new(out)).serve(BufReader::new(input), handle));
            let (send, from) = mpsc::channel();
            std::thread::spawn(move || {
                BufReader::new(output)
                    .lines()
                    .try_for_each(|line| send.send(serde_json::from_str(&line.unwrap()).unwrap()))
            });
            Client { to, from, serving }
        }

        fn send(&mut self, message: Value) {
            writeln!(self.to, "{message}").unwrap();
        }

        fn request(&mut self, id: u64, method: &str) {
            self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method }));
        }

        fn next(&self) -> Value {
            self.from.recv_timeout(SOON).expect("a message")
        }

        /// Closes the connection, and returns what it still had to say and how
        /// many requests ended without an answer.
        fn close(self) -> (Vec<Value>, usize) {
            drop(self.to);
            let mut rest = Vec::new();
            loop {
                match self.from.recv_timeout(SOON) {
                    Ok(message) => rest.push(message),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => panic!("the connection outlived its input"),
                }
            }
            (rest, self.serving.join().unwrap())
        }
    }

    fn answered(id: u64, mut result: Value) -> Value {
        result["resultType"] = json!("complete");
        json!({ "jsonrpc": "2.0", "id": id, "result": result })
    }

    /// Has the client asked, and answers with what it said.
    fn relay(request: &Request, within: Duration) -> Result<Option<Value>, Failure> {
        let answer = request.ask("question", within);
        Ok(Some(json!({ "heard": answer.map(|answer| answer["result"].clone()) })))
    }

    #[test]
    fn a_cancelled_request_is_told_to_stop_and_gets_no_answer() {
        let (stops, told) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let released = Mutex::new(released);
        let mut client = Client::of(move |request| {
            if request.method == "hold" {
                stops.send(request.should_stop()).unwrap();
                lock(&released).recv().unwrap();
                stops.send(request.should_stop()).unwrap();
            }
            Ok(Some(json!({})))
        });
        client.request(1, "hold");
        assert!(!told.recv_timeout(SOON).unwrap(), "stopped before it was cancelled");
        client.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 1 } }));
        // Read after the cancellation, so its answer says that was taken.
        client.request(2, "ping");
        assert_eq!(client.next(), answered(2, json!({})));

        release.send(()).unwrap();
        assert!(told.recv_timeout(SOON).unwrap());
        assert_eq!(client.close(), (vec![], 0));
    }

    #[test]
    fn an_answer_to_a_request_given_up_on_is_dropped() {
        let mut client = Client::of(|request| {
            let within = if request.method == "hasty" {
                Duration::ZERO
            } else {
                SOON
            };
            relay(request, within)
        });
        client.request(1, "hasty");
        let given_up = client.next();
        assert_eq!(given_up["method"], "question", "{given_up}");
        assert_eq!(client.next(), answered(1, json!({ "heard": null })));

        client.request(2, "patient");
        let open = client.next();
        assert_ne!(open["id"], given_up["id"]);
        client.send(json!({ "jsonrpc": "2.0", "id": given_up["id"], "result": "late" }));
        client.send(json!({ "jsonrpc": "2.0", "id": open["id"], "result": "in time" }));
        assert_eq!(client.next(), answered(2, json!({ "heard": "in time" })));
        assert_eq!(client.close(), (vec![], 0));
    }

    #[test]
    fn requests_are_answered_as_they_end_each_with_the_answer_to_what_it_asked() {
        let mut client = Client::of(|request| relay(request, SOON));
        client.request(1, "first");
        let first = client.next();
        client.request(2, "second");
        let second = client.next();

        client.send(json!({ "jsonrpc": "2.0", "id": second["id"], "result": "to the second" }));
        assert_eq!(client.next(), answered(2, json!({ "heard": "to the second" })));
        client.send(json!({ "jsonrpc": "2.0", "id": first["id"], "result": "to the first" }));
        assert_eq!(client.next(), answered(1, json!({ "heard": "to the first" })));
    }

    #[test]
    fn a_request_that_awaits_an_answer_ends_when_the_session_closes() {
        let mut client = Client::of(|request| relay(request, Duration::MAX));
        client.request(1, "ask");
        assert_eq!(client.next()["method"], "question");
        assert_eq!(client.close(), (vec![answered(1, json!({ "heard": null }))], 0));
    }

    #[test]
    fn the_last_line_needs_no_newline_and_is_refused_when_it_was_cut_off() {
        let whole = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string();
        let mut client = Client::of(|_| Ok(Some(json!({}))));
        client.to.write_all(whole.as_bytes()).unwrap();
        assert_eq!(client.close(), (vec![answered(1, json!({}))], 0));

        let mut client = Client::of(|_| Ok(Some(json!({}))));
        client
            .to
            .write_all(whole.strip_suffix('}').unwrap().as_bytes())
            .unwrap();
        let (messages, unanswered) = client.close();
        let [refused] = messages.as_slice() else {
            panic!("not one answer: {messages:?}");
        };
        assert_eq!(refused["id"], Value::Null, "{refused}");
        assert_eq!(refused["error"]["code"], PARSE_ERROR, "{refused}");
        assert_eq!(unanswered, 0);
    }

    #[test]
    fn a_request_whose_thread_panics_is_counted_as_unanswered() {
        let mut client = Client::of(|_| panic!("a request failed"));
        client.request(1, "ping");
        assert_eq!(client.close(), (vec![], 1));
    }
}
