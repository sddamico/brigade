//! What brigade prints, whole: text, `--json`, MCP messages and exit codes,
//! compared with the documents checked in under `tests/fixtures/documents/`.
//! Each is a transcript of the commands and requests a test makes. Only what
//! differs from run to run is written another way (see `Varying`).
//!
//! After a change to what brigade prints, write them again and read the diff:
//! `BRIGADE_WRITE_DOCUMENTS=1 cargo test --test cli documents`

use super::*;
use brigade_backend::time::utc_epoch;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read};
use std::ops::RangeInclusive;

const WRITE_VAR: &str = "BRIGADE_WRITE_DOCUMENTS";

/// The agents these documents name. The built-in roster's own would change
/// them with every new model or score.
const CATALOG: &str = r#"
[benchmark_sources.example]
name = "Example Index v1"
url = "https://example.com/index"
read = "2026-01-02"

[[catalog]]
name = "planner"
description = "Example Planner"
best_for = "long plans"
class = "deep"
benchmark = { source = "example", intelligence = 62, cost_per_task = 3.5, minutes_per_task = 20.4, effort = "max" }
models = { claude = "example-planner", agy = "example-planner-agy" }
efforts = { agy = ["low", "medium", "high"] }

[[catalog]]
name = "builder"
description = "Example Builder"
best_for = "everyday work"
class = "standard"
benchmark = { source = "example", intelligence = 54.5, cost_per_task = 1.14 }
models = { codex = "example-builder" }

[[catalog]]
name = "scout"
description = "Is it fast? Yes!"
models = { agy = "gemini-helium" }

[[catalog]]
name = "spare"
description = "Example Spare"
models = { claude = "example-spare" }
"#;

const CLAUDE: &str = "
[[account]]
name = \"claude\"
harness = \"claude\"
agents = [\"planner\"]
";

const CODEX: &str = "
[[account]]
name = \"codex\"
harness = \"codex\"
agents = [\"builder\"]
max_runs = 1
";

const AGY: &str = "
[[account]]
name = \"agy\"
harness = \"agy\"
agents = [\"scout\", \"planner\"]
";

const ONE_RUN_AT_A_TIME: &str = "max_runs = 1\n";
const TURNED_OFF: &str = "enabled = false\n";

/// planner in Claude Code, then in agy; builder in Codex, one run at a time;
/// scout in agy.
const USUAL: &[&str] = &[CATALOG, CLAUDE, CODEX, AGY];

const LIMITED_IN_CODEX: &[(&str, &str)] = &[(FAKE_LIMIT, "codex")];
const HELD: &[(&str, &str)] = &[(FAKE_HOLD, "1")];

/// A time after which these documents' limits and quotas reset.
const YEARS_AHEAD: u64 = 1_900_000_000;

fn sandbox_with(roster: &[&str]) -> Sandbox {
    let sandbox = Sandbox::new();
    sandbox.user_roster(&roster.concat());
    sandbox
}

fn usual_sandbox() -> Sandbox {
    sandbox_with(USUAL)
}

struct Document<'a> {
    sandbox: &'a Sandbox,
    name: &'static str,
    began: u64,
    text: String,
    /// Every run seen so far, as pruning deletes their directories.
    runs: Vec<String>,
}

impl<'a> Document<'a> {
    fn new(sandbox: &'a Sandbox, name: &'static str) -> Document<'a> {
        Document {
            sandbox,
            name,
            began: now(),
            text: String::new(),
            runs: Vec::new(),
        }
    }

    fn command(&self, env: &[(&str, &str)], args: &[&str]) -> Command {
        let mut command = self.sandbox.command(args);
        // Local times then need no time zone database, and `Varying` can read them.
        command.env("TZ", "UTC0").envs(env.iter().copied());
        command
    }

    fn brigade(&mut self, args: &[&str]) -> Output {
        self.brigade_with(&[], args)
    }

    fn brigade_with(&mut self, env: &[(&str, &str)], args: &[&str]) -> Output {
        // Nobody renews the lease of a run held while other commands print.
        let mut command = self.command(&[("BRIGADE_LEASE_SECS", "3600")], args);
        let output = command.envs(env.iter().copied()).output().unwrap();
        self.printed(env, args, &output);
        output
    }

    fn printed(&mut self, env: &[(&str, &str)], args: &[&str], output: &Output) {
        self.text.push_str("$ ");
        for (name, value) in env {
            write!(self.text, "{name}={} ", shell_word(value)).unwrap();
        }
        self.text.push_str("brigade");
        for arg in args {
            write!(self.text, " {}", shell_word(arg)).unwrap();
        }
        writeln!(self.text, "\nexit {}", output.status.code().unwrap()).unwrap();
        for (name, printed) in [("stdout", stdout(output)), ("stderr", stderr(output))] {
            if !printed.is_empty() {
                let end = if printed.ends_with('\n') {
                    ""
                } else {
                    "\n(no newline)\n"
                };
                write!(self.text, "--- {name}\n{printed}{end}").unwrap();
            }
        }
        self.text.push('\n');
        self.note_runs();
    }

    /// Starts a detached run and returns its id.
    fn detached(&mut self, env: &[(&str, &str)], args: &[&str]) -> String {
        let command: Vec<&str> = ["run", "--detach", "--json"].iter().chain(args).copied().collect();
        run_from_json(&self.brigade_with(env, &command)).id
    }

    /// Runs an agent and prints its end as text and `--json`. `brigade run` can
    /// say that a run waits for a limit, when its worker is slow to end it.
    fn run_and_wait(&mut self, env: &[(&str, &str)], args: &[&str]) {
        let run = self.detached(env, args);
        self.brigade(&["wait", &run]);
        self.brigade(&["wait", &run, "--json"]);
    }

    /// Starts a run that goes on until the test releases `cli`.
    fn held(&mut self, cli: &str, args: &[&str]) -> String {
        self.forget_pid(cli);
        let run = self.detached(HELD, args);
        self.sandbox.harness_pid(cli);
        run
    }

    /// Has `Sandbox::harness_pid` wait for the next run of `cli`.
    fn forget_pid(&self, cli: &str) {
        let _ = fs::remove_file(self.sandbox.root().join("calls").join(cli).join("pid"));
    }

    /// The run the last command started.
    fn last_run(&self) -> String {
        self.runs.last().expect("a run").clone()
    }

    fn note_runs(&mut self) {
        let Ok(dirs) = fs::read_dir(self.sandbox.root().join("state/brigade/runs")) else {
            return;
        };
        for dir in dirs {
            let run = dir.unwrap().file_name().into_string().unwrap();
            if !self.runs.contains(&run) {
                self.runs.push(run);
            }
        }
    }

    fn serve(&self, env: &[(&str, &str)]) -> Server {
        Server::start(self.command(env, &["mcp"]))
    }

    /// Sends the server a message and writes it down.
    fn send(&mut self, server: &mut Server, message: &Value) {
        writeln!(self.text, "> {message}").unwrap();
        server.send(message);
    }

    /// Writes down the next message the server sends.
    fn receive(&mut self, server: &mut Server) -> Value {
        let line = server.receive();
        self.text.push_str(&laid_out(&line));
        self.text.push_str("\n\n");
        self.note_runs();
        serde_json::from_str(&line).unwrap()
    }

    fn request(&mut self, server: &mut Server, method: &str, params: Value) -> Value {
        let message = server.request(method, params);
        self.send(server, &message);
        self.receive(server)
    }

    /// Calls a tool and returns what it gave back.
    fn call(&mut self, server: &mut Server, tool: &str, arguments: Value) -> Value {
        let reply = self.request(server, "tools/call", json!({ "name": tool, "arguments": arguments }));
        Mcp::tool_result(&reply).0
    }

    /// Makes a run request that's refused, both as a command and as a tool call.
    fn refused(&mut self, server: &mut Server, env: &[(&str, &str)], arguments: Value) {
        let command_line = run_command(&arguments);
        let command_line: Vec<&str> = command_line.iter().map(String::as_str).collect();
        self.brigade_with(env, &command_line);
        let mut arguments = arguments;
        if arguments.get("cwd").is_none() {
            arguments["cwd"] = json!(self.sandbox.work());
        }
        self.call(server, "run", arguments);
    }

    /// Compares the document with the one checked in, or writes that one.
    #[track_caller]
    fn matches_checked_in(mut self) {
        self.note_runs();
        let varying = Varying {
            root: self.sandbox.root().to_str().unwrap().to_string(),
            clock: self.began..=now(),
            runs: self.runs,
            commits: commits(self.sandbox),
        };
        let actual = varying.settled(&self.text);
        let file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/documents")
            .join(self.name);
        if std::env::var_os(WRITE_VAR).is_some() {
            return fs::write(file, actual).unwrap();
        }
        let expected = fs::read_to_string(&file).unwrap_or_default();
        if let Some(difference) = first_difference(&expected, &actual) {
            panic!(
                "brigade prints something else than {} says.\n{difference}\nIf that's meant, write the documents \
                 again with {WRITE_VAR}=1 and check the diff.",
                file.display()
            );
        }
    }
}

fn shell_word(word: &str) -> String {
    if word.is_empty() || word.contains(char::is_whitespace) {
        format!("'{word}'")
    } else {
        word.to_string()
    }
}

/// The `brigade run` command that asks for what the `run` tool's arguments do.
fn run_command(arguments: &Value) -> Vec<String> {
    let mut command = vec!["run".to_string()];
    for (name, value) in arguments.as_object().unwrap() {
        let option = format!("--{}", name.replace('_', "-"));
        match (name.as_str(), value) {
            ("agent" | "task", _) => {}
            (_, Value::Bool(true)) => command.push(option),
            _ => command.extend([option, value.as_str().unwrap().to_string()]),
        }
    }
    for name in ["agent", "task"] {
        command.push(arguments[name].as_str().unwrap().to_string());
    }
    command
}

/// The first line that differs, with the lines before it.
fn first_difference(expected: &str, actual: &str) -> Option<String> {
    if expected == actual {
        return None;
    }
    let (expected, actual): (Vec<&str>, Vec<&str>) = (expected.split('\n').collect(), actual.split('\n').collect());
    let at = expected.iter().zip(&actual).take_while(|(a, b)| a == b).count();
    let mut shown = format!("At line {}:\n", at + 1);
    for line in &actual[at.saturating_sub(8)..at] {
        writeln!(shown, "  {line}").unwrap();
    }
    for (mark, lines) in [('-', &expected), ('+', &actual)] {
        for line in lines.iter().skip(at).take(8) {
            writeln!(shown, "{mark} {line}").unwrap();
        }
    }
    Some(shown)
}

/// The commits in the sandbox's repo, if it has one.
fn commits(sandbox: &Sandbox) -> Vec<String> {
    let work = sandbox.work();
    if !work.join(".git").exists() {
        return Vec::new();
    }
    sandbox
        .git_in(&work, &["cat-file", "--batch-all-objects", "--batch-check"])
        .lines()
        .filter_map(|object| Some(object.split_once(" commit ")?.0.to_string()))
        .collect()
}

/// `brigade mcp`, with the lines it sends as it sent them.
struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    last_id: u64,
}

