//! Installs forwarders for the user's own agents into each harness's user-level
//! agents directory, which the published plugin can't do: it doesn't know the
//! user's roster.

use crate::settings::Settings;
use brigade_domain::harness::Host;
use brigade_domain::vars::UnsetVar;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Marks a forwarder `brigade install-agents` wrote, so it only ever rewrites
/// or removes its own files among the user's other agents.
pub const INSTALLED_MARK: &str =
    "Written by `brigade install-agents` from your brigade roster, which rewrites or removes it.";

/// One forwarder `brigade install-agents` writes into a host's agents directory.
pub struct InstalledFile {
    pub file: String,
    pub contents: String,
}

#[derive(Debug, PartialEq)]
pub enum Change {
    Wrote(PathBuf),
    /// A forwarder for an agent that's no longer in the roster.
    Removed(PathBuf),
    /// A file with a forwarder's name that brigade didn't write, left alone.
    NotOurs(PathBuf),
}

#[derive(Debug, PartialEq)]
pub enum Installed {
    Changed(Vec<Change>),
    /// Every host has the forwarders the roster gives it.
    UpToDate,
    /// No host is given a forwarder, and none was left to remove.
    NoneToInstall,
}

/// An install that stopped part-way: what it changed before the error.
#[derive(Debug)]
pub struct Failed {
    pub done: Vec<Change>,
    pub error: InstallError,
}

#[derive(Debug)]
pub enum InstallError {
    /// A host's directory needs a variable that isn't set.
    Unset(UnsetVar),
    /// A host's directory, or a file in it.
    File {
        path: PathBuf,
        doing: Doing,
        error: io::Error,
    },
}

/// What an install was doing to a file or directory when it failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Doing {
    Reading,
    Creating,
    Writing,
    Removing,
}

impl Doing {
    fn to(self, path: &Path) -> impl FnOnce(io::Error) -> InstallError {
        move |error| InstallError::File {
            path: path.to_path_buf(),
            doing: self,
            error,
        }
    }
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InstallError::Unset(unset) => write!(f, "{unset}"),
            InstallError::File { path, doing, error } => {
                let verb = match doing {
                    Doing::Reading => "read",
                    Doing::Creating => "create",
                    Doing::Writing => "write",
                    Doing::Removing => "remove",
                };
                write!(f, "can't {verb} {}: {error}", path.display())
            }
        }
    }
}

/// Writes each host's forwarders into its agents directory, rewrites the ones
/// that changed and removes the ones it's no longer given. Every host's
/// directory is found before anything is written, so a host whose directory
/// can't be named changes nothing.
pub fn install(settings: &Settings, forwarders: Vec<(Host, Vec<InstalledFile>)>) -> Result<Installed, Failed> {
    let hosts = forwarders
        .into_iter()
        .map(|(host, forwarders)| Ok((settings.agents_dir(&host)?, forwarders)))
        .collect::<Result<Vec<_>, UnsetVar>>()
        .map_err(|error| Failed {
            done: Vec::new(),
            error: InstallError::Unset(error),
        })?;
    let mut changes = Vec::new();
    for (dir, forwarders) in &hosts {
        if let Err(error) = sync(dir, forwarders, &mut changes) {
            return Err(Failed { done: changes, error });
        }
    }
    Ok(if !changes.is_empty() {
        Installed::Changed(changes)
    } else if hosts.iter().any(|(_, forwarders)| !forwarders.is_empty()) {
        Installed::UpToDate
    } else {
        Installed::NoneToInstall
    })
}

