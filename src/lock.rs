//! An exclusive lock on a file, held until it's dropped, so only one brigade
//! process at a time changes what the file guards.

use std::fs;
use std::os::fd::AsRawFd;
use std::path::Path;

pub struct FileLock {
    _file: fs::File,
}

pub fn lock(path: &Path) -> Result<FileLock, String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| format!("can't open {}: {e}", path.display()))?;
    // SAFETY: flock on a file descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!("can't lock {}", path.display()));
    }
    Ok(FileLock { _file: file })
}

pub fn write_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    fs::write(&tmp, contents)
        .and_then(|()| fs::rename(&tmp, path))
        .map_err(|e| format!("can't write {}: {e}", path.display()))
}
