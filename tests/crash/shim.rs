//! Preloaded into brigade (`LD_PRELOAD`), it makes the Nth thing one brigade
//! process does to the world the last, or fails it. A step is a call that
//! changes a file, starts a process or sends a signal; reads aren't counted.
//! It works on the binary as built, so brigade needs no hook of its own, and
//! no step can be missed for lack of one.
//!
//! - `CRASH_IN`: the subcommand of the process to act in, such as `__exec`.
//!   Every other process, git and the harness among them, is left alone.
//! - `CRASH_AT`: the step to act on, from 1. 0 only traces.
//! - `CRASH_HOW`: `kill` before the step, `fail` it with `ENOSPC`, or `torn`:
//!   half of a write reaches the file, and then it fails.
//! - `CRASH_TRACE`: a file that gets a line per step.

#![cfg(target_os = "linux")]
#![expect(
    clippy::as_conversions,
    clippy::disallowed_methods,
    clippy::undocumented_unsafe_blocks,
    clippy::missing_safety_doc,
    reason = "each function stands in for libc's own, with its contract, in a test's process"
)]

use libc::{c_char, c_int, c_void, mode_t, pid_t, size_t, ssize_t};
use std::ffi::{CStr, CString};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Clone, Copy, PartialEq)]
enum How {
    Kill,
    Fail,
    Torn,
}

struct Plan {
    at: u32,
    how: How,
    trace: c_int,
    /// A process forked from the one to act in, on its way to exec, isn't it.
    pid: pid_t,
}

static PLAN: OnceLock<Option<Plan>> = OnceLock::new();
static STEPS: AtomicU32 = AtomicU32::new(0);

/// Calls the libc function that this file's `$name` stands in for.
macro_rules! real {
    ($name:literal, $type:ty, $($arg:expr),*) => {{
        static REAL: OnceLock<usize> = OnceLock::new();
        let address = *REAL.get_or_init(|| unsafe { libc::dlsym(libc::RTLD_NEXT, $name.as_ptr()) }.addr());
        assert!(address != 0, "libc has no {:?}", $name);
        let real = unsafe { std::mem::transmute::<usize, $type>(address) };
        unsafe { real($($arg),*) }
    }};
}

type Open = unsafe extern "C" fn(*const c_char, c_int, mode_t) -> c_int;
type OpenAt = unsafe extern "C" fn(c_int, *const c_char, c_int, mode_t) -> c_int;
type Write = unsafe extern "C" fn(c_int, *const c_void, size_t) -> ssize_t;
type Path1 = unsafe extern "C" fn(*const c_char) -> c_int;
type Path2 = unsafe extern "C" fn(*const c_char, *const c_char) -> c_int;
type PathMode = unsafe extern "C" fn(*const c_char, mode_t) -> c_int;
type Path2At = unsafe extern "C" fn(c_int, *const c_char, c_int, *const c_char) -> c_int;
type PathModeAt = unsafe extern "C" fn(c_int, *const c_char, mode_t) -> c_int;
type UnlinkAt = unsafe extern "C" fn(c_int, *const c_char, c_int) -> c_int;
type Fork = unsafe extern "C" fn() -> pid_t;
type Kill = unsafe extern "C" fn(pid_t, c_int) -> c_int;
type Spawn = unsafe extern "C" fn(
    *mut pid_t,
    *const c_char,
    *const libc::posix_spawn_file_actions_t,
    *const libc::posix_spawnattr_t,
    *const *mut c_char,
    *const *mut c_char,
) -> c_int;

fn raw_write(fd: c_int, bytes: &[u8]) -> ssize_t {
    real!(c"write", Write, fd, bytes.as_ptr().cast(), bytes.len())
}

fn var(name: &CStr) -> Option<String> {
    let value = unsafe { libc::getenv(name.as_ptr()) };
    (!value.is_null()).then(|| unsafe { CStr::from_ptr(value) }.to_string_lossy().into_owned())
}

fn plan() -> Option<&'static Plan> {
    let plan = PLAN.get_or_init(|| {
        let process = var(c"CRASH_IN")?;
        let mut args = std::env::args();
        let program = args.next()?;
        if program.rsplit('/').next() != Some("brigade") || args.next()? != process {
            return None;
        }
        let trace = var(c"CRASH_TRACE").and_then(|path| CString::new(path).ok());
        Some(Plan {
            at: var(c"CRASH_AT")?.parse().ok()?,
            how: match var(c"CRASH_HOW").as_deref() {
                Some("fail") => How::Fail,
                Some("torn") => How::Torn,
                _ => How::Kill,
            },
            trace: trace.map_or(-1, |path| {
                let flags = libc::O_CREAT | libc::O_APPEND | libc::O_WRONLY | libc::O_CLOEXEC;
                real!(c"open64", Open, path.as_ptr(), flags, 0o600)
            }),
            pid: unsafe { libc::getpid() },
        })
    });
    plan.as_ref().filter(|plan| plan.pid == unsafe { libc::getpid() })
}

/// Counts a step, and says how it should fail, if it should.
fn step(what: &str, on: &str) -> Option<How> {
    let plan = plan()?;
    let n = STEPS.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    raw_write(plan.trace, format!("{n} {what} {on}\n").as_bytes());
    if n != plan.at {
        return None;
    }
    if plan.how == How::Kill {
        real!(c"kill", Kill, plan.pid, libc::SIGKILL);
        loop {
            unsafe { libc::pause() };
        }
    }
    Some(plan.how)
}