/// Brings one host's directory in line with its forwarders, adding what it
/// changed to `changes` as it goes.
fn sync(dir: &Path, forwarders: &[InstalledFile], changes: &mut Vec<Change>) -> Result<(), InstallError> {
    let wanted: BTreeMap<&str, &str> = forwarders
        .iter()
        .map(|f| (f.file.as_str(), f.contents.as_str()))
        .collect();
    for path in installed(dir)? {
        let file = path.file_name().map(|f| f.to_string_lossy().into_owned());
        if !file.is_some_and(|f| wanted.contains_key(f.as_str())) {
            fs::remove_file(&path).map_err(Doing::Removing.to(&path))?;
            changes.push(Change::Removed(path));
        }
    }
    for (file, contents) in wanted {
        let path = dir.join(file);
        match if_there(fs::read(&path)).map_err(Doing::Reading.to(&path))? {
            Some(existing) if existing == contents.as_bytes() => {}
            Some(existing) if !is_ours(&existing) => changes.push(Change::NotOurs(path)),
            Some(_) | None => {
                fs::create_dir_all(dir).map_err(Doing::Creating.to(dir))?;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a rename would replace a symlink the user keeps the file behind"
                )]
                fs::write(&path, contents).map_err(Doing::Writing.to(&path))?;
                changes.push(Change::Wrote(path));
            }
        }
    }
    Ok(())
}

/// The forwarders brigade wrote in `dir` earlier.
fn installed(dir: &Path) -> Result<Vec<PathBuf>, InstallError> {
    let Some(entries) = if_there(fs::read_dir(dir)).map_err(Doing::Reading.to(dir))? else {
        return Ok(Vec::new());
    };
    let mut ours = Vec::new();
    for entry in entries {
        let path = entry.map_err(Doing::Reading.to(dir))?.path();
        let metadata = if_there(fs::metadata(&path)).map_err(Doing::Reading.to(&path))?;
        if !metadata.is_some_and(|metadata| metadata.is_file()) {
            continue;
        }
        let contents = if_there(fs::read(&path)).map_err(Doing::Reading.to(&path))?;
        if contents.is_some_and(|contents| is_ours(&contents)) {
            ours.push(path);
        }
    }
    // A directory lists its files in no set order.
    ours.sort();
    Ok(ours)
}

/// What a read found, or nothing when there's nothing at its path.
fn if_there<T>(read: io::Result<T>) -> io::Result<Option<T>> {
    match read {
        Ok(found) => Ok(Some(found)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether brigade wrote a file. The user's own needn't be UTF-8.
fn is_ours(contents: &[u8]) -> bool {
    contents
        .windows(INSTALLED_MARK.len())
        .any(|part| part == INSTALLED_MARK.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// What stops a host's directory taking a forwarder for `lab`, and what
    /// changed before it did.
    fn stopped(dir: &Path) -> (String, Vec<Change>) {
        let forwarder = InstalledFile {
            file: "lab.md".into(),
            contents: format!("# {INSTALLED_MARK}\n"),
        };
        let mut changes = Vec::new();
        let error = sync(dir, &[forwarder], &mut changes).unwrap_err();
        (error.to_string(), changes)
    }

    #[test]
    fn a_directory_that_cant_be_listed_stops_the_install() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("agents");
        fs::File::create(&dir).unwrap();
        let (error, changes) = stopped(&dir);
        assert!(error.starts_with(&format!("can't read {}: ", dir.display())), "{error}");
        assert_eq!(changes, []);
    }

    #[test]
    fn a_file_with_a_forwarders_name_that_cant_be_read_stops_the_install() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.md");
        fs::create_dir_all(&path).unwrap();
        let (error, changes) = stopped(dir.path());
        assert!(
            error.starts_with(&format!("can't read {}: ", path.display())),
            "{error}"
        );
        assert_eq!(changes, []);
    }

    #[test]
    fn a_file_that_might_be_an_old_forwarder_but_cant_be_read_stops_the_install() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.md");
        symlink(&path, &path).unwrap();
        let (error, changes) = stopped(dir.path());
        assert!(
            error.starts_with(&format!("can't read {}: ", path.display())),
            "{error}"
        );
        assert_eq!(changes, []);
    }
}
