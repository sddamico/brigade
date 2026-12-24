//! What brigade makes of a harness's output. A wrong reading loses a finished
//! run's reply, or takes a failure for a reply.

use brigade_backend::invocation::{HarnessLimit, LimitScope, Output, ParseFailure, Parsed, Reply, parse};
use brigade_domain::custom::{CustomHarness, OutputSpec, Pointers};
use brigade_domain::harness::{BuiltIn, Harness};
use proptest::prelude::*;
use serde_json::{Value, json};

/// Before every reset time the generated limits give.
const NOW: u64 = 1_800_000_000;

fn custom(output: OutputSpec) -> Harness {
    let harness = CustomHarness {
        name: "example".into(),
        product: None,
        program: "example".into(),
        args: vec!["{model}".into(), "{prompt}".into()],
        efforts: Vec::new(),
        effort_args: Vec::new(),
        read_only_args: Vec::new(),
        write_args: Vec::new(),
        resume_args: Vec::new(),
        output,
        host: None,
    };
    harness.check().unwrap();
    Harness::Custom(Box::new(harness))
}

fn custom_text() -> Harness {
    custom(OutputSpec::Text {
        limit_signs: vec!["usage limit".into()],
    })
}

fn custom_json(format: fn(Pointers) -> OutputSpec) -> Harness {
    custom(format(Pointers {
        reply: "/result".into(),
        session: Some("/session_id".into()),
        error: Some("/error".into()),
        limit_signs: vec!["usage limit".into()],
    }))
}

fn harnesses() -> Vec<Harness> {
    let mut all: Vec<Harness> = BuiltIn::ALL.into_iter().map(Harness::BuiltIn).collect();
    all.extend([
        custom_text(),
        custom_json(OutputSpec::Json),
        custom_json(OutputSpec::Jsonl),
    ]);
    all
}

fn output(stdout: String) -> Output {
    Output {
        stdout,
        stderr: String::new(),
        last_message: None,
        succeeded: true,
    }
}

fn read(harness: &Harness, stdout: String) -> Parsed {
    parse(harness, &output(stdout), NOW, Some("America/New_York"))
}

fn lines(events: &[Value]) -> String {
    events.iter().map(|event| format!("{event}\n")).collect()
}

/// What an agent may say, its own talk of limits and errors included, which
/// is a reply like any other.
fn said() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => any::<String>(),
        1 => "(.|\n){0,40}",
        1 => prop::sample::select(vec![
            "You've hit your usage limit. try again at 1:26 AM.",
            "429 Too Many Requests",
            "RESOURCE_EXHAUSTED",
            "AGY_ERROR: {\"status\":\"RESOURCE_EXHAUSTED\"}",
            "{\"type\":\"result\",\"subtype\":\"error\"}",
            "",
        ])
        .prop_map(String::from),
    ]
}

/// A message about a limit, with whatever a harness may put where its reset
/// time goes.
fn limit_message() -> impl Strategy<Value = String> {
    let when = prop_oneof![
        any::<String>(),
        "[A-Z][a-z]{2} [0-9]{1,3}(st|th)?,? ?[0-9]{0,12},? ?[0-9]{1,11}(:[0-9]{1,11})? ?(am|pm|AM\\.|PM\\.)?( \\(.{0,8}\\)?)?",
        "[0-9]{1,11}(:[0-9]{1,11})? ?(am|pm|AM\\.|PM\\.|\\PC{0,3})",
    ];
    let lead = prop::sample::select(vec![
        "You've hit your session limit · resets ",
        "You’ve hit your usage limit. Visit https://example.com or try again at ",
    ]);
    (lead, when).prop_map(|(lead, when)| format!("{lead}{when}"))
}

fn any_json() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        any::<f64>().prop_map(Value::from),
        limit_message().prop_map(Value::from),
        any::<String>().prop_map(Value::from),
    ];
    leaf.prop_recursive(3, 16, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::from),
            prop::collection::btree_map(key(), inner, 0..4)
                .prop_map(|fields| Value::Object(fields.into_iter().collect())),
        ]
    })
}

/// The keys the harnesses' readers look for, so generated JSON gets past the
/// first of them.
fn key() -> impl Strategy<Value = String> {
    prop::sample::select(vec![
        "type",
        "result",
        "subtype",
        "is_error",
        "api_error",
        "errors",
        "error",
        "message",
        "session_id",
        "rate_limit_info",
        "status",
        "resetsAt",
        "rateLimitType",
        "unifiedWindows",
        "utilization",
        "item",
        "text",
        "thread_id",
        "conversation_id",
        "response",
    ])
    .prop_map(String::from)
}

