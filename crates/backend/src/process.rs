//! Process trees and lineages, read from `ps` so the same code works on Linux
//! and macOS.
//!
//! Stopping a harness means stopping everything it started. Codex runs each
//! tool command in a session of its own, out of reach of a signal to the
//! harness's process group, and a command is reparented away from the harness
//! the moment the harness exits. So the process tree is listed before any
//! signal goes out, and every process and process group in it is signalled.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

/// `ps` gives a process's age in whole seconds.
const START_SLACK: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
pub(crate) struct Tree {
    pids: BTreeSet<i32>,
    groups: BTreeSet<i32>,
    /// Each process's start time as `ps` gives it, which tells a process apart
    /// from a later one that reused its pid.
    starts: HashMap<i32, String>,
}

impl Tree {
    /// `root` and its descendants as `ps` sees them now, or why it can't be
    /// read.
    pub(crate) fn of(root: i32) -> Result<Tree, String> {
        Tree::default().relisted(root)
    }

    /// What there is to stop when `ps` can't be read: `root` and its process
    /// group.
    fn group(root: i32) -> Tree {
        Tree {
            pids: BTreeSet::from([root]),
            groups: BTreeSet::from([root]),
            starts: HashMap::new(),
        }
    }

    /// `root`, the processes of this tree that are still running, and the
    /// descendants of each, as `ps` sees them now. A process whose parent has
    /// exited is found only through this tree.
    pub(crate) fn relisted(&self, root: i32) -> Result<Tree, String> {
        let table = process_table()?;
        let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
        let mut group_of = HashMap::new();
        let mut start_of = HashMap::new();
        for row in &table {
            children.entry(row.ppid).or_default().push(row.pid);
            group_of.insert(row.pid, row.pgid);
            start_of.insert(row.pid, row.start.clone());
        }
        let mut tree = Tree::default();
        let still_running = self
            .starts
            .iter()
            .filter(|&(pid, start)| start_of.get(pid) == Some(start))
            .map(|(&pid, _)| pid);
        let mut pending: Vec<i32> = still_running.chain([root]).collect();
        while let Some(pid) = pending.pop() {
            if !tree.pids.insert(pid) {
                continue;
            }
            if let Some(&pgid) = group_of.get(&pid) {
                tree.groups.insert(pgid);
            }
            if let Some(start) = start_of.get(&pid) {
                tree.starts.insert(pid, start.clone());
            }
            pending.extend(children.get(&pid).into_iter().flatten());
        }
        // The root's group always counts, even once the root has exited.
        tree.groups.insert(root);
        Ok(tree)
    }

    pub(crate) fn merge(&mut self, other: Tree) {
        self.pids.extend(other.pids);
        self.groups.extend(other.groups);
        self.starts.extend(other.starts);
    }

    /// The tree's processes with their start times, to save and stop later.
    pub(crate) fn saved(&self) -> Vec<(i32, String)> {
        let mut saved: Vec<(i32, String)> = self.starts.iter().map(|(&pid, start)| (pid, start.clone())).collect();
        saved.sort();
        saved
    }

    /// SIGKILLs what a harness that is gone left running: its process group
    /// `harness`, then whatever of its saved tree is still running in a
    /// session of its own. The group is left alone if its pid now belongs to a
    /// process other than the saved one (a pid isn't reused while its group
    /// has members), and a saved process if its start time no longer matches.
    /// A worker can die after starting the harness and before saving it in a
    /// tree. The harness is then known by having started by `recorded`, when
    /// the worker noted its pid, or None once the harness is known to be gone.
    /// Once the clock has been set back to before that, as when a machine with
    /// no battery for it restarts, nothing tells it from another process.
    /// Returns how many processes it stopped.
    pub(crate) fn kill_left(
        saved: &[(i32, String)],
        harness: i32,
        recorded: Option<SystemTime>,
    ) -> Result<usize, String> {
        Ok(Tree::kill_listed(&process_table()?, saved, harness, recorded))
    }