impl Server {
    fn start(mut command: Command) -> Server {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            stdout
                .lines()
                .map_while(Result::ok)
                .try_for_each(|line| send.send(line))
        });
        Server {
            child,
            stdin,
            lines,
            last_id: 0,
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.last_id += 1;
        json!({ "jsonrpc": "2.0", "id": self.last_id, "method": method, "params": params })
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
    }

    fn receive(&mut self) -> String {
        self.lines
            .recv_timeout(Duration::from_secs(70))
            .expect("a message from the server")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A line of JSON with a member or element to a line, and each string that has
/// lines of its own, or has an object, as a tool's result does, set out below its
/// name.
/// Nothing is parsed, so the order and the spelling of everything stay.
fn laid_out(line: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    let mut rest = line;
    let new_line = |out: &mut String, depth: usize| {
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    };
    while let Some(next) = rest.chars().next() {
        let empty = rest.starts_with("{}") || rest.starts_with("[]");
        let length = match next {
            '"' => string_length(rest),
            _ if empty => 2,
            _ => next.len_utf8(),
        };
        let (token, after) = rest.split_at(length);
        rest = after;
        match next {
            '"' if token.contains(r"\n") || token.contains(r#"{\""#) => {
                let text: String = serde_json::from_str(token).unwrap();
                assert_eq!(serde_json::to_string(&text).unwrap(), token, "spelled another way");
                let json = text.starts_with("{\"") || text.starts_with("[{\"");
                let text = if json { laid_out(&text) } else { text };
                out.push_str("|||");
                for line in text.split('\n') {
                    new_line(&mut out, depth + 1);
                    out.push_str(line);
                }
                new_line(&mut out, depth);
                out.push_str("|||");
            }
            '{' | '[' if !empty => {
                out.push_str(token);
                depth += 1;
                new_line(&mut out, depth);
            }
            '}' | ']' => {
                depth -= 1;
                new_line(&mut out, depth);
                out.push_str(token);
            }
            ',' => {
                out.push_str(token);
                new_line(&mut out, depth);
            }
            ':' => out.push_str(": "),
            _ => out.push_str(token),
        }
    }
    out
}

/// How long the JSON string `text` starts with is, quotes included.
fn string_length(text: &str) -> usize {
    let mut escaped = false;
    for (at, byte) in text.bytes().enumerate().skip(1) {
        match byte {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => return at + 1,
            _ => {}
        }
    }
    panic!("an unended string: {text}")
}

/// What differs from one run of a test to the next, and is written the same
/// way each time: the sandbox's directory, run ids, commits, the version, the
/// binary's name, and times the test's own clock explains. A time any other
/// distance from now, such as a backoff of another length, stays as it is, and
/// so does everything else.
struct Varying {
    root: String,
    /// From when the document was begun to when it ended.
    clock: RangeInclusive<u64>,
    runs: Vec<String>,
    commits: Vec<String>,
}

/// What the times brigade works out lie apart by.
const HALF_HOUR: u64 = 30 * 60;

impl Varying {
    fn settled(&self, text: &str) -> String {
        assert!(self.elapsed() < HALF_HOUR, "times half an hour apart would look alike");
        let binary = brigade();
        let binary = Path::new(&binary).file_name().unwrap().to_str().unwrap();
        let text = text
            .replace(&self.root, "<root>")
            .replace(&format!("Usage: {binary} "), "Usage: brigade ")
            .replace(env!("CARGO_PKG_VERSION"), "<version>");
        self.settle_times(&self.number_commits(&self.number_runs(text)))
    }

    fn elapsed(&self) -> u64 {
        self.clock.end() - self.clock.start()
    }

    /// Runs count up from `<agent>-000001`, in the order they're named, and
    /// keep the length of their ids, which tables are laid out by.
    fn number_runs(&self, mut text: String) -> String {
        let mut named: Vec<(usize, &String)> = self
            .runs
            .iter()
            .filter_map(|run| Some((text.find(run)?, run)))
            .collect();
        named.sort();
        for (n, (_, run)) in named.into_iter().enumerate() {
            let (agent, _) = run.rsplit_once('-').unwrap();
            text = text.replace(run, &format!("{agent}-{:06}", n + 1));
        }
        text
    }

    /// The first commit named is all ones, the next all twos, each as long as
    /// brigade wrote it.
    fn number_commits(&self, text: &str) -> String {
        let mut numbered: Vec<&String> = Vec::new();
        by_word(text, |word, _, _| {
            let commit = self.commits.iter().find(|c| word.len() >= 7 && c.starts_with(word))?;
            let n = numbered.iter().position(|c| *c == commit).unwrap_or_else(|| {
                numbered.push(commit);
                numbered.len() - 1
            });
            Some((n + 1).to_string().repeat(word.len()))
        })
    }

    fn settle_times(&self, text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(next) = rest.chars().next() {
            let starts_a_word = !out.ends_with(|c: char| c.is_ascii_alphanumeric());
            let settled = [20, 19]
                .into_iter()
                .filter(|_| starts_a_word && next.is_ascii_digit())
                .find_map(|length| Some((length, self.time_of_day(rest.get(..length)?)?)));
            let length = match settled {
                Some((length, settled)) => {
                    out.push_str(&settled);
                    length
                }
                None => {
                    out.push(next);
                    next.len_utf8()
                }
            };
            rest = rest.split_at(length).1;
        }
        by_word(&out, |word, before, after| self.epoch_or_length(word, before, after))
            .replace("<a moment> min", "<a moment>")
    }

    /// Reads "2026-01-02T03:04:05Z", as JSON has it, "2026-01-02 03:04 UTC", as
    /// text does, and "2026-01-02 03:04:05", as a note in a log does.
    fn time_of_day(&self, time: &str) -> Option<String> {
        if let Some(minute) = time.strip_suffix(" UTC") {
            let start = utc_epoch(&format!("{}:00Z", minute.replace(' ', "T")))?;
            return (start..start + 60).find_map(|at| self.moment(at));
        }
        let time = if time.len() == 19 {
            format!("{}Z", time.replace(' ', "T"))
        } else {
            time.to_string()
        };
        self.moment(utc_epoch(&time)?)
    }

    fn epoch_or_length(&self, word: &str, before: &str, after: &str) -> Option<String> {
        if word.len() == 10 {
            return self.moment(word.parse().ok()?);
        }
        let (number, unit) = word.split_at(word.find(|c: char| !c.is_ascii_digit()).unwrap_or(word.len()));
        let waited = before.ends_with("it waited ");
        let (is_length, secs_each) = match unit {
            "s" => (
                waited || after.starts_with(" ago") || before.ends_with("gave up after "),
                1,
            ),
            "m" => (after.starts_with(" ago"), 60),
            "" if after.starts_with(" min") => (waited, 60),
            "" => {
                let member = before
                    .strip_suffix("\"secs\": ")
                    .and_then(|before| before.rsplit_once('{'));
                (member.is_some_and(|(before, _)| before.ends_with("\"waited\": ")), 1)
            }
            _ => (false, 1),
        };
        let secs = number.parse::<u64>().ok()? * secs_each;
        (is_length && secs <= self.elapsed()).then(|| "<a moment>".to_string())
    }

    /// A time by how far from now it is, when that's a whole number of half
    /// hours, as every time brigade works out is.
    fn moment(&self, at: u64) -> Option<String> {
        const WEEK: u64 = 7 * 48;
        let (start, end) = (*self.clock.start(), *self.clock.end());
        (0..=WEEK).find_map(|half_hours| {
            let away = half_hours * HALF_HOUR;
            let sign = if (start + away..=end + away).contains(&at) {
                '+'
            } else if (start - away..=end - away).contains(&at) {
                '-'
            } else {
                return None;
            };
            Some(match half_hours {
                0 => "<now>".to_string(),
                n if n % 48 == 0 => format!("<now{sign}{}d>", n / 48),
                n if n % 2 == 0 => format!("<now{sign}{}h>", n / 2),
                n => format!("<now{sign}{}m>", n * 30),
            })
        })
    }
}

/// `text` with each word, a run of letters and digits, that `change` gives
/// something for replaced by it. `change` sees what's before and after, too.
fn by_word(text: &str, mut change: impl FnMut(&str, &str, &str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut at = 0;
    while at < text.len() {
        let (before, rest) = text.split_at(at);
        let other = |c: char| !c.is_ascii_alphanumeric();
        let length = rest.find(other).unwrap_or(rest.len());
        let (word, after) = rest.split_at(length);
        if word.is_empty() {
            let next = rest.chars().next().unwrap();
            out.push(next);
            at += next.len_utf8();
        } else {
            out.push_str(&change(word, before, after).unwrap_or_else(|| word.to_string()));
            at += length;
        }
    }
    out
}

/// Starts a run in the foreground that the test goes on beside.
fn in_foreground(document: &Document, env: &[(&str, &str)], args: &[&str]) -> Child {
    document
        .command(env, args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Waits until `count` runs' ends are logged, which their workers do after
/// recording the outcomes.
fn await_ends_logged(sandbox: &Sandbox, count: usize) {
    let log = sandbox.root().join("state/brigade/events.jsonl");
    assert!(eventually(|| {
        fs::read_to_string(&log).is_ok_and(|text| text.matches("run_finished").count() == count)
    }));
}

/// Has a finished run read as one started `days` ago, less a moment.
fn done_days_ago(document: &mut Document, env: &[(&str, &str)], args: &[&str], days: u64) {
    document.brigade_with(env, args);
    age_run(document.sandbox, &document.last_run(), days);
}

fn limit_until_years_ahead(message: &str) -> Limit {
    Limit {
        since: now(),
        last_hit: now(),
        message: message.into(),
        reset: Reset::At(YEARS_AHEAD),
    }
}

#[test]
fn only_what_the_clock_ids_and_places_explain_is_written_another_way() {
    let varying = Varying {
        root: "/tmp/sandbox".into(),
        clock: 1_800_000_000..=1_800_000_010,
        runs: vec!["scout-0a1b2c".into(), "builder-ffffff".into()],
        commits: vec!["abcdef0123456789abcdef0123456789abcdef01".into()],
    };
    for (printed, settled) in [
        ("/tmp/sandbox/work, /tmp/other", "<root>/work, /tmp/other"),
        (
            "builder-ffffff scout-0a1b2c scout-0a1b2d",
            "builder-000001 scout-000002 scout-0a1b2d",
        ),
        ("abcdef0 abcdef0123 abcdef1", "1111111 1111111111 abcdef1"),
        ("1800000005 1800001805 1800001865", "<now> <now+30m> 1800001865"),
        ("1799989205 1799740800 1900000000", "<now-3h> <now-3d> 1900000000"),
        (
            "2027-01-15T08:00:09Z 2027-01-15T08:00:11Z",
            "<now> 2027-01-15T08:00:11Z",
        ),
        (
            "2027-01-15 08:30 UTC 2027-01-15 08:31 UTC",
            "<now+30m> 2027-01-15 08:31 UTC",
        ),
        ("2027-01-15 08:00:07 couldn't", "<now> couldn't"),
        (
            "it waited 10s for, it waited 2 min for",
            "it waited <a moment> for, it waited 2 min for",
        ),
        ("read 3s ago, 50s ago, 3d ago", "read <a moment> ago, 50s ago, 3d ago"),
        ("\"waited\": {\n  \"secs\": 3", "\"waited\": {\n  \"secs\": <a moment>"),
        (
            "\"waited\": {\n  \"on\": \"slot\",\n  \"secs\": 3",
            "\"waited\": {\n  \"on\": \"slot\",\n  \"secs\": <a moment>",
        ),
        ("\"reason\": {\n  \"secs\": 3", "\"reason\": {\n  \"secs\": 3"),
        ("nobody waited on it for 3s", "nobody waited on it for 3s"),
    ] {
        assert_eq!(varying.settled(printed), settled);
    }
}

#[test]
fn a_message_is_laid_out_with_everything_as_it_was_spelled() {
    assert_eq!(
        laid_out(r#"{"b":[],"a":{"text":"{\n  \"n\": 1\n}","n":1.50,"s":"a,\"b\":{"}}"#),
        "{\n  \"b\": [],\n  \"a\": {\n    \"text\": |||\n      {\n        \"n\": 1\n      }\n    |||,\n    \"n\": 1.50,\n    \
         \"s\": \"a,\\\"b\\\":{\"\n  }\n}"
    );
}

#[test]
fn help_and_usage_errors() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "help.txt");
    document.brigade(&["--version"]);
    document.brigade(&["--help"]);
    for command in [
        "agents",
        "run",
        "open",
        "wait",
        "cancel",
        "capacity",
        "runs",
        "mcp",
        "install-agents",
    ] {
        document.brigade(&[command, "--help"]);
    }
    for misused in [
        &["agent"][..],
        &["run"],
        &["run", "builder", "--effort", "extreme", "go"],
        &["run", "--wirte", "builder", "go"],
        &["wait", "../builder"],
        &["runs", "--state", "over"],
        &["runs", "--prune", "--json"],
        &["capacity", "--clear", "agy", "--refresh"],
    ] {
        document.brigade(misused);
    }
    document.matches_checked_in();
}

#[test]
fn a_run_that_is_done() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "run-done.txt");
    document.brigade(&["run", "builder", "fix", "it"]);
    let run = document.last_run();
    document.brigade(&["wait", &run, "--json"]);
    document.brigade(&["cancel", &run]);
    document.brigade(&["cancel", &run, "--json"]);
    // What a follow-up has to repeat.
    document.brigade(&[
        "run",
        "scout",
        "--effort",
        "high",
        "--write",
        "--model",
        "$MY_MODEL",
        "go",
    ]);
    document.brigade(&[
        "run",
        "planner",
        "--account",
        "agy",
        "--resume",
        "agy-conversation",
        "--json",
        "go on",
    ]);

    document.forget_pid("codex");
    document.brigade_with(HELD, &["run", "--detach", "builder", "go"]);
    let run = document.last_run();
    sandbox.harness_pid("codex");
    document.brigade(&["wait", &run, "--timeout", "0"]);
    document.brigade(&["wait", &run, "--timeout", "0", "--json"]);
    sandbox.release("codex");
    document.brigade(&["wait", &run]);
    document.matches_checked_in();
}

#[test]
fn a_run_that_failed() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "run-failed.txt");
    document.brigade_with(&[(FAKE_FAIL, "disk full")], &["run", "builder", "go"]);
    let run = document.last_run();
    document.brigade(&["wait", &run, "--json"]);
    document.brigade(&["cancel", &run]);
    // One that named its session first, one with an answer of its own, one with none.
    document.brigade_with(
        &[(FAKE_FIRST, "cut-short"), (FAKE_FAIL, "disk full")],
        &["run", "planner", "go"],
    );
    let run = document.last_run();
    document.brigade(&["wait", &run, "--json"]);
    document.brigade_with(&[(FAKE_CASE, "error")], &["run", "planner", "go"]);
    document.brigade_with(&[(FAKE_CASE, "no-reply")], &["run", "scout", "go"]);
    document.brigade_with(
        &[(FAKE_NEW_SESSION, "1")],
        &["run", "builder", "--resume", "codex-thread", "go on"],
    );
    document.matches_checked_in();
}

