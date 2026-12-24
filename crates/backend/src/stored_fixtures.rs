//! The files brigade keeps between runs, as users have them on disk: one
//! directory of `tests/fixtures/stored/` for each format, one file for each
//! case. A test beside each format's code reads every one and writes it back
//! with `assert_kept`, so a change to a byte of what's stored fails there.

use std::fs;
use std::path::{Path, PathBuf};

/// The formats with a test that reads their directory.
const FORMATS: [&str; 5] = ["account", "events", "result", "run", "worktree"];

/// The directory is the workspace's, above whichever crate this is built in.
fn stored() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .map(|dir| dir.join("tests/fixtures/stored"))
        .find(|dir| dir.is_dir())
        .expect("tests/fixtures/stored in the workspace")
}

fn listed(dir: PathBuf) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    paths
}

/// Checks that `rewrite`, which reads a file's bytes and returns what brigade
/// writes for what it read, gives back every file of `format` as it is.
pub(crate) fn assert_kept(format: &str, rewrite: impl Fn(&[u8]) -> Vec<u8>) {
    assert!(FORMATS.contains(&format), "{format} isn't one of FORMATS");
    let files = listed(stored().join(format));
    assert!(!files.is_empty(), "no {format} files to check");
    for file in files {
        // Shown with the panic of a `rewrite` that can't read the file.
        println!("reading {}", file.display());
        let kept = fs::read(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        let written = rewrite(&kept);
        assert!(
            written == kept,
            "{} is written back as\n{}\nand not as it is\n{}",
            file.display(),
            String::from_utf8_lossy(&written),
            String::from_utf8_lossy(&kept)
        );
    }
}

#[test]
fn every_stored_fixture_is_in_a_format_a_test_reads() {
    let formats: Vec<PathBuf> = FORMATS.iter().map(|format| stored().join(format)).collect();
    assert_eq!(listed(stored()), formats);
}