    /// `kill_left`, of the processes `table` lists.
    fn kill_listed(table: &[Row], saved: &[(i32, String)], harness: i32, recorded: Option<SystemTime>) -> usize {
        let is_saved = |row: &Row| saved.iter().any(|(pid, start)| *pid == row.pid && *start == row.start);
        let in_a_tree = saved.iter().any(|(pid, _)| *pid == harness);
        let since_recorded = recorded.filter(|_| !in_a_tree).and_then(|at| match at.elapsed() {
            Ok(since) => Some(since),
            Err(ahead) => (ahead.duration() <= START_SLACK).then_some(Duration::ZERO),
        });
        let started_by_then = |row: &Row| {
            since_recorded.is_some_and(|since| row.age.is_some_and(|age| age.saturating_add(START_SLACK) >= since))
        };
        let reused = table
            .iter()
            .any(|row| row.pid == harness && !is_saved(row) && !started_by_then(row));
        let group: Vec<i32> = match reused {
            true => Vec::new(),
            false => table
                .iter()
                .filter(|row| row.pgid == harness)
                .map(|row| row.pid)
                .collect(),
        };
        if !group.is_empty() {
            // SAFETY: killpg only sends a signal, to a group just checked to be the harness's.
            unsafe {
                libc::killpg(harness, libc::SIGKILL);
            }
        }
        let outside: Vec<i32> = table
            .iter()
            .filter(|row| is_saved(row) && !group.contains(&row.pid))
            .map(|row| row.pid)
            .collect();
        for &pid in &outside {
            // SAFETY: kill only sends a signal, to a process just checked to be the one saved.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        group.len().saturating_add(outside.len())
    }

    pub(crate) fn signal(&self, signal: libc::c_int) {
        // SAFETY: kill and killpg only send signals; a process that is already
        // gone just fails with ESRCH.
        unsafe {
            for &group in &self.groups {
                libc::killpg(group, signal);
            }
            for &pid in &self.pids {
                libc::kill(pid, signal);
            }
        }
    }
}

/// A process id as libc and `ps` have it.
#[expect(
    clippy::expect_used,
    reason = "std makes it from the kernel's own pid_t, which is an i32"
)]
pub(crate) fn pid(id: u32) -> i32 {
    i32::try_from(id).expect("a pid fits in pid_t")
}

/// What it took to stop a harness.
#[derive(Debug)]
pub(crate) struct Stopped {
    /// It exited on SIGTERM, before it had to be killed.
    pub(crate) on_sigterm: bool,
    /// Why its processes couldn't be listed, which left only its process group
    /// to stop.
    pub(crate) unlisted: Option<String>,
}

/// SIGTERM to everything the harness started, then SIGKILL to whatever is left.
pub(crate) fn stop(child: &mut Child, grace: Duration) -> Stopped {
    let pid = pid(child.id());
    let mut unlisted = None;
    let mut listed = || {
        Tree::of(pid).unwrap_or_else(|error| {
            unlisted = Some(error);
            Tree::group(pid)
        })
    };
    let mut tree = listed();
    tree.signal(libc::SIGTERM);
    let started = Instant::now();
    let mut on_sigterm = false;
    while started.elapsed() < grace {
        if let Ok(Some(_)) = child.try_wait() {
            on_sigterm = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // Whatever the harness started while it was shutting down.
    tree.merge(listed());
    tree.signal(libc::SIGKILL);
    #[expect(
        clippy::let_underscore_must_use,
        reason = "it was just killed, and its exit status says nothing more"
    )]
    let _ = child.wait();
    Stopped { on_sigterm, unlisted }
}

/// How often `run_until` looks whether its program has exited.
const EXIT_POLL: Duration = Duration::from_millis(100);