#[test]
fn a_run_whose_worker_died_is_lost() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "run-lost.txt");
    let run = document.detached(&[(FAKE_SLEEP, "60")], &["builder", "go"]);
    let harness = sandbox.harness_pid("codex");
    let sleep = await_pid(&sandbox.root().join("calls/codex/sleep"));
    kill_worker(&sandbox, &run);
    // With nothing left to stop, the reaper's count of it is always the same.
    unsafe { libc::kill(sleep, libc::SIGKILL) };
    assert!(eventually(|| !is_alive(sleep) && !is_alive(harness)));
    document.brigade(&["runs"]);
    document.brigade(&["wait", &run]);
    document.brigade(&["wait", &run, "--json"]);
    document.matches_checked_in();
}

#[test]
fn a_run_that_hit_a_limit() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "run-limited.txt");
    // One with a reset time, on its whole account.
    document.brigade_with(LIMITED_IN_CODEX, &["run", "builder", "go"]);
    let run = document.last_run();
    document.brigade(&["wait", &run, "--json"]);
    document.brigade(&["cancel", &run]);
    document.run_and_wait(&[], &["builder", "go"]);

    // One without, on its model alone, and then with its account limited too.
    document.brigade_with(&[(FAKE_LIMIT, "agy")], &["run", "scout", "go"]);
    let run = document.last_run();
    document.brigade(&["wait", &run, "--json"]);
    edit_account(&sandbox, "agy", |state| {
        state.limit = Some(limit_until_years_ahead("You're out of credits"));
    });
    document.brigade(&["wait", &run]);
    document.brigade(&["wait", &run, "--json"]);
    edit_account(&sandbox, "agy", |state| state.limit = None);

    // One whose backoff ran out, while another run tries it.
    run_out_backoffs(&sandbox, "agy", None);
    document.held("agy", &["scout", "go"]);
    document.run_and_wait(&[], &["scout", "go"]);
    let held = document.detached(&[], &["scout", "--wait", "go"]);
    document.brigade(&["wait", &held, "--timeout", "0"]);
    document.brigade(&["wait", &held, "--timeout", "0", "--json"]);
    await_look(&sandbox, &held);
    sandbox.release("agy");
    document.brigade(&["wait", &held]);
    document.brigade(&["wait", &held, "--json"]);
    document.matches_checked_in();
}