/// An event one of the harnesses prints, with any field missing or of the
/// wrong type.
fn event() -> impl Strategy<Value = Value> {
    let kind = prop::sample::select(vec![
        "result",
        "rate_limit_event",
        "thread.started",
        "turn.started",
        "turn.completed",
        "turn.failed",
        "error",
        "item.completed",
        "system",
    ]);
    let word = prop::sample::select(vec![
        "success",
        "SUCCESS",
        "ERROR",
        "rejected",
        "allowed",
        "five_hour",
        "usage_limit_reached",
        "agent_message",
    ]);
    let field = prop_oneof![any_json(), word.prop_map(Value::from)];
    (kind, prop::collection::btree_map(key(), field, 0..8)).prop_map(|(kind, fields)| {
        let mut event: serde_json::Map<String, Value> = fields.into_iter().collect();
        event.insert("type".into(), kind.into());
        Value::Object(event)
    })
}

fn stdout() -> impl Strategy<Value = String> {
    let line = prop_oneof![
        4 => event().prop_map(|event| event.to_string()),
        1 => any::<String>(),
    ];
    prop::collection::vec(line, 0..6).prop_map(|lines| lines.join("\n"))
}

/// Lines around a harness's events that say nothing about the run: chatter
/// that isn't JSON, and events brigade doesn't know.
fn noise() -> impl Strategy<Value = Vec<String>> {
    let line = prop_oneof![
        "[^\n{\\[\"0-9tfn]{0,20}",
        Just(json!({"type": "something.new", "message": "hit your usage limit", "result": "no"}).to_string()),
        Just(json!({"type": "assistant", "message": {"content": "thinking"}}).to_string()),
        Just("{\"type\":\"result\",\"subtype\":\"succ".to_string()),
    ];
    prop::collection::vec(line, 0..4)
}

fn claude_result(reply: &str) -> Value {
    json!({"type": "result", "subtype": "success", "is_error": false, "result": reply, "session_id": "s-1"})
}

/// Each built-in harness's stream for a run that replied `reply`, and what
/// brigade should take the reply to be.
fn replied(reply: &str) -> [(BuiltIn, Vec<Value>, &str); 3] {
    [
        (
            BuiltIn::Claude,
            vec![
                json!({"type": "system", "subtype": "init", "session_id": "s-1"}),
                json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed", "rateLimitType": "five_hour"}}),
                claude_result(reply),
            ],
            reply,
        ),
        (
            BuiltIn::Codex,
            vec![
                json!({"type": "thread.started", "thread_id": "s-1"}),
                json!({"type": "turn.started"}),
                json!({"type": "item.completed", "item": {"type": "agent_message", "text": reply}}),
                json!({"type": "turn.completed"}),
            ],
            reply.trim_end(),
        ),
        (
            BuiltIn::Agy,
            vec![json!({"conversation_id": "s-1", "status": "SUCCESS", "response": reply})],
            reply.trim_end(),
        ),
    ]
}

/// Each built-in harness's output for a run that `message`, a usage limit's,
/// ended.
fn limited(message: &str) -> [(BuiltIn, Output); 3] {
    [
        (
            BuiltIn::Claude,
            output(lines(&[json!({
                "type": "result", "subtype": "success", "is_error": true, "api_error": "usage_limit_reached",
                "result": message, "session_id": "s-1",
            })])),
        ),
        (
            BuiltIn::Codex,
            output(lines(&[
                json!({"type": "thread.started", "thread_id": "s-1"}),
                json!({"type": "turn.started"}),
                json!({"type": "turn.failed", "error": {"message": format!("hit your usage limit: {message}")}}),
            ])),
        ),
        (
            BuiltIn::Agy,
            Output {
                stderr: "AGY_ERROR: {\"status\":\"RESOURCE_EXHAUSTED\"}\n".into(),
                ..output(json!({"conversation_id": "s-1", "status": "ERROR", "error": message}).to_string())
            },
        ),
    ]
}

/// The harnesses that print an event per line.
const STREAMS: [BuiltIn; 2] = [BuiltIn::Claude, BuiltIn::Codex];

