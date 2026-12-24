//! `brigade mcp`: brigade as an MCP server on stdio, for orchestrators that
//! call tools rather than run the CLI. Each tool makes the backend calls its
//! command makes, so tools and commands behave alike. The server renews the
//! lease of every run it started, so a run lives as long as the session that
//! started it. It speaks protocol revision 2026-07-28 (`server/discover`, and
//! the Events extension for what happens to runs and limits) and the
//! `initialize` handshake of the revisions before it.

mod connection;
mod events;
mod held;
mod host;
mod tools;

use crate::output::say;
use brigade_backend::json;
use brigade_backend::settings::Settings;
use connection::{Connection, Failure, METHOD_NOT_FOUND, Request};
use events::Events;
use held::Held;
use host::Host;
use serde_json::{Value, json};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tools::Call;

const MODERN: &str = "2026-07-28";
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const EVENTS: &str = "io.modelcontextprotocol/events";
const PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";

/// MCP's own code, from revision 2026-07-28.
const UNSUPPORTED_VERSION: i64 = -32022;

/// How long a client may keep what the server said about itself and its tools.
const CACHE_TTL_MS: u64 = 3_600_000;

struct Server {
    settings: Arc<Settings>,
    host: Host,
    held: Held,
    events: Events,
}

pub fn serve(settings: Settings) -> Result<(), String> {
    let settings = Arc::new(settings);
    let server = Arc::new(Server {
        host: Host::default(),
        held: Held::new(Arc::clone(&settings)),
        events: Events::new(Arc::clone(&settings)),
        settings,
    });
    let connection = Arc::new(Connection::new(io::stdout()));
    let (holder, session) = (Arc::clone(&server), Arc::clone(&connection));
    std::thread::spawn(move || holder.held.keep_until(|| session.is_closed()));
    let unanswered = connection.serve(io::stdin().lock(), move |request| server.handle(request));
    for _ in 0..unanswered {
        say("brigade: a request ended without an answer\n");
    }
    Ok(())
}

impl Server {
    /// The result, or None for a request answered by notifications alone.
    fn handle(&self, request: &Request) -> Result<Option<Value>, Failure> {
        self.host.hear(request);
        let params = &request.params;
        if let Some(version) = json::at(params, &["_meta", PROTOCOL_VERSION]).as_str()
            && version != MODERN
        {
            return Err(Failure {
                code: UNSUPPORTED_VERSION,
                message: "Unsupported protocol version".into(),
                data: Some(json!({ "supported": [MODERN], "requested": version })),
            });
        }
        let result = match request.method.as_str() {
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
            "tools/list" => json!({ "tools": tools::list(), "ttlMs": CACHE_TTL_MS, "cacheScope": "public" }),
            "tools/call" => Call {
                settings: &self.settings,
                host: &self.host,
                held: &self.held,
                events: &self.events,
                request,
            }
            .answer()?,
            "events/list" => json!({ "events": events::list() }),
            "events/poll" => self.events.poll(params)?,
            "events/stream" => return self.events.stream(request).map(|()| None),
            method => {
                return Err(Failure::new(
                    METHOD_NOT_FOUND,
                    format!("brigade has no method {method}"),
                ));
            }
        };
        Ok(Some(result))
    }
}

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

fn server_info() -> Value {
    json!({ "name": "brigade", "version": env!("CARGO_PKG_VERSION") })
}

/// What `mutex` guards, even after a thread panicked holding it: one request
/// that fails mustn't stop the leases being renewed, which would cancel every
/// run this server started.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