#[test]
fn a_run_that_fell_back() {
    let sandbox = sandbox_with(&[CATALOG, CLAUDE, CODEX, AGY, "\n[fallbacks]\nplanner = \"builder\"\n"]);
    let mut document = Document::new(&sandbox, "run-fell-back.txt");
    document.brigade_with(&[(FAKE_LIMIT, "claude agy")], &["run", "planner", "go"]);
    let run = document.last_run();
    document.brigade(&["wait", &run, "--json"]);
    document.run_and_wait(LIMITED_IN_CODEX, &["planner", "go"]);
    // A session on a route the run has left.
    edit_account(&sandbox, "codex", |state| *state = AccountState::default());
    edit_account(&sandbox, "claude", |state| *state = AccountState::default());
    sandbox.stand_in("codex", "cat > /dev/null\necho 'disk full' >&2\nexit 1\n");
    document.brigade_with(&[(FAKE_LIMIT, "claude")], &["run", "planner", "go"]);
    let run = document.last_run();
    document.brigade(&["wait", &run, "--json"]);
    document.matches_checked_in();
}

#[test]
fn a_run_that_passed_routes_over() {
    let claude = [CLAUDE, ONE_RUN_AT_A_TIME].concat();
    let sandbox = sandbox_with(&[CATALOG, &claude, CODEX, AGY, ONE_RUN_AT_A_TIME]);
    let mut document = Document::new(&sandbox, "run-passed-over.txt");
    let on_claude = document.held("claude", &["planner", "--account", "claude", "go"]);
    document.brigade(&["run", "planner", "go"]);
    let run = document.last_run();
    document.brigade(&["wait", &run, "--json"]);

    let on_agy = document.held("agy", &["scout", "go"]);
    let run = document.detached(&[], &["planner", "go"]);
    document.brigade(&["wait", &run, "--timeout", "0"]);
    await_look(&sandbox, &run);
    sandbox.user_roster(&[CATALOG, &claude, TURNED_OFF, CODEX, AGY, ONE_RUN_AT_A_TIME].concat());
    sandbox.release("agy");
    document.brigade(&["wait", &run]);
    document.brigade(&["wait", &run, "--json"]);
    for filler in [on_claude, on_agy] {
        sandbox.brigade(&["cancel", &filler]);
    }
    document.matches_checked_in();
}

#[test]
fn a_run_that_waits() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "run-waiting.txt");
    let filler = document.held("codex", &["builder", "go"]);
    document.brigade(&["run", "--detach", "builder", "go"]);
    let waiting = document.last_run();
    document.brigade(&["wait", &waiting, "--timeout", "0"]);
    document.brigade(&["wait", &waiting, "--timeout", "0", "--json"]);
    document.brigade(&["cancel", &waiting]);
    let waiting = document.detached(&[], &["builder", "go"]);
    await_look(&sandbox, &waiting);

    sandbox.release("codex");
    document.brigade(&["wait", &filler]);
    document.brigade(&["wait", &waiting]);
    document.brigade(&["wait", &waiting, "--json"]);

    // One in the foreground says what holds it before it runs.
    sandbox.hold_again("codex");
    document.held("codex", &["builder", "go"]);
    let args = ["run", "builder", "go"];
    let mut child = in_foreground(&document, &[], &args);
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut said = String::new();
    err.read_line(&mut said).unwrap();
    document.note_runs();
    await_look(&sandbox, &document.last_run());
    sandbox.release("codex");
    err.read_to_string(&mut said).unwrap();
    let mut output = child.wait_with_output().unwrap();
    output.stderr = said.into_bytes();
    document.printed(&[], &args, &output);

    // And one that waits for a limit to reset.
    document.brigade_with(LIMITED_IN_CODEX, &["run", "builder", "go"]);
    document.brigade(&["run", "--detach", "builder", "--wait", "go"]);
    let waiting = document.last_run();
    document.brigade(&["wait", &waiting, "--timeout", "0"]);
    document.brigade(&["wait", &waiting, "--timeout", "0", "--json"]);
    await_look(&sandbox, &waiting);
    pass_reset(&sandbox, "codex");
    document.brigade(&["wait", &waiting]);
    document.brigade(&["wait", &waiting, "--json"]);
    document.matches_checked_in();
}

