//! Process trees and lineages, read from `ps` so the same code works on Linux
//! and macOS.
//!
//! Stopping a harness means stopping everything it started. Codex runs each
//! tool command in a session of its own, out of reach of a signal to the
//! harness's process group, and a command is reparented away from the harness
//! the moment the harness exits. So the process tree is listed before any
//! signal goes out, and every process and process group in it is signalled.

use crate::worker_log::note;
use std::collections::{BTreeSet, HashMap};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// `ps` gives a process's age in whole seconds.
const START_SLACK: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
pub struct Tree {
    pids: BTreeSet<i32>,
    groups: BTreeSet<i32>,
    /// Each process's start time as `ps` gives it, which tells a process apart
    /// from a later one that reused its pid.
    starts: HashMap<i32, String>,
}

impl Tree {
    /// `root` and its descendants as `ps` sees them now. When `ps` can't be
    /// read, the tree is only the root's process group, and the worker's log
    /// says so the first time.
    pub fn of(root: i32) -> Tree {
        static NOTED: AtomicBool = AtomicBool::new(false);
        let table = process_table().unwrap_or_else(|error| {
            if !NOTED.swap(true, Ordering::SeqCst) {
                note(&format!(
                    "can't list the harness's processes, so only its process group is stopped: {error}"
                ));
            }
            Vec::new()
        });
        let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
        let mut group_of = HashMap::new();
        let mut start_of = HashMap::new();
        for row in &table {
            children.entry(row.ppid).or_default().push(row.pid);
            group_of.insert(row.pid, row.pgid);
            start_of.insert(row.pid, row.start.clone());
        }
        let mut tree = Tree::default();
        let mut pending = vec![root];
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
        tree
    }

    pub fn merge(&mut self, other: Tree) {
        self.pids.extend(other.pids);
        self.groups.extend(other.groups);
        self.starts.extend(other.starts);
    }

    /// The tree's processes with their start times, to save and stop later.
    pub fn saved(&self) -> Vec<(i32, String)> {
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
    /// Returns how many processes it stopped.
    pub fn kill_left(saved: &[(i32, String)], harness: i32, recorded: Option<SystemTime>) -> Result<usize, String> {
        let table = process_table()?;
        let is_saved = |row: &Row| saved.iter().any(|(pid, start)| *pid == row.pid && *start == row.start);
        let in_a_tree = saved.iter().any(|(pid, _)| *pid == harness);
        let since_recorded = recorded
            .filter(|_| !in_a_tree)
            .map(|at| at.elapsed().unwrap_or_default());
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
        Ok(group.len().saturating_add(outside.len()))
    }

    pub fn signal(&self, signal: libc::c_int) {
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
pub fn pid(id: u32) -> i32 {
    i32::try_from(id).expect("a pid fits in pid_t")
}

/// SIGTERM to everything the harness started, then SIGKILL to whatever is left.
pub fn stop(child: &mut Child, grace: Duration) {
    let pid = pid(child.id());
    let mut tree = Tree::of(pid);
    tree.signal(libc::SIGTERM);
    let started = Instant::now();
    let mut exited = false;
    while started.elapsed() < grace {
        if let Ok(Some(_)) = child.try_wait() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let reason = if exited {
        "it stopped on SIGTERM"
    } else {
        "it was still running after SIGTERM, so it got SIGKILL"
    };
    note(reason);
    // Whatever the harness started while it was shutting down.
    tree.merge(Tree::of(pid));
    tree.signal(libc::SIGKILL);
    #[expect(
        clippy::let_underscore_must_use,
        reason = "it was just killed, and its exit status says nothing more"
    )]
    let _ = child.wait();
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

pub fn is_alive(pid: i32) -> bool {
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
    /// How long ago it started. None when `ps` prints something else.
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
    let output = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid=,etime=,lstart="])
        .output()
        .map_err(|e| format!("can't run ps: {e}"))?;
    if !output.status.success() {
        return Err(format!("ps failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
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
        .collect())
}

/// `ps`'s elapsed time, `[[dd-]hh:]mm:ss`.
fn elapsed(etime: &str) -> Option<Duration> {
    let (days, clock) = etime.split_once('-').unwrap_or(("0", etime));
    let days = days.parse::<u64>().ok()?;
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
    use std::os::unix::process::CommandExt;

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
        let another_start = (pid, "another start".to_string());
        assert_eq!(Tree::kill_left(&[another_start], pid, Some(now)), Ok(0));
        assert!(harness.try_wait().unwrap().is_none());

        let left_by_an_earlier_attempt = (i32::MAX, "gone".to_string());
        assert_eq!(Tree::kill_left(&[left_by_an_earlier_attempt], pid, Some(now)), Ok(1));
        harness.wait().unwrap();
    }

    #[test]
    fn reads_the_elapsed_time_ps_prints() {
        let secs = |etime| elapsed(etime).map(|age| age.as_secs());
        assert_eq!(secs("00:07"), Some(7));
        assert_eq!(secs("12:34"), Some(12 * 60 + 34));
        assert_eq!(secs("01:02:03"), Some(3_723));
        assert_eq!(secs("9-07:42:34"), Some(9 * 86_400 + 7 * 3_600 + 42 * 60 + 34));
        assert_eq!(secs("-"), None);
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