fn text(path: *const c_char) -> String {
    unsafe { CStr::from_ptr(path) }.to_string_lossy().into_owned()
}

fn no_space() -> c_int {
    unsafe { *libc::__errno_location() = libc::ENOSPC };
    -1
}

fn changes(flags: c_int) -> bool {
    flags & (libc::O_CREAT | libc::O_TRUNC) != 0
}

// Rust calls the 64-bit names, and Blood the plain ones, which are the same functions here.

#[expect(
    invalid_runtime_symbol_definitions,
    reason = "Rust can't define one that takes the mode only sometimes, and here it's an argument like the others"
)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
    unsafe { open64(path, flags, mode) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn openat(dir: c_int, path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
    unsafe { openat64(dir, path, flags, mode) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn open64(path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
    if changes(flags) && step("open", &text(path)).is_some() {
        return no_space();
    }
    real!(c"open64", Open, path, flags, mode)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn openat64(dir: c_int, path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
    if changes(flags) && step("open", &text(path)).is_some() {
        return no_space();
    }
    real!(c"openat64", OpenAt, dir, path, flags, mode)
}

/// A write to a regular file, which leaves out what brigade prints to a pipe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn write(fd: c_int, bytes: *const c_void, len: size_t) -> ssize_t {
    let to_a_file = fd > libc::STDERR_FILENO && plan().is_some() && {
        let mut stat: libc::stat64 = unsafe { std::mem::zeroed() };
        unsafe { libc::fstat64(fd, &raw mut stat) == 0 && stat.st_mode & libc::S_IFMT == libc::S_IFREG }
    };
    if to_a_file {
        let link = std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap_or_default();
        match step("write", &link.to_string_lossy()) {
            Some(How::Torn) => {
                real!(c"write", Write, fd, bytes, len / 2);
                return no_space() as ssize_t;
            }
            Some(How::Fail | How::Kill) => return no_space() as ssize_t,
            None => {}
        }
    }
    real!(c"write", Write, fd, bytes, len)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rename(from: *const c_char, to: *const c_char) -> c_int {
    if step("rename", &text(to)).is_some() {
        return no_space();
    }
    real!(c"rename", Path2, from, to)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn renameat(from_dir: c_int, from: *const c_char, to_dir: c_int, to: *const c_char) -> c_int {
    if step("rename", &text(to)).is_some() {
        return no_space();
    }
    real!(c"renameat", Path2At, from_dir, from, to_dir, to)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unlink(path: *const c_char) -> c_int {
    if step("unlink", &text(path)).is_some() {
        return no_space();
    }
    real!(c"unlink", Path1, path)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unlinkat(dir: c_int, path: *const c_char, flags: c_int) -> c_int {
    if step("unlinkat", &text(path)).is_some() {
        return no_space();
    }
    real!(c"unlinkat", UnlinkAt, dir, path, flags)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rmdir(path: *const c_char) -> c_int {
    if step("rmdir", &text(path)).is_some() {
        return no_space();
    }
    real!(c"rmdir", Path1, path)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mkdir(path: *const c_char, mode: mode_t) -> c_int {
    if step("mkdir", &text(path)).is_some() {
        return no_space();
    }
    real!(c"mkdir", PathMode, path, mode)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mkdirat(dir: c_int, path: *const c_char, mode: mode_t) -> c_int {
    if step("mkdir", &text(path)).is_some() {
        return no_space();
    }
    real!(c"mkdirat", PathModeAt, dir, path, mode)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn chmod(path: *const c_char, mode: mode_t) -> c_int {
    if step("chmod", &text(path)).is_some() {
        return no_space();
    }
    real!(c"chmod", PathMode, path, mode)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fork() -> pid_t {
    if step("fork", "").is_some() {
        return no_space();
    }
    real!(c"fork", Fork,)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn posix_spawnp(
    pid: *mut pid_t,
    program: *const c_char,
    actions: *const libc::posix_spawn_file_actions_t,
    attributes: *const libc::posix_spawnattr_t,
    argv: *const *mut c_char,
    env: *const *mut c_char,
) -> c_int {
    // What it runs, as `git worktree`: past its options and their values.
    let arg = |n| unsafe { *argv.add(n) };
    let mut words = vec![text(program)];
    let mut n = 1;
    while !arg(n).is_null() && words.len() < 6 {
        words.push(text(arg(n)));
        n = n.wrapping_add(1);
    }
    if step("spawn", &words.join(" ").replace('\n', " ")).is_some() {
        return libc::ENOSPC;
    }
    real!(c"posix_spawnp", Spawn, pid, program, actions, attributes, argv, env)
}

/// A signal, not the check with 0 that a process is there.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kill(pid: pid_t, signal: c_int) -> c_int {
    if signal != 0 && step("kill", &pid.to_string()).is_some() {
        return no_space();
    }
    real!(c"kill", Kill, pid, signal)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn killpg(group: pid_t, signal: c_int) -> c_int {
    if signal != 0 && step("killpg", &group.to_string()).is_some() {
        return no_space();
    }
    real!(c"killpg", Kill, group, signal)
}