#[test]
fn a_run_that_was_cancelled() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "run-cancelled.txt");
    let run = document.detached(&[(FAKE_FIRST, "cut-short"), (FAKE_HOLD, "1")], &["planner", "go"]);
    let log = sandbox.run_dir(&run).join("stdout.log");
    assert!(eventually(|| {
        fs::read_to_string(&log).is_ok_and(|text| text.contains("session_id"))
    }));
    document.brigade(&["cancel", &run]);
    document.brigade(&["wait", &run]);
    document.brigade(&["wait", &run, "--json"]);
    let run = document.held("agy", &["scout", "go"]);
    document.brigade(&["cancel", &run, "--json"]);

    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        document.forget_pid("codex");
        let args = ["run", "builder", "go"];
        let child = in_foreground(&document, HELD, &args);
        sandbox.harness_pid("codex");
        unsafe { libc::kill(child.id() as i32, signal) };
        let output = child.wait_with_output().unwrap();
        document.printed(HELD, &args, &output);
    }
    let run = document.last_run();
    document.brigade(&["wait", &run, "--json"]);

    let lease = [(FAKE_HOLD, "1"), ("BRIGADE_LEASE_SECS", "1")];
    let run = document.detached(&lease, &["builder", "go"]);
    let result = sandbox.run_dir(&run).join("result.json");
    assert!(eventually(|| result.exists()));
    document.brigade(&["wait", &run]);
    document.brigade(&["wait", &run, "--json"]);

    // One the roster turned off while it waited.
    let filler = document.held("agy", &["scout", "go"]);
    let roster = [CATALOG, CLAUDE, CODEX, AGY, ONE_RUN_AT_A_TIME].concat();
    sandbox.user_roster(&roster);
    let run = document.detached(&[], &["scout", "go"]);
    sandbox.user_roster(&format!("{roster}disabled_agents = [\"scout\"]\n"));
    document.brigade(&["wait", &run]);
    document.brigade(&["wait", &run, "--json"]);
    sandbox.brigade(&["cancel", &filler]);
    document.matches_checked_in();
}

#[test]
fn a_run_in_a_worktree() {
    let sandbox = usual_sandbox();
    let work = sandbox.repo();
    let escape = work.to_str().unwrap();
    let mut document = Document::new(&sandbox, "run-worktree.txt");
    let args = ["run", "builder", "--write", "--worktree", "go"];
    let mut ends = |env: &[(&str, &str)]| {
        document.brigade_with(env, &args);
        let run = document.last_run();
        document.brigade(&["wait", &run, "--json"]);
    };
    // Each commits files of other names, or two made in the same second would
    // be one commit.
    ends(&[]);
    ends(&[(FAKE_WRITE, "a.txt")]);
    ends(&[(FAKE_FAIL, "disk full")]);
    ends(&[(FAKE_FAIL, "disk full"), (FAKE_WRITE, "b.txt")]);
    ends(&[(FAKE_BRANCH, "own"), (FAKE_COMMIT, "c.txt")]);
    ends(&[(FAKE_BRANCH, "own-unused")]);
    ends(&[
        (FAKE_COMMIT, "d.txt"),
        (FAKE_LEAVE, "elsewhere"),
        (FAKE_OTHER_COMMIT, "e.txt"),
    ]);
    ends(&[
        (FAKE_COMMIT, "f.txt"),
        (FAKE_LEAVE, "in-the-way"),
        (FAKE_OTHER_COMMIT, "g.txt"),
        (FAKE_DIRTY, "f.txt"),
    ]);
    ends(&[(FAKE_COMMIT, "h.txt"), (FAKE_DETACH, "1"), (FAKE_OTHER_COMMIT, "i.txt")]);
    fs::write(work.join("draft.txt"), "draft\n").unwrap();
    ends(&[(FAKE_WRITE, "j.txt"), (FAKE_ESCAPE, escape)]);
    let run = document.detached(&[], &["builder", "--write", "--worktree", "go"]);
    document.brigade(&["wait", &run]);
    document.brigade(&["run", "--detach", "builder", "--write", "--worktree", "go"]);
    let run = document.last_run();
    document.brigade(&["wait", &run]);
    document.matches_checked_in();
}

#[test]
fn the_list_of_runs() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "runs.txt");
    document.brigade(&["runs"]);
    document.brigade(&["runs", "--json"]);
    done_days_ago(&mut document, &[], &["run", "planner", "go"], 5);
    done_days_ago(&mut document, &[(FAKE_FAIL, "disk full")], &["run", "scout", "go"], 4);
    let run = document.held("agy", &["scout", "go"]);
    document.brigade(&["cancel", &run]);
    age_run(&sandbox, &run, 3);
    done_days_ago(&mut document, LIMITED_IN_CODEX, &["run", "builder", "go"], 2);
    document.detached(&[], &["builder", "--wait", "go"]);
    // Runs are listed by the second they started in.
    let started = now();
    assert!(eventually(|| now() > started));
    let run = document.held("claude", &["planner", "go"]);
    document.brigade(&["runs"]);
    document.brigade(&["runs", "--json"]);
    document.brigade(&["runs", "--state", "failed"]);
    document.brigade(&["runs", "--state", "failed", "--json"]);
    document.brigade(&["runs", "--state", "lost"]);
    document.brigade(&["runs", "--prune"]);
    document.brigade(&["cancel", &run]);
    document.brigade(&["runs", "--prune"]);
    document.matches_checked_in();
}

