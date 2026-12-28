use crate::time::Clock;
use brigade_domain::harness::{BuiltIn, Host};
use brigade_domain::vars::{Env, NeededBy, UnsetVar};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Runs started by a brigade worker are one level deeper than their parent.
/// Past this depth brigade refuses, so a team can't fan out without bound.
pub const MAX_DEPTH: u32 = 2;

pub(crate) const DEPTH_VAR: &str = "BRIGADE_DEPTH";
pub const LEASE_VAR: &str = "BRIGADE_LEASE_SECS";

/// The variables `Settings` reads beyond HOME, apart from CODEX_SANDBOX, which
/// Codex sets only for the commands it sandboxes. A host that starts MCP
/// servers with few variables, as Codex does, is asked to pass these; without
/// the depth, a server inside a run would start runs that nest without bound.
pub const PASSED_VARS: [&str; 6] = [
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    DEPTH_VAR,
    LEASE_VAR,
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
];

/// How long a run survives with nobody waiting on it. Forwarders wait again
/// within seconds of a wait slice ending, so only a stopped waiter lets it lapse.
pub const DEFAULT_LEASE_SECS: u64 = 90;

/// The process's environment variables, for `main` to read once, at startup.
pub fn environment() -> Env {
    #[expect(clippy::disallowed_methods, reason = "this is the one place that reads them")]
    let vars = std::env::vars_os();
    Env::from_pairs(vars.filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?))))
}

/// What `main` works out about the machine brigade runs on.
#[derive(Default)]
pub struct Probes {
    pub in_codex_linux_sandbox: bool,
    /// The machine's time zone name, when it can tell.
    pub local_zone: Option<String>,
}

/// What brigade reads from its environment, read in one place, and the clock
/// it tells the time by.
#[derive(Clone, Debug)]
pub struct Settings {
    pub env: Env,
    pub clock: Arc<dyn Clock>,
    /// The machine's zone, which brigade reads local times in. A harness's
    /// reset time that names another zone isn't read.
    pub local_zone: Option<String>,
    pub roster_file: PathBuf,
    pub state_dir: PathBuf,
    pub depth: u32,
    pub lease: Duration,
    pub home: PathBuf,
    /// Where each built-in harness finds the user's own subagents.
    claude_agents_dir: PathBuf,
    codex_agents_dir: PathBuf,
    agy_agents_dir: PathBuf,
    /// Whether brigade is running inside Codex's sandbox, where a detached run
    /// dies with the shell call that started it, and a harness may not reach
    /// its API.
    pub(crate) in_codex_sandbox: bool,
}

impl Settings {
    pub fn new(env: Env, probes: Probes, clock: Arc<dyn Clock>) -> Result<Settings, String> {
        let set = |name: &str| env.var(name).filter(|v| !v.is_empty());
        let home = set("HOME").map(PathBuf::from).ok_or("HOME is not set")?;
        let config = set("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let state = set("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state"));
        // A run's cwd is resolved through symlinks, so worktree paths under
        // the state dir have to be too, or they never match.
        let state = state.canonicalize().unwrap_or(state);
        let depth = match set(DEPTH_VAR) {
            Some(value) => value
                .parse()
                .map_err(|_| format!("{DEPTH_VAR} is `{value}`, not a number"))?,
            None => 0,
        };
        // A lease of 0 lapses at the first second boundary, however often it's renewed.
        let lease = match set(LEASE_VAR) {
            Some(value) => value
                .parse::<NonZeroU64>()
                .map_err(|_| format!("{LEASE_VAR} is `{value}`, not a whole number of seconds above 0"))?
                .get(),
            None => DEFAULT_LEASE_SECS,
        };
        let claude = set("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        let codex = set("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        Ok(Settings {
            roster_file: config.join("brigade/roster.toml"),
            state_dir: state.join("brigade"),
            depth,
            lease: Duration::from_secs(lease),
            claude_agents_dir: claude.join("agents"),
            codex_agents_dir: codex.join("agents"),
            // agy only looks at the top of this directory, not in subdirectories.
            agy_agents_dir: home.join(".gemini/config/agents"),
            // Codex sets CODEX_SANDBOX=seatbelt for a command it runs in its macOS
            // sandbox. Not CODEX_SANDBOX_NETWORK_DISABLED: Codex keeps that one for
            // commands the user approved to run outside the sandbox, too.
            in_codex_sandbox: set("CODEX_SANDBOX") == Some("seatbelt") || probes.in_codex_linux_sandbox,
            local_zone: probes.local_zone,
            clock,
            env,
            home,
        })
    }

    pub fn now(&self) -> u64 {
        self.clock.now()
    }

    /// $TZ as the user set it, for whatever brigade starts:
    /// `time::settle_zone` may have changed it in this process.
    pub(crate) fn own_zone(&self) -> Option<(&'static str, &str)> {
        self.env.var("TZ").map(|zone| ("TZ", zone))
    }

    /// Where `host` finds the user's own subagents. A custom harness names its
    /// own directory, where `~/` and `$VAR` expand.
    pub fn agents_dir(&self, host: &Host) -> Result<PathBuf, UnsetVar> {
        Ok(match host {
            Host::BuiltIn(BuiltIn::Claude) => self.claude_agents_dir.clone(),
            Host::BuiltIn(BuiltIn::Codex) => self.codex_agents_dir.clone(),
            Host::BuiltIn(BuiltIn::Agy) => self.agy_agents_dir.clone(),
            Host::Custom { name, spec } => {
                let dir = NeededBy::Harness(name.clone()).expand(&spec.agents_dir, &self.env)?;
                match dir.strip_prefix("~/") {
                    Some(rest) => self.home.join(rest),
                    None => PathBuf::from(dir),
                }
            }
        })
    }

    pub(crate) fn runs_dir(&self) -> PathBuf {
        self.state_dir.join("runs")
    }

    pub(crate) fn worktrees_dir(&self) -> PathBuf {
        self.state_dir.join("worktrees")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::SystemClock;

    #[test]
    fn a_lease_of_zero_seconds_is_refused() {
        let lease = |value: &str| {
            let env = Env::from_pairs([("HOME", "/home/u"), (LEASE_VAR, value)]);
            Settings::new(env, Probes::default(), Arc::new(SystemClock)).map(|s| s.lease)
        };
        assert_eq!(
            lease("0").err().as_deref(),
            Some("BRIGADE_LEASE_SECS is `0`, not a whole number of seconds above 0")
        );
        assert_eq!(lease("1").ok(), Some(Duration::from_secs(1)));
    }
}
