//! The host at the other end: what it calls itself, and the directory a run
//! starts in when a call names none, which is the one it works in.

use super::connection::Request;
use super::lock;
use crate::output::say;
use brigade_backend::json;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long a `run` waits for the host to list its roots. The answer comes
/// from the host's own process, with no network or person in the way, so one
/// that hasn't come by then won't: Claude Code declares roots and doesn't
/// answer in print mode. The refusal that follows tells the session to pass
/// `cwd`, so a session pays the wait about once.
const ROOTS_ANSWER: Duration = Duration::from_secs(2);
const CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";

#[derive(Default)]
pub(super) struct Host {
    /// As it named itself.
    name: Mutex<Option<String>>,
    /// Whether it offers its roots, the directories it works in, as its
    /// `initialize` or the latest request that named its capabilities said.
    offers_roots: AtomicBool,
}

impl Host {
    /// Notes what `request` says of the host.
    pub(super) fn hear(&self, request: &Request) {
        let (method, params) = (request.method.as_str(), &request.params);
        let info = match method {
            "initialize" => &params["clientInfo"],
            _ => json::at(params, &["_meta", "io.modelcontextprotocol/clientInfo"]),
        };
        if let Some(name) = info["title"].as_str().or(info["name"].as_str()) {
            *lock(&self.name) = Some(name.to_string());
        }
        let capabilities = match method {
            "initialize" => &params["capabilities"],
            _ => json::at(params, &["_meta", CLIENT_CAPABILITIES]),
        };
        if capabilities.is_object() {
            let offers_roots = capabilities["roots"].is_object();
            self.offers_roots.store(offers_roots, Ordering::SeqCst);
        }
    }

    /// The host, as it named itself. A host that didn't still gets messages
    /// worded for a tool call rather than for the command line.
    pub(super) fn name(&self) -> String {
        let named = lock(&self.name).clone();
        named.unwrap_or_else(|| "the MCP host".into())
    }

    /// Where a run starts: the absolute `cwd` the call gives, or else the one
    /// directory the host works in. Never the server's own directory, which is
    /// wherever the host keeps its plugins.
    pub(super) fn run_cwd(&self, given: Option<PathBuf>, request: &Request) -> Result<PathBuf, CwdRefusal> {
        match given {
            Some(cwd) if cwd.is_absolute() => Ok(cwd),
            Some(cwd) => Err(CwdRefusal::Relative(cwd)),
            None => match self.roots(request) {
                Roots::NotOffered => Err(CwdRefusal::RootsNotOffered),
                Roots::Unlisted => Err(CwdRefusal::RootsUnlisted),
                Roots::Listed(roots) => match <[PathBuf; 1]>::try_from(roots) {
                    Ok([root]) => Ok(root),
                    Err(roots) if roots.is_empty() => Err(CwdRefusal::NoRoot),
                    Err(roots) => Err(CwdRefusal::SeveralRoots(roots)),
                },
            },
        }
    }

    /// The directories the host works in, as its MCP roots name them. Asked
    /// afresh each time, so a change of roots needs no tracking. Revision
    /// 2026-07-28 deprecates roots and would ask through an input_required
    /// result, but hosts speaking it (agy, Claude Code) still declare roots
    /// and agy answers a plain `roots/list`, so that's how it's asked in
    /// every revision.
    fn roots(&self, request: &Request) -> Roots {
        if !self.offers_roots.load(Ordering::SeqCst) {
            return Roots::NotOffered;
        }
        let roots = match request.ask("roots/list", ROOTS_ANSWER) {
            Some(answer) if json::at(&answer, &["result", "roots"]).is_array() => {
                json::at(&answer, &["result", "roots"]).clone()
            }
            Some(answer) => {
                say(format_args!(
                    "brigade: {} didn't list its roots: {}\n",
                    self.name(),
                    json::at(&answer, &["error"])
                ));
                return Roots::Unlisted;
            }
            None => {
                say(format_args!("brigade: {} didn't list its roots in time\n", self.name()));
                return Roots::Unlisted;
            }
        };
        Roots::Listed(
            roots
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|root| root["uri"].as_str().and_then(file_path))
                .collect(),
        )
    }
}

/// Why a `run` that names no usable directory is refused.
#[derive(Debug, PartialEq)]
pub(super) enum CwdRefusal {
    Relative(PathBuf),
    RootsNotOffered,
    RootsUnlisted,
    NoRoot,
    SeveralRoots(Vec<PathBuf>),
}

/// What the host said when asked for its roots.
enum Roots {
    NotOffered,
    /// It offers roots, and answered with an error or not in time.
    Unlisted,
    Listed(Vec<PathBuf>),
}

impl CwdRefusal {
    pub(super) fn message_for(&self, host: &str) -> String {
        let give = "give the absolute path of the directory to run in";
        let instead = format!("without one, brigade runs in the one directory {host} names as an MCP root");
        match self {
            CwdRefusal::Relative(cwd) => format!("`{}` isn't an absolute path; {give}", cwd.display()),
            CwdRefusal::RootsNotOffered => format!("{give}; {instead}, and it doesn't offer roots"),
            CwdRefusal::RootsUnlisted => format!("{give}; {instead}, and it didn't list them when asked"),
            CwdRefusal::NoRoot => format!("{give}; {instead}, and it names none"),
            CwdRefusal::SeveralRoots(roots) => {
                let roots: Vec<String> = roots.iter().map(|root| root.display().to_string()).collect();
                format!("{give}; {instead}, and it names {}: {}", roots.len(), roots.join(", "))
            }
        }
    }
}

/// The path a root's `file://` URI names on this machine. MCP has roots be
/// file URIs; any other names no directory here.
fn file_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return None;
    }
    let mut bytes = Vec::with_capacity(path.len());
    let mut chars = path.bytes();
    while let Some(byte) = chars.next() {
        if byte == b'%' {
            let hex = [chars.next()?, chars.next()?];
            bytes.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            bytes.push(byte);
        }
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_root_is_the_local_path_its_file_uri_names() {
        let path = |uri: &str| file_path(uri).map(|path| path.display().to_string());
        assert_eq!(path("file:///home/me/my%20repo").as_deref(), Some("/home/me/my repo"));
        assert_eq!(path("file://localhost/work").as_deref(), Some("/work"));
        assert_eq!(path("file://server/share"), None, "on another machine");
        assert_eq!(path("https://example.com/work"), None);
        assert_eq!(path("file:///work%2"), None, "a broken escape");
    }
}