/// How often `run_until` lists its program's processes, to know the ones that
/// are left when it exits.
const RELIST: Duration = Duration::from_millis(500);

/// How a program `run_until` ran came to its end.
#[derive(Debug)]
pub(crate) enum Ended<T> {
    /// It printed the line that answers, and was stopped then.
    Answered(T),
    /// It exited without that line, having printed this.
    Exited {
        success: bool,
        stdout: String,
        stderr: String,
    },
    TimedOut,
    /// Its caller said to stop.
    Stopped,
}

/// Runs `command` until it exits, prints a line on stdout that `answer` makes
/// something of, `timeout` runs out or `stopped` says so. Whichever it is, everything it started
/// is killed then, in sessions of their own too. Two things get past that: a
/// session begun less than `RELIST` before the program exits, and any session
/// of its own when `ps` can't be read. The program gets `input` on its stdin,
/// which stays open while it runs. The error is why it couldn't start.
pub(crate) fn run_until<T>(
    command: &mut Command,
    input: Option<String>,
    answer: impl Fn(&str) -> Option<T>,
    timeout: Duration,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Ended<T>> {
    enum End<T> {
        Answered(T),
        Exited,
        TimedOut,
        Stopped,
    }

    let started = Instant::now();
    let left = || timeout.saturating_sub(started.elapsed());
    let mut child = command
        .stdin(match input {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    // The thread's result is the pipe, so it stays open until this is dropped.
    let stdin = child.stdin.take().zip(input).map(|(mut pipe, input)| {
        std::thread::spawn(move || {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a program that exits early closes the pipe, and what it printed tells the story"
            )]
            let _ = pipe.write_all(input.as_bytes());
            pipe
        })
    });
    #[expect(clippy::expect_used, reason = "it was just spawned with this piped")]
    let stdout = lines_of(child.stdout.take().expect("stdout is piped"));
    #[expect(clippy::expect_used, reason = "it was just spawned with this piped")]
    let stderr = lines_of(child.stderr.take().expect("stderr is piped"));

    let root = pid(child.id());
    let mut tree = Tree::group(root);
    let mut listed_at = started;
    let mut printed = String::new();
    let end = loop {
        match stdout.recv_timeout(EXIT_POLL) {
            Ok(line) => match answer(&line) {
                Some(answer) => break End::Answered(answer),
                None => printed.push_str(&line),
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(EXIT_POLL),
        }
        if has_exited(&child) {
            break End::Exited;
        }
        if left().is_zero() {
            break End::TimedOut;
        }
        if stopped() {
            break End::Stopped;
        }
        if listed_at.elapsed() >= RELIST {
            tree = tree.relisted(root).unwrap_or(tree);
            listed_at = Instant::now();
        }
    };
    // Until the program is reaped, its pid, and so its process group's id,
    // can't go to another process.
    tree.relisted(root)
        .unwrap_or_else(|_| Tree::group(root))
        .signal(libc::SIGKILL);
    let success = child.wait().is_ok_and(|status| status.success());
    drop(stdin);

    match end {
        End::Answered(answer) => Ok(Ended::Answered(answer)),
        End::TimedOut => Ok(Ended::TimedOut),
        End::Stopped => Ok(Ended::Stopped),
        End::Exited => {
            let (Some(rest), Some(stderr)) = (rest_of(&stdout, left), rest_of(&stderr, left)) else {
                return Ok(Ended::TimedOut);
            };
            Ok(match rest.split_inclusive('\n').find_map(answer) {
                Some(answer) => Ended::Answered(answer),
                None => Ended::Exited {
                    success,
                    stdout: printed + &rest,
                    stderr,
                },
            })
        }
    }
}

/// Reads `pipe` line by line on a thread of its own, so its reader can give up
/// at a deadline, and a program that fills one pipe isn't stuck waiting.
fn lines_of(pipe: impl Read + Send + 'static) -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut pipe = BufReader::new(pipe);
        loop {
            let mut line = Vec::new();
            let read = pipe.read_until(b'\n', &mut line);
            // What came before the pipe broke is still what the program said.
            if line.is_empty() || tx.send(String::from_utf8_lossy(&line).into_owned()).is_err() || read.is_err() {
                return;
            }
        }
    });
    rx
}