/// Every account as it can stand: free, full, limited, with a limit on some
/// models, unable to start, turned off, and without agents.
#[test]
fn agents_and_capacity() {
    let models = "[[served_model]]\nid = \"example-model-30b\"\ndescription = \"Example Model 30B\"\nbest_for = \"private \
                  work\"\nbenchmark = { source = \"example\", intelligence = 41, minutes_per_task = 9 }\n";
    let sandbox = Sandbox::new();
    let served = sandbox.root().join("models.json");
    fs::write(&served, r#"{ "data": [{ "id": "example-model-30b" }] }"#).unwrap();
    let broken = sandbox.root().join("not-models.json");
    fs::write(&broken, "nothing here").unwrap();
    let local = |name: &str, url: &str, model: &str| {
        format!(
            "[[account]]\nname = \"{name}\"\nmodels_url = \"{url}\"\n[[account.agent]]\nname = \"{name}-agent\"\n\
             harness = \"codex\"\nmodel = \"{model}\"\neffort = \"low\"\ndescription = \"Example Local\"\n\n"
        )
    };
    let roster = |of_codex: &str, fallbacks: &str| {
        [
            CATALOG,
            // Its usage names a reset only by its hour, so it'd differ from day to day.
            CLAUDE,
            TURNED_OFF,
            CODEX,
            of_codex,
            AGY,
            "\n[[account]]\nname = \"empty\"\nharness = \"codex\"\nagents = []\n\n",
            &local("served", &format!("file://{}", served.display()), "example-model-30b"),
            &local("broken", &format!("file://{}", broken.display()), "example-model-9b"),
            &local("unset", "$LAB_SERVER/v1/models", "$LAB_MODEL"),
            models,
            "\n[fallbacks]\nscout = \"unset-agent\"\n",
            fallbacks,
        ]
        .concat()
    };
    let usual = roster("", "builder = \"served-agent\"\n");
    sandbox.user_roster(&usual);
    let mut document = Document::new(&sandbox, "agents-and-capacity.txt");
    let listings = |document: &mut Document| {
        for command in ["agents", "capacity"] {
            document.brigade(&[command]);
            document.brigade(&[command, "--json"]);
        }
    };
    listings(&mut document);

    // builder's account is full, with a run waiting on it, and scout's limited.
    let filler = document.held("codex", &["builder", "go"]);
    let waiting = document.detached(&[], &["builder", "go"]);
    document.brigade_with(&[(FAKE_LIMIT, "agy")], &["run", "scout", "--no-fallback", "go"]);
    document.brigade_with(
        &[(FAKE_LIMIT, "agy")],
        &["run", "scout", "--no-fallback", "--model", "example-model", "go"],
    );
    listings(&mut document);
    // Its reset time has passed, and a run tries scout's limit.
    run_out_backoffs(&sandbox, "agy", Some(&filler));
    listings(&mut document);
    // The waiting run would fall back to served-agent on its worker's next look.
    let worker = sandbox.worker(&waiting);
    unsafe { libc::kill(worker, libc::SIGSTOP) };
    sandbox.user_roster(&roster(TURNED_OFF, ""));
    document.brigade(&["capacity"]);
    document.brigade(&["capacity", "--json"]);
    sandbox.user_roster(&usual);
    unsafe { libc::kill(worker, libc::SIGCONT) };
    sandbox.brigade(&["cancel", &waiting]);
    sandbox.brigade(&["cancel", &filler]);

    // With every quota read, codex's is used up.
    edit_account(&sandbox, "agy", |state| *state = AccountState::default());
    document.brigade(&["agents", "--refresh"]);
    document.brigade(&["agents", "--refresh", "--json"]);
    document.brigade(&["capacity", "--refresh"]);
    document.brigade(&["capacity", "--refresh", "--json"]);
    document.matches_checked_in();
}

/// A run with no options is refused when any route it would try needs an unset
/// variable: its agent's first, a later one, or its fallback's. The listings
/// and the refusal name the same route.
#[test]
fn agents_whose_runs_need_a_variable() {
    let agent = |name: &str, model: &str| {
        format!("[[account.agent]]\nname = \"{name}\"\nmodel = \"{model}\"\ndescription = \"Example {name}\"\n")
    };
    // The built-in accounts, whose agents would change this with every new model.
    let turned_off = |account: &str| format!("[[account]]\nname = \"{account}\"\n{TURNED_OFF}");
    let sandbox = sandbox_with(&[
        &turned_off("claude"),
        &turned_off("codex"),
        &turned_off("agy"),
        "[[account]]\nname = \"home\"\nharness = \"claude\"\n",
        &agent("on-first", "$LAB_MODEL"),
        &agent("on-later", "example-model-30b"),
        &agent("on-fallback", "example-model-30b"),
        &agent("on-fallbacks-later", "example-model-30b"),
        &agent("on-both", "example-model-30b"),
        &agent("on-every", "$LAB_MODEL"),
        &agent("on-none", "example-model-30b"),
        "[[account]]\nname = \"lab\"\nharness = \"codex\"\n",
        &agent("on-first", "example-model-70b"),
        &agent("on-later", "$LAB_MODEL"),
        &agent("on-both", "$LAB_MODEL"),
        &agent("on-only", "$LAB_MODEL"),
        "[[account]]\nname = \"proxy\"\nharness = \"claude\"\nenv = { ANTHROPIC_BASE_URL = \"$LAB_SERVER\" }\n",
        &agent("on-every", "$LAB_MODEL"),
        "[fallbacks]\non-fallback = \"on-only\"\non-fallbacks-later = \"on-later\"\non-both = \"on-only\"\n\
         on-only = \"on-first\"\non-none = \"on-fallback\"\n",
    ]);
    let mut document = Document::new(&sandbox, "agents-unset-variable.txt");
    let mut server = document.serve(&[]);
    document.brigade(&["agents"]);
    document.brigade(&["agents", "--json"]);
    document.brigade(&["capacity"]);
    document.call(&mut server, "agents", json!({}));
    for agent in [
        "on-first",
        "on-later",
        "on-fallback",
        "on-fallbacks-later",
        "on-both",
        "on-every",
        "on-only",
    ] {
        document.refused(&mut server, &[], json!({ "agent": agent, "task": "go" }));
    }
    document.brigade_with(&[("LAB_MODEL", " ")], &["agents"]);
    document.brigade_with(&[("LAB_MODEL", "example-model-9b")], &["agents"]);
    assert!(document.runs.is_empty(), "a refused run started: {:?}", document.runs);
    document.matches_checked_in();
}

#[test]
fn an_accounts_usage_and_limits_until_they_are_cleared() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "capacity-clear.txt");
    document.brigade(&["run", "planner", "go"]);
    document.brigade(&["capacity"]);
    document.brigade(&["capacity", "--json"]);
    edit_account(&sandbox, "claude", |state| {
        state.limit = Some(limit_until_years_ahead("You've hit your weekly limit"));
        let used_up = Quota {
            name: "Weekly".into(),
            window: Window::Minutes(10_080),
            used: 1.0,
            resets_at: Some(YEARS_AHEAD),
            covers: Covers::All,
        };
        state.record_quotas(vec![used_up], now());
    });
    document.brigade(&["capacity"]);
    document.brigade(&["capacity", "--clear", "claude"]);
    document.brigade(&["capacity", "--clear", "claude"]);
    document.brigade_with(&[(FAKE_LIMIT, "agy")], &["run", "scout", "go"]);
    document.brigade(&["capacity", "--clear", "agy", "--json"]);
    for json in [&[][..], &["--json"]] {
        fs::write(sandbox.root().join("state/brigade/accounts/agy.json"), "not json").unwrap();
        document.brigade(&[&["capacity", "--clear", "agy"], json].concat());
    }
    document.brigade(&["capacity", "--clear", "home"]);
    sandbox.user_roster("[[account]]\nname = \"agy\"\nenabled = false\n");
    document.brigade(&["capacity", "--clear", "agy"]);
    document.matches_checked_in();
}

