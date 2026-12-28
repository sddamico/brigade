//! An exclusive lock on a file, held until it's dropped, so only one brigade
//! process at a time changes what the file guards.

use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub(crate) struct FileLock {
    file: fs::File,
}

pub(crate) fn lock(path: &Path) -> Result<FileLock, String> {
    hold(open(path)?, path)
}

/// The lock on the file `path`, or None while someone else holds it.
pub(crate) fn try_lock(path: &Path) -> Result<Option<FileLock>, String> {
    let file = open(path)?;
    // SAFETY: flock on a file descriptor the lock owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(FileLock { file }));
    }
    let error = io::Error::last_os_error();
    match error.kind() == io::ErrorKind::WouldBlock {
        true => Ok(None),
        false => Err(format!("can't lock {}: {error}", path.display())),
    }
}

/// Opens the file `path` to lock it, making it if it isn't there.
fn open(path: &Path) -> Result<fs::File, String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    }
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| format!("can't open {}: {e}", path.display()))
}

/// A lock on directory `dir` itself, which needs no write access to it.
pub(crate) fn lock_dir(dir: &Path) -> Result<FileLock, String> {
    let file = fs::File::open(dir).map_err(|e| format!("can't open {}: {e}", dir.display()))?;
    hold(file, dir)
}

/// As `lock_dir`, or None when it can't be had within `patience`.
pub(crate) fn lock_dir_within(dir: &Path, patience: Duration) -> Option<FileLock> {
    let file = fs::File::open(dir).ok()?;
    let started = Instant::now();
    loop {
        // SAFETY: flock on a file descriptor the lock owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Some(FileLock { file });
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock || started.elapsed() >= patience {
            return None;
        }
        // flock can't be given a time to stop waiting.
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn hold(file: fs::File, path: &Path) -> Result<FileLock, String> {
    // SAFETY: flock on a file descriptor the lock owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!("can't lock {}", path.display()));
    }
    Ok(FileLock { file })
}

/// Whether a process holds the lock on the file `path`, or None when there's
/// no file there to hold.
pub(crate) fn is_held(path: &Path) -> Option<bool> {
    let file = fs::File::open(path).ok()?;
    // SAFETY: flock on a file descriptor this function owns, which it closes,
    // and so unlocks, as it returns.
    let free = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0;
    Some(!free)
}

/// Hands the lock to a process as one of its standard streams: it's held
/// until that process is gone too, however it goes.
impl From<FileLock> for Stdio {
    fn from(lock: FileLock) -> Stdio {
        lock.file.into()
    }
}

/// Replaces `path`'s contents in one step. Each write goes through a temporary
/// file of its own, since several processes renew the same lease: with a
/// shared one, a writer could empty it between another's write and rename.
pub fn write_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let mut tmp = path.as_os_str().to_os_string();
    let write = WRITES.fetch_add(1, Ordering::Relaxed);
    tmp.push(format!(".{}-{write}.tmp", std::process::id()));
    #[expect(clippy::disallowed_methods, reason = "this is the write the atomic one is made of")]
    let written = fs::write(&tmp, contents);
    written.and_then(|()| fs::rename(&tmp, path)).map_err(|e| {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the write's own error is the one to report"
        )]
        let _ = fs::remove_file(&tmp);
        format!("can't write {}: {e}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_on_a_directory_is_waited_for_only_so_long() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock_dir(dir.path()).unwrap();
        assert!(lock_dir_within(dir.path(), Duration::from_millis(50)).is_none());
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| lock_dir_within(dir.path(), Duration::from_secs(60)).is_some());
            drop(held);
            assert!(waiting.join().unwrap());
        });
    }

    #[test]
    fn concurrent_writers_never_leave_the_file_empty_or_fail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lease");
        write_atomic(&path, b"1000000000").unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..500 {
                        write_atomic(&path, b"1000000000").unwrap();
                    }
                });
            }
            for _ in 0..2_000 {
                assert_eq!(fs::read(&path).unwrap(), b"1000000000");
            }
        });
    }
}