/// The lines still to come, or None if the pipe is open once no time is left.
fn rest_of(lines: &Receiver<String>, left: impl Fn() -> Duration) -> Option<String> {
    let mut rest = String::new();
    loop {
        match lines.recv_timeout(left()) {
            Ok(line) => rest.push_str(&line),
            Err(RecvTimeoutError::Disconnected) => return Some(rest),
            Err(RecvTimeoutError::Timeout) => return None,
        }
    }
}

/// Whether `child` has exited, leaving it unreaped.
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

/// A signal by its name, or by its number when it's one that rarely ends a
/// process.
pub fn signal_name(signal: i32) -> String {
    let name = match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGTERM => "SIGTERM",
        other => return format!("signal {other}"),
    };
    name.to_string()
}

pub(crate) fn is_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The latest trapped signal in this process.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signal: libc::c_int) {
    SIGNAL.store(signal, Ordering::SeqCst);
}

pub struct SignalTrap;

impl SignalTrap {
    pub fn install(signals: &[i32]) -> Self {
        let handler: extern "C" fn(libc::c_int) = on_signal;
        #[expect(clippy::as_conversions, reason = "libc takes the handler's address as an integer")]
        let handler = handler as libc::sighandler_t;
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            for &signal in signals {
                libc::signal(signal, handler);
            }
        }
        Self
    }

    pub fn signal(&self) -> Option<i32> {
        let signal = SIGNAL.load(Ordering::SeqCst);
        (signal != 0).then_some(signal)
    }
}

/// Whoever started this process, and whoever started them, as (pid, parent)
/// links. A waiter compares it against the live table: when a link breaks, the
/// caller is gone even if the shell in between survived. Claude Code runs Bash
/// through a process of its own, so a killed host can leave the shell alive and
/// reparented while the waiter's own parent never changes.
#[derive(Debug)]
pub struct Lineage {
    links: Vec<(i32, i32)>,
}

const LINEAGE_DEPTH: usize = 3;

impl Lineage {
    pub fn of_self() -> Result<Lineage, String> {
        let parents = parents()?;
        let mut links = Vec::new();
        let mut pid = pid(std::process::id());
        while links.len() < LINEAGE_DEPTH {
            match parents.get(&pid) {
                Some(&ppid) if ppid > 1 => {
                    links.push((pid, ppid));
                    pid = ppid;
                }
                _ => break,
            }
        }
        Ok(Lineage { links })
    }

    pub fn is_broken(&self) -> Result<bool, String> {
        let parents = parents()?;
        Ok(self.links.iter().any(|(pid, ppid)| parents.get(pid) != Some(ppid)))
    }
}

fn parents() -> Result<HashMap<i32, i32>, String> {
    Ok(process_table()?.into_iter().map(|row| (row.pid, row.ppid)).collect())
}

struct Row {
    pid: i32,
    ppid: i32,
    pgid: i32,
    /// The least it can have been running for once `ps` was done, to the
    /// second. None when `ps` prints something else.
    age: Option<Duration>,
    start: String,
}

/// Whether this process is inside Codex's Linux sandbox, which runs each
/// command in a pid namespace of its own with `codex-linux-sandbox` as its
/// process 1. Everything in the namespace ends with that command. A command the
/// user approved to run unsandboxed isn't in one, though Codex still sets its
/// sandbox variables for it.
pub fn in_codex_linux_sandbox() -> bool {
    std::fs::read("/proc/1/cmdline").is_ok_and(|cmdline| is_codex_sandbox(&cmdline))
}