/// What a refresh can't read or record, and a clear that can't save, as each
/// command and tool says it.
#[test]
fn a_refresh_or_a_clear_that_fails() {
    let sandbox = Sandbox::new();
    let served = sandbox.root().join("models.json");
    fs::write(&served, r#"{ "data": [{ "id": "example-model-30b" }] }"#).unwrap();
    let models_url = format!("models_url = \"file://{}\"\n", served.display());
    let needs_variable = "env = { LAB_HOME = \"$LAB_HOME\" }\n";
    sandbox.user_roster(&[CATALOG, CLAUDE, needs_variable, CODEX, AGY, &models_url].concat());
    // A directory in the place of its lock keeps the account from changing.
    fs::create_dir_all(sandbox.root().join("state/brigade/accounts/agy.lock")).unwrap();
    let mut document = Document::new(&sandbox, "refresh-problems.txt");
    let mut server = document.serve(&[]);
    for listing in ["agents", "capacity"] {
        document.brigade(&[listing, "--refresh"]);
        document.brigade(&[listing, "--refresh", "--json"]);
        document.call(&mut server, listing, json!({ "refresh": true }));
    }
    document.brigade(&["capacity", "--clear", "agy"]);
    document.brigade(&["capacity", "--clear", "agy", "--json"]);
    document.call(&mut server, "clear_limits", json!({ "account": "agy" }));
    document.matches_checked_in();
}

/// Every reason a run is refused for before it starts, as the command line
/// and as the `run` tool say it.
#[test]
fn refused_runs() {
    let sandbox = Sandbox::new();
    sandbox.user_roster(&format!(
        r#"{CATALOG}
[[catalog]]
name = "sleeper"
description = "Turned off"
models = {{ agy = "example-sleeper" }}

[[catalog]]
name = "twin"
description = "Turned off on one of its accounts"
models = {{ claude = "example-twin", agy = "example-twin" }}

[[catalog]]
name = "steady"
description = "Takes one effort"
models = {{ claude = "example-steady", agy = "example-steady" }}
efforts = {{ claude = ["low"], agy = ["low"] }}

[[catalog]]
name = "roamer"
description = "Runs on a server of its own too"
models = {{ claude = "example-roamer", codex = "example-roamer" }}

[[harness]]
name = "plain"
program = "muse-code"
args = ["--model", "{{model}}"]
[harness.output]
format = "text"

[[account]]
name = "claude"
harness = "claude"
agents = ["planner", "twin", "steady", "roamer"]

[[account]]
name = "codex"
harness = "codex"
agents = ["builder"]

[[account]]
name = "agy"
harness = "agy"
agents = ["scout", "planner", "sleeper", "twin", "steady"]
disabled_agents = ["sleeper", "twin"]

[[account]]
name = "home"
harness = "claude"
agents = ["planner"]
enabled = false

[[account]]
name = "lab"
harness = "codex"
agents = ["roamer"]
env = {{ OPENAI_BASE_URL = "$LAB_SERVER" }}
[[account.agent]]
name = "lab-agent"
model = "example-model-30b"
description = "On a server"

[[account]]
name = "plain"
harness = "plain"
[[account.agent]]
name = "plain"
model = "plain-1"
description = "A CLI that prints only its reply"

[fallbacks]
scout = "lab-agent"
"#
    ));
    let mut document = Document::new(&sandbox, "run-refused.txt");
    let mut server = document.serve(&[]);
    let missing = sandbox.root().join("missing");
    let file = sandbox.root().join("file");
    fs::write(&file, "").unwrap();
    let new_repo = sandbox.root().join("new-repo");
    fs::create_dir_all(&new_repo).unwrap();
    sandbox.git_in(&new_repo, &["init", "-q", "-b", "main"]);
    for arguments in [
        json!({ "agent": "gpt", "task": "go" }),
        json!({ "agent": "spare", "task": "go" }),
        json!({ "agent": "sleeper", "task": "go" }),
        json!({ "agent": "builder", "task": "go", "account": "work" }),
        json!({ "agent": "planner", "task": "go", "account": "home" }),
        json!({ "agent": "planner", "task": "go", "account": "codex" }),
        json!({ "agent": "twin", "task": "go", "account": "agy" }),
        json!({ "agent": "planner", "task": "go", "resume": "a-session" }),
        json!({ "agent": "scout", "task": "go", "effort": "ultra" }),
        json!({ "agent": "steady", "task": "go", "effort": "high" }),
        json!({ "agent": "plain", "task": "go", "effort": "high" }),
        json!({ "agent": "plain", "task": "go", "resume": "a-session" }),
        json!({ "agent": "builder", "task": "go", "fallback": "builder" }),
        json!({ "agent": "builder", "task": "go", "fallback": "gpt" }),
        json!({ "agent": "builder", "task": "go", "fallback": "spare" }),
        json!({ "agent": "builder", "task": "go", "fallback": "sleeper" }),
        json!({ "agent": "lab-agent", "task": "go" }),
        json!({ "agent": "roamer", "task": "go" }),
        json!({ "agent": "builder", "task": "go", "fallback": "lab-agent" }),
        json!({ "agent": "scout", "task": "go" }),
        json!({ "agent": "builder", "task": "go", "model": " " }),
        json!({ "agent": "builder", "task": "go", "resume": " " }),
        json!({ "agent": "builder", "task": "go", "worktree": true }),
        json!({ "agent": "builder", "task": "go", "worktree": true, "write": true, "resume": "a-session" }),
        json!({ "agent": "builder", "task": "go", "fallback": "planner", "resume": "a-session" }),
        json!({ "agent": "builder", "task": "go", "fallback": "planner", "no_fallback": true }),
        json!({ "agent": "builder", "task": " " }),
        json!({ "agent": "builder", "task": "go", "cwd": missing }),
        json!({ "agent": "builder", "task": "go", "cwd": file }),
        json!({ "agent": "builder", "task": "go", "worktree": true, "write": true }),
        json!({ "agent": "builder", "task": "go", "worktree": true, "write": true, "cwd": new_repo }),
    ] {
        document.refused(&mut server, &[], arguments);
    }
    let uncommitted = sandbox.repo().join("uncommitted");
    fs::create_dir_all(&uncommitted).unwrap();
    document.refused(
        &mut server,
        &[],
        json!({ "agent": "builder", "task": "go", "worktree": true, "write": true, "cwd": uncommitted }),
    );
    let runs = sandbox.root().join("state/brigade/runs");
    fs::create_dir_all(runs.parent().unwrap()).unwrap();
    fs::write(&runs, "").unwrap();
    document.refused(&mut server, &[], json!({ "agent": "builder", "task": "go" }));
    fs::remove_file(&runs).unwrap();

    for env in [[("BRIGADE_DEPTH", "2")], [("CODEX_SANDBOX", "seatbelt")]] {
        let mut server = document.serve(&env);
        document.refused(&mut server, &env, json!({ "agent": "builder", "task": "go" }));
    }
    let no_git = sandbox.root().join("bin").display().to_string();
    let env = [("PATH", no_git.as_str())];
    let mut server = document.serve(&env);
    let arguments = json!({ "agent": "builder", "task": "go", "worktree": true, "write": true });
    document.refused(&mut server, &env, arguments);
    assert!(document.runs.is_empty(), "a refused run started: {:?}", document.runs);
    document.matches_checked_in();
}

#[test]
fn rosters_with_something_wrong() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "roster-problems.txt");
    let mut server = document.serve(&[]);
    let mut listed = |document: &mut Document| {
        document.brigade(&["agents"]);
        document.call(&mut server, "agents", json!({}));
    };
    sandbox.user_roster("[[broken");
    listed(&mut document);
    sandbox.user_roster("[[account]]\nname = \"agy\"\nmax_run = 1\n");
    listed(&mut document);
    sandbox.user_roster(&[CATALOG, CLAUDE, "[[account]]\nname = \"claude\"\n"].concat());
    listed(&mut document);
    fs::remove_file(sandbox.user_roster_file()).unwrap();
    fs::create_dir_all(sandbox.user_roster_file()).unwrap();
    listed(&mut document);
    fs::remove_dir(sandbox.user_roster_file()).unwrap();

    // Ones that load, with what does nothing in them.
    sandbox.user_roster("[[account]]\nname = \"claude\"\n");
    document.brigade(&["capacity", "--clear", "claude"]);
    sandbox.user_roster(&[CATALOG, CLAUDE, CODEX, AGY, "disabled_agents = [\"planer\"]\n"].concat());
    document.brigade(&["run", "scout", "go"]);
    document.brigade(&["capacity"]);
    document.brigade(&["capacity", "--json"]);
    document.matches_checked_in();
}

/// State brigade can't read, as each command and tool that needs it says so.
#[test]
fn state_that_cant_be_read() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "state-problems.txt");
    let mut server = document.serve(&[]);
    document.brigade(&["wait", "builder-000000"]);
    document.brigade(&["cancel", "builder-000000"]);
    for tool in ["wait", "cancel"] {
        document.call(&mut server, tool, json!({ "run": "builder-000000" }));
        document.call(&mut server, tool, json!({ "run": "../builder" }));
    }

    document.brigade(&["run", "builder", "go"]);
    let run = document.last_run();
    let both = |document: &mut Document, server: &mut Server| {
        document.brigade(&["wait", &run]);
        document.call(server, "wait", json!({ "run": run }));
    };
    let record = sandbox.run_dir(&run).join("run.json");
    let kept = fs::read_to_string(&record).unwrap();
    let mut other: Value = serde_json::from_str(&kept).unwrap();
    other["version"] = json!(1);
    fs::write(&record, other.to_string()).unwrap();
    both(&mut document, &mut server);
    fs::write(&record, "not json").unwrap();
    both(&mut document, &mut server);
    fs::write(&record, kept).unwrap();
    fs::write(sandbox.run_dir(&run).join("result.json"), "not json").unwrap();
    both(&mut document, &mut server);

    fs::write(sandbox.root().join("state/brigade/accounts/codex.json"), "not json").unwrap();
    for listing in ["agents", "capacity"] {
        document.brigade(&[listing]);
        document.call(&mut server, listing, json!({}));
    }
    document.brigade(&["run", "builder", "go"]);
    let run = document.last_run();
    document.brigade(&["wait", &run, "--json"]);
    document.call(&mut server, "wait", json!({ "run": run }));
    document.call(&mut server, "clear_limits", json!({ "account": "codex" }));

    await_ends_logged(&sandbox, 2);
    let events = sandbox.root().join("state/brigade/events.jsonl");
    fs::remove_file(&events).unwrap();
    fs::create_dir_all(&events).unwrap();
    document.brigade(&["run", "builder", "go"]);
    document.call(&mut server, "next_event", json!({}));
    document.request(
        &mut server,
        "events/poll",
        json!({ "name": "run_finished", "cursor": "0" }),
    );
    document.matches_checked_in();
}

