//! Installs forwarders for the user's own agents into each harness's user-level
//! agents directory, which the published plugin can't do: it doesn't know the
//! user's roster.

use crate::render::{self, INSTALLED_MARK, InstalledFile};
use crate::roster::Roster;
use crate::settings::Settings;
use crate::vars::UnsetVar;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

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
    /// The roster gives no host a forwarder, and none was left to remove.
    NoneToInstall,
    /// As `NoneToInstall`, because the roster turned off every agent of its
    /// own.
    AllTurnedOff,
}

/// An install that stopped part-way: what it changed before the error.
#[derive(Debug)]
pub struct Failed {
    pub done: Vec<Change>,
    pub error: String,
}

/// Writes a forwarder for every user agent into each harness, rewrites the ones
/// that changed and removes the ones whose agent is gone. Every host's
/// directory is found before anything is written, so a roster that can't name
/// one changes nothing.
pub fn install(roster: &Roster, settings: &Settings) -> Result<Installed, Failed> {
    let built_in = Roster::built_in();
    let hosts = render::installed_forwarders(roster, &built_in)
        .into_iter()
        .map(|(host, forwarders)| Ok((settings.agents_dir(&host)?, forwarders)))
        .collect::<Result<Vec<_>, UnsetVar>>()
        .map_err(|error| Failed {
            done: Vec::new(),
            error: error.to_string(),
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
    } else if roster.turned_off_agents().any(|name| built_in.agent(name).is_none()) {
        Installed::AllTurnedOff
    } else {
        Installed::NoneToInstall
    })
}

/// Brings one host's directory in line with its forwarders, adding what it
/// changed to `changes` as it goes.
fn sync(dir: &Path, forwarders: &[InstalledFile], changes: &mut Vec<Change>) -> Result<(), String> {
    let wanted: BTreeMap<&str, &str> = forwarders
        .iter()
        .map(|f| (f.file.as_str(), f.contents.as_str()))
        .collect();
    for path in installed(dir) {
        let file = path.file_name().map(|f| f.to_string_lossy().into_owned());
        if !file.is_some_and(|f| wanted.contains_key(f.as_str())) {
            fs::remove_file(&path).map_err(|e| format!("can't remove {}: {e}", path.display()))?;
            changes.push(Change::Removed(path));
        }
    }
    for (file, contents) in wanted {
        let path = dir.join(file);
        match fs::read_to_string(&path) {
            Ok(existing) if existing == contents => {}
            Ok(existing) if !existing.contains(INSTALLED_MARK) => changes.push(Change::NotOurs(path)),
            _ => {
                fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a rename would replace a symlink the user keeps the file behind"
                )]
                fs::write(&path, contents).map_err(|e| format!("can't write {}: {e}", path.display()))?;
                changes.push(Change::Wrote(path));
            }
        }
    }
    Ok(())
}

/// The forwarders brigade wrote in `dir` earlier.
fn installed(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && fs::read_to_string(path).is_ok_and(|text| text.contains(INSTALLED_MARK)))
        .collect()
}