/// Whether a process's command line, as `/proc` gives it, is the sandbox's.
fn is_codex_sandbox(cmdline: &[u8]) -> bool {
    let program = cmdline.split(|&b| b == 0).next().unwrap_or_default();
    program.rsplit(|&b| b == b'/').next() == Some(b"codex-linux-sandbox".as_slice())
}

fn process_table() -> Result<Vec<Row>, String> {
    listed_by(Command::new("ps"))
}

fn listed_by(mut ps: Command) -> Result<Vec<Row>, String> {
    let cant_run = |e: io::Error| format!("can't run ps: {e}");
    let ps = ps
        .args(["-A", "-o", "pid=,ppid=,pgid=,etime=,lstart="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(cant_run)?;
    let (started, ps_pid) = (Instant::now(), pid(ps.id()));
    let output = ps.wait_with_output().map_err(cant_run)?;
    let took = started.elapsed();
    if !output.status.success() {
        return Err(format!("ps failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    let mut table: Vec<Row> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let mut number = || fields.next()?.parse::<i32>().ok();
            let (pid, ppid, pgid) = (number()?, number()?, number()?);
            let age = elapsed(fields.next()?);
            let start = fields.collect::<Vec<_>>().join(" ");
            Some(Row {
                pid,
                ppid,
                pgid,
                age,
                start,
            })
        })
        .collect();
    // On a busy machine `ps` can be done long after it read the ages. The age
    // it gives itself says when it read them, to the second.
    let ps_age = table.iter().find(|row| row.pid == ps_pid).and_then(|row| row.age);
    let since_read = ps_age.map_or(Duration::ZERO, |age| {
        took.saturating_sub(age.saturating_add(Duration::from_secs(1)))
    });
    for row in &mut table {
        row.age = row.age.map(|age| age.saturating_add(since_read));
    }
    Ok(table)
}

/// Longer than any machine has been up.
const LONGEST_UPTIME_DAYS: u64 = 36_500;

/// `ps`'s elapsed time, `[[dd-]hh:]mm:ss`. A process that started while `ps`
/// was looking is zero seconds old, but some versions on Linux go below zero
/// there and print a million years.
fn elapsed(etime: &str) -> Option<Duration> {
    let (days, clock) = etime.split_once('-').unwrap_or(("0", etime));
    let days = days.parse::<u64>().ok()?;
    if days > LONGEST_UPTIME_DAYS {
        return Some(Duration::ZERO);
    }
    let clock: Vec<&str> = clock.split(':').collect();
    let (hours, rest) = match clock.as_slice() {
        [hours, rest @ ..] if rest.len() == 2 => (hours.parse::<u64>().ok()?, rest),
        rest if rest.len() == 2 => (0, rest),
        _ => return None,
    };
    let mut secs = days.checked_mul(24)?.checked_add(hours)?;
    for part in rest {
        secs = secs.checked_mul(60)?.checked_add(part.parse::<u64>().ok()?)?;
    }
    Some(Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_harness_its_worker_never_saved_in_a_tree_is_stopped_unless_its_pid_was_reused() {
        let mut harness = Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        let pid = pid(harness.id());
        #[expect(
            clippy::disallowed_methods,
            reason = "it's compared with the start of a real process"
        )]
        let now = SystemTime::now();

        let long_before_it_started = now - Duration::from_secs(60);
        assert_eq!(Tree::kill_left(&[], pid, Some(long_before_it_started)), Ok(0));
        assert_eq!(Tree::kill_left(&[], pid, None), Ok(0));
        let before_the_clock_went_back = now + Duration::from_secs(60);
        assert_eq!(Tree::kill_left(&[], pid, Some(before_the_clock_went_back)), Ok(0));
        let another_start = (pid, "another start".to_string());
        assert_eq!(Tree::kill_left(&[another_start], pid, Some(now)), Ok(0));
        assert!(harness.try_wait().unwrap().is_none());

        let left_by_an_earlier_attempt = (i32::MAX, "gone".to_string());
        assert_eq!(Tree::kill_left(&[left_by_an_earlier_attempt], pid, Some(now)), Ok(1));
        harness.wait().unwrap();
    }

    /// What `ps` lists when `script` runs it, as `ps "$@"`.
    fn listed_by_script(script: &str) -> Vec<Row> {
        let mut ps = sh(script);
        ps.arg("sh");
        listed_by(ps).unwrap()
    }

    #[test]
    fn a_harness_its_worker_never_saved_is_stopped_however_long_ps_takes() {
        let mut harness = Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        let pid = pid(harness.id());
        #[expect(
            clippy::disallowed_methods,
            reason = "it's compared with the start of a real process"
        )]
        let recorded = SystemTime::now();
        let table = listed_by_script(r#"ps "$@"; sleep 4"#);
        let stopped = Tree::kill_listed(&table, &[], pid, Some(recorded));
        harness.kill().unwrap();
        harness.wait().unwrap();
        assert_eq!(stopped, 1);
    }

    #[test]
    fn a_reused_pid_is_left_alone_however_long_ps_takes() {
        #[expect(
            clippy::disallowed_methods,
            reason = "it's compared with the start of a real process"
        )]
        let recorded = SystemTime::now() - Duration::from_secs(3);
        let mut reused = Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        let pid = pid(reused.id());
        let stopped = [r#"sleep 4; ps "$@""#, r#"ps "$@"; sleep 4"#]
            .map(|script| Tree::kill_listed(&listed_by_script(script), &[], pid, Some(recorded)));
        reused.kill().unwrap();
        reused.wait().unwrap();
        assert_eq!(stopped, [0, 0]);
    }

    #[test]
    fn reads_the_elapsed_time_ps_prints() {
        let secs = |etime| elapsed(etime).map(|age| age.as_secs());
        assert_eq!(secs("00:07"), Some(7));
        assert_eq!(secs("12:34"), Some(12 * 60 + 34));
        assert_eq!(secs("01:02:03"), Some(3_723));
        assert_eq!(secs("9-07:42:34"), Some(9 * 86_400 + 7 * 3_600 + 42 * 60 + 34));
        assert_eq!(secs("-"), None);
        // What Ubuntu 24.04's prints for a process that started after it read the clock.
        assert_eq!(secs("441077234-00:18:40"), Some(0));
    }

    /// A harness that does `on_term` when it's told to stop, once it's ready to.
    fn harness(dir: &std::path::Path, on_term: &str) -> Child {
        let harness = Command::new("sh")
            .args([
                "-c",
                &format!("trap '{on_term}' TERM; touch up; while :; do sleep 0.05; done"),
            ])
            .current_dir(dir)
            .process_group(0)
            .spawn()
            .unwrap();
        while !dir.join("up").exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        harness
    }

    #[test]
    fn a_harness_told_to_stop_gets_time_to_tidy_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut harness = harness(dir.path(), "sleep 0.5; touch tidied; exit");
        stop(&mut harness, Duration::from_secs(30));
        assert!(dir.path().join("tidied").exists());
    }

    #[test]
    fn what_a_harness_starts_while_it_stops_is_stopped_too() {
        let dir = tempfile::tempdir().unwrap();
        // In a session of its own, out of reach of a signal to the harness's group.
        let on_term =
            r#"python3 -c "import os, time; os.setsid(); open(\"away\", \"w\"); time.sleep(60)" & echo $! > late"#;
        let mut harness = harness(dir.path(), on_term);
        stop(&mut harness, Duration::from_secs(3));
        assert!(dir.path().join("away").exists(), "it didn't start in time to tell");
        let late: i32 = std::fs::read_to_string(dir.path().join("late"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let stopped = Instant::now();
        while is_alive(late) {
            assert!(stopped.elapsed() < Duration::from_secs(10), "it outlived the harness");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_relisted_tree_keeps_a_known_process_only_while_its_still_the_same_one() {
        let mut known = Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        let mut root = Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        let (known_pid, root_pid) = (pid(known.id()), pid(root.id()));
        let seen = Tree::of(known_pid).unwrap();
        let of_a_reused_pid = Tree {
            starts: HashMap::from([(known_pid, "another start".to_string())]),
            ..Tree::default()
        };
        let kept = seen.relisted(root_pid);
        let reused = of_a_reused_pid.relisted(root_pid);
        for child in [&mut known, &mut root] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        let kept = kept.unwrap();
        assert_eq!(kept.pids, BTreeSet::from([known_pid, root_pid]));
        assert_eq!(kept.groups, BTreeSet::from([known_pid, root_pid]));
        let reused = reused.unwrap();
        assert_eq!(reused.pids, BTreeSet::from([root_pid]));
        assert_eq!(reused.groups, BTreeSet::from([root_pid]));
    }

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn a_program_is_stopped_at_the_line_that_answers_with_its_stdin_open_until_then() {
        // It would exit without answering if its stdin closed after the question.
        let script = "exec 3<&0; read question; echo noise; (read more <&3; kill $$) &
                      sleep 1; echo \"to $question\"; wait";
        let answer = |line: &str| line.trim_end().strip_prefix("to ").map(str::to_string);
        let ended = run_until(
            &mut sh(script),
            Some("ping\n".into()),
            answer,
            Duration::from_secs(60),
            &|| false,
        )
        .unwrap();
        assert!(
            matches!(&ended, Ended::Answered(answer) if answer == "ping"),
            "{ended:?}"
        );
    }

    #[test]
    fn an_answer_a_program_exits_right_after_still_counts() {
        let answer = |line: &str| line.trim_end().parse::<u32>().ok();
        for script in ["echo 7", "printf 7"] {
            let ended = run_until(&mut sh(script), None, answer, Duration::from_secs(60), &|| false).unwrap();
            assert!(matches!(ended, Ended::Answered(7)), "{script}: {ended:?}");
        }
    }

    #[test]
    fn a_program_that_exits_without_an_answer_gives_all_it_printed() {
        let mut program = sh("echo one; echo two; echo why >&2; exit 3");
        let ended = run_until(&mut program, None, |_| None::<()>, Duration::from_secs(60), &|| false).unwrap();
        let Ended::Exited {
            success,
            stdout,
            stderr,
        } = ended
        else {
            panic!("{ended:?}");
        };
        assert_eq!(
            (success, stdout.as_str(), stderr.as_str()),
            (false, "one\ntwo\n", "why\n")
        );
    }

    #[test]
    fn a_program_is_stopped_with_what_it_started_in_a_session_of_its_own() {
        let mut program = Command::new("python3");
        program.args([
            "-c",
            "import os, time\nif os.fork() == 0:\n    os.setsid()\n    print(os.getpid(), flush=True)\ntime.sleep(60)",
        ]);
        let away = |line: &str| line.trim_end().parse::<i32>().ok();
        let ended = run_until(&mut program, None, away, Duration::from_secs(60), &|| false).unwrap();
        let Ended::Answered(away) = ended else {
            panic!("{ended:?}");
        };
        let stopped = Instant::now();
        while is_alive(away) {
            assert!(stopped.elapsed() < Duration::from_secs(10), "it outlived the program");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn codexs_sandbox_is_known_by_its_first_process() {
        for sandbox in [
            &b"codex-linux-sandbox\0--sandbox-policy\0{}\0"[..],
            b"/opt/codex/codex-linux-sandbox\0",
        ] {
            assert!(is_codex_sandbox(sandbox));
        }
        for other in [&b"/sbin/init\0splash\0"[..], b"sh\0codex-linux-sandbox\0", b""] {
            assert!(!is_codex_sandbox(other));
        }
    }
}