#[test]
fn installing_subagents() {
    // Each host gets one at most: brigade removes several in the order the
    // file system lists them.
    let sandbox = sandbox_with(&[CATALOG, CODEX]);
    let mut document = Document::new(&sandbox, "install-agents.txt");
    document.brigade(&["install-agents"]);
    let account = |switch: &str| {
        format!(
            "[[account]]\nname = \"local\"\nharness = \"codex\"\n{switch}[[account.agent]]\nname = \"lab-agent\"\n\
             model = \"example-model-30b\"\ndescription = \"Example Local\"\n"
        )
    };
    sandbox.user_roster(&account("enabled = false\n"));
    document.brigade(&["install-agents"]);
    let users_own = sandbox.root().join(".codex/agents/lab-agent.toml");
    fs::create_dir_all(users_own.parent().unwrap()).unwrap();
    fs::write(&users_own, "name = \"mine\"\n").unwrap();
    sandbox.user_roster(&account(""));
    document.brigade(&["install-agents"]);
    document.brigade(&["install-agents"]);
    sandbox.user_roster("");
    document.brigade(&["install-agents"]);
    fs::create_dir_all(sandbox.root().join(".claude/agents/lab-agent.md")).unwrap();
    sandbox.user_roster(&account(""));
    document.brigade(&["install-agents"]);
    document.matches_checked_in();
}

/// How a session opens in each protocol, and requests that aren't ones
/// brigade takes.
#[test]
fn an_mcp_session() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "mcp-session.txt");
    let mut server = document.serve(&[]);
    document.request(&mut server, "ping", json!({}));
    for version in ["2025-06-18", "2020-01-01"] {
        document.request(
            &mut server,
            "initialize",
            json!({ "protocolVersion": version, "clientInfo": { "name": "example-host" } }),
        );
    }
    document.request(&mut server, "server/discover", json!({}));
    document.request(
        &mut server,
        "ping",
        json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2027-01-01" } }),
    );
    document.request(&mut server, "tools/find", json!({}));
    document.request(&mut server, "tools/call", json!({ "name": "stroll", "arguments": {} }));
    document.request(
        &mut server,
        "tools/call",
        json!({ "name": "runs", "arguments": ["done"] }),
    );
    document.request(&mut server, "events/poll", json!({ "name": "lunch", "cursor": null }));
    document.request(
        &mut server,
        "events/poll",
        json!({ "name": "limit_hit", "cursor": "soon" }),
    );
    document.request(
        &mut server,
        "events/poll",
        json!({ "name": "limit_hit", "arguments": { "account": "agy" } }),
    );
    document.text.push_str("> {\"jsonrpc\"\n");
    writeln!(server.stdin, "{{\"jsonrpc\"").unwrap();
    document.receive(&mut server);
    document.matches_checked_in();
}

#[test]
fn what_the_mcp_server_offers() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "mcp-tools.txt");
    let mut server = document.serve(&[]);
    document.request(&mut server, "tools/list", json!({}));
    document.request(&mut server, "events/list", json!({}));
    document.matches_checked_in();
}

#[test]
fn arguments_an_mcp_tool_cant_take() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "mcp-refused.txt");
    let mut server = document.serve(&[]);
    let work = sandbox.work();
    for (tool, arguments) in [
        ("run", json!({ "agent": "builder" })),
        (
            "run",
            json!({ "agent": "builder", "task": "go", "cwd": work, "write": "yes" }),
        ),
        (
            "run",
            json!({ "agent": "builder", "task": "go", "cwd": work, "effort": "extreme" }),
        ),
        (
            "run",
            json!({ "agent": "builder", "task": "go", "cwd": work, "bogus": 1 }),
        ),
        ("run", json!({ "agent": "builder", "task": "go", "cwd": "work" })),
        ("run", json!({ "agent": "builder", "task": "go" })),
        ("runs", json!({ "state": "over" })),
        ("wait", json!({ "run": "builder-000000", "timeout": -1 })),
        ("wait", json!({ "run": "builder-000000", "timeout": "soon" })),
        ("agents", json!({ "refresh": "now" })),
        ("next_event", json!({ "cursor": "soon" })),
        ("clear_limits", json!({})),
        ("clear_limits", json!({ "account": "home" })),
    ] {
        document.call(&mut server, tool, arguments);
    }

    // A host that offers its roots, and answers with an error, none and two.
    document.request(
        &mut server,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "roots": {} },
            "clientInfo": { "name": "example-host", "title": "Example Host" },
        }),
    );
    let root = |dir: &str| json!({ "uri": format!("file://{}", sandbox.root().join(dir).display()) });
    for answer in [
        json!({ "error": { "code": -32603, "message": "no" } }),
        json!({ "result": { "roots": [] } }),
        json!({ "result": { "roots": [root("work"), root("bin")] } }),
    ] {
        let run = json!({ "name": "run", "arguments": { "agent": "builder", "task": "go" } });
        let asked = document.request(&mut server, "tools/call", run);
        assert_eq!(asked["method"], "roots/list");
        let mut answer = answer;
        answer["jsonrpc"] = json!("2.0");
        answer["id"] = asked["id"].clone();
        document.send(&mut server, &answer);
        document.receive(&mut server);
    }
    document.matches_checked_in();
}

#[test]
fn runs_over_mcp() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "mcp-runs.txt");
    let mut server = document.serve(HELD);
    let go = |agent: &str| json!({ "agent": agent, "task": "go", "cwd": sandbox.work() });
    let id = |started: &Value| started["run"]["id"].clone();

    document.call(&mut server, "next_event", json!({}));
    let first = document.call(&mut server, "run", go("builder"));
    sandbox.harness_pid("codex");
    document.call(&mut server, "wait", json!({ "run": id(&first), "timeout": 0 }));
    let second = document.call(&mut server, "run", go("builder"));
    document.call(&mut server, "wait", json!({ "run": id(&second), "timeout": 0 }));
    document.call(&mut server, "cancel", json!({ "run": id(&second) }));
    document.call(&mut server, "cancel", json!({ "run": id(&second) }));
    await_ends_logged(&sandbox, 1);
    sandbox.release("codex");
    document.call(&mut server, "wait", json!({ "run": id(&first) }));
    await_ends_logged(&sandbox, 2);
    document.call(
        &mut server,
        "next_event",
        json!({ "cursor": first["cursor"], "timeout": 0 }),
    );
    document.call(&mut server, "next_event", json!({ "cursor": "2", "timeout": 0 }));
    document.request(
        &mut server,
        "events/poll",
        json!({ "name": "run_finished", "cursor": "0", "maxEvents": 1 }),
    );
    document.request(
        &mut server,
        "events/poll",
        json!({ "name": "run_finished", "cursor": null }),
    );
    age_run(&sandbox, second["run"]["id"].as_str().unwrap(), 1);
    document.call(&mut server, "runs", json!({}));
    document.call(&mut server, "runs", json!({ "state": "cancelled" }));
    document.call(&mut server, "runs", json!({ "state": "waiting" }));

    let stream = server.request("events/stream", json!({ "name": "run_finished", "cursor": "0" }));
    document.send(&mut server, &stream);
    for _ in ["active", "first event", "second event"] {
        document.receive(&mut server);
    }
    document.matches_checked_in();
}

#[test]
fn limits_over_mcp() {
    let sandbox = usual_sandbox();
    let mut document = Document::new(&sandbox, "mcp-limits.txt");
    let mut server = document.serve(&[(FAKE_LIMIT, "agy")]);
    let go = json!({ "agent": "scout", "task": "go", "cwd": sandbox.work() });
    let limited = document.call(&mut server, "run", go);
    document.call(&mut server, "wait", json!({ "run": limited["run"]["id"] }));
    await_ends_logged(&sandbox, 1);
    document.call(&mut server, "agents", json!({}));
    document.call(&mut server, "capacity", json!({}));
    let hit = document.call(&mut server, "next_event", json!({ "cursor": "0", "timeout": 0 }));
    document.call(&mut server, "clear_limits", json!({ "account": "agy" }));
    document.call(
        &mut server,
        "next_event",
        json!({ "cursor": hit["cursor"], "timeout": 0 }),
    );
    document.request(
        &mut server,
        "events/poll",
        json!({ "name": "limit_hit", "cursor": "0" }),
    );

    // A used-up quota, and an account's limit with a reset time.
    let used_up = Quota {
        name: "Weekly".into(),
        window: Window::Named("weekly".into()),
        used: 1.0,
        resets_at: Some(YEARS_AHEAD),
        covers: Covers::All,
    };
    edit_account(&sandbox, "codex", |state| state.record_quotas(vec![used_up], now()));
    edit_account(&sandbox, "claude", |state| {
        state.limit = Some(limit_until_years_ahead("You've hit your weekly limit"));
    });
    document.call(&mut server, "next_event", json!({ "cursor": "3", "timeout": 0 }));
    document.matches_checked_in();
}