proptest! {
    #[test]
    fn no_output_stops_brigade_reading_it(
        stdout in stdout(),
        stderr in prop_oneof![any::<String>(), Just("AGY_ERROR: {\"status\":".to_string()), limit_message()],
        last_message in any::<Option<String>>(),
        succeeded in any::<bool>(),
        now in prop_oneof![0..4_000_000_000_u64, any::<u64>()],
        zone in prop::option::of(Just("America/New_York")),
    ) {
        let output = Output { stdout, stderr, last_message, succeeded };
        for harness in harnesses() {
            let parsed = parse(&harness, &output, now, zone);
            if let Err(ParseFailure::Limited(HarnessLimit { resets_at: Some(at), .. })) = parsed.result {
                prop_assert!(at > now, "{harness}: a limit that reset at {at} already holds nothing at {now}");
            }
            prop_assert_ne!(parsed.session.as_deref(), Some(""), "{}: there is no such session", harness);
        }
    }

    #[test]
    fn a_reply_comes_back_as_the_agent_wrote_it(reply in said()) {
        for (harness, events, expected) in replied(&reply) {
            let parsed = read(&Harness::BuiltIn(harness), lines(&events));
            // Codex writes a turn with nothing to say the same as one with no message.
            if harness == BuiltIn::Codex && reply.is_empty() {
                continue;
            }
            prop_assert_eq!(parsed.result, Ok(Reply { message: expected.into() }), "{:?}", harness);
            prop_assert_eq!(parsed.session.as_deref(), Some("s-1"), "{:?}", harness);
        }
        for harness in [custom_json(OutputSpec::Json), custom_json(OutputSpec::Jsonl)] {
            let parsed = read(&harness, json!({"result": reply, "session_id": "s-1"}).to_string());
            prop_assert_eq!(parsed.result, Ok(Reply { message: reply.trim_end().into() }), "{:?}", harness);
            prop_assert_eq!(parsed.session.as_deref(), Some("s-1"), "{:?}", harness);
        }
        let text = read(&custom_text(), reply.clone());
        prop_assert_eq!(text.result, Ok(Reply { message: reply.trim_end().into() }));
    }

    #[test]
    fn lines_that_say_nothing_about_the_run_change_nothing(
        reply in said(),
        noise in prop::collection::vec(noise(), 5),
    ) {
        for (harness, events, _) in replied(&reply) {
            if !STREAMS.contains(&harness) {
                continue;
            }
            let harness = Harness::BuiltIn(harness);
            let mut noisy = String::new();
            for (i, between) in noise.iter().enumerate() {
                between.iter().for_each(|line| noisy.push_str(&format!("{line}\n")));
                events.get(i).iter().for_each(|event| noisy.push_str(&format!("{event}\n")));
            }
            prop_assert_eq!(read(&harness, noisy), read(&harness, lines(&events)), "{:?}", harness);
        }
    }

    #[test]
    fn output_cut_short_is_never_taken_for_the_reply(reply in said(), cut in any::<prop::sample::Index>()) {
        for (harness, events, _) in replied(&reply) {
            let whole = lines(&events);
            // The last line break isn't part of the last event.
            let end = cut.index(whole.len() - 1);
            let cut = String::from_utf8_lossy(&whole.as_bytes()[..end]).into_owned();
            let parsed = read(&Harness::BuiltIn(harness), cut);
            prop_assert!(parsed.result.is_err(), "{:?}: {:?}", harness, parsed.result);
        }
    }

    #[test]
    fn a_usage_limit_is_told_from_every_other_ending(message in limit_message()) {
        for (harness, output) in limited(&message) {
            let parsed = parse(&Harness::BuiltIn(harness), &output, NOW, Some("America/New_York"));
            prop_assert_eq!(parsed.session.as_deref(), Some("s-1"), "{:?}", harness);
            let Err(ParseFailure::Limited(limit)) = parsed.result else {
                return Err(TestCaseError::fail(format!("{harness:?}: {:?}", parsed.result)));
            };
            prop_assert!(limit.message.ends_with(&message), "{:?}: {}", harness, limit.message);
        }
    }

    #[test]
    fn a_failure_is_reported_in_the_harnesss_own_words(error in "[a-z]{1,20}( [a-z]{1,10}){0,3}") {
        let failed = [
            (BuiltIn::Claude, json!({"type": "result", "subtype": "error", "is_error": true, "result": error})),
            (BuiltIn::Codex, json!({"type": "turn.failed", "error": {"message": error}})),
            (BuiltIn::Agy, json!({"status": "ERROR", "error": error})),
        ];
        for (harness, event) in failed {
            let parsed = read(&Harness::BuiltIn(harness), event.to_string());
            prop_assert_eq!(parsed.result, Err(ParseFailure::Reported(error.clone())), "{:?}", harness);
        }
    }

    #[test]
    fn a_claude_limit_covers_the_window_it_names_until_that_resets(
        window in prop_oneof![Just("five_hour".to_string()), Just("seven_day".to_string()), "[a-z_]{1,12}"],
        resets_at in NOW - 1_000..NOW + 1_000,
    ) {
        let parsed = read(&Harness::BuiltIn(BuiltIn::Claude), lines(&[
            json!({"type": "rate_limit_event", "rate_limit_info": {
                "status": "rejected", "rateLimitType": window, "resetsAt": resets_at,
            }}),
            json!({"type": "result", "is_error": true, "api_error": "usage_limit_reached", "result": "limited"}),
        ]));
        let account = window == "five_hour" || window == "seven_day";
        prop_assert_eq!(parsed.result, Err(ParseFailure::Limited(HarnessLimit {
            message: "limited".into(),
            scope: if account { LimitScope::Account } else { LimitScope::Model },
            resets_at: Some(resets_at).filter(|at| *at > NOW),
        })));
    }
}
