//! A roster file's entries, as the file writes them.

use crate::class::Class;
use crate::custom::CustomHarness;
use crate::effort::Effort;
use crate::prelude::*;
use alloc::collections::BTreeMap;

pub struct RosterFile {
    pub benchmark_sources: BTreeMap<String, SourceEntry>,
    pub catalog: Vec<CatalogEntry>,
    pub served_model: Vec<ServedModelEntry>,
    pub account: Vec<AccountEntry>,
    pub harness: Vec<CustomHarness>,
    /// Agent name to the agent its runs switch to on a usage limit.
    pub fallbacks: BTreeMap<String, String>,
}

pub struct SourceEntry {
    pub name: String,
    pub url: String,
    pub read: String,
}

/// A benchmark as the roster file writes it: its source by key.
pub struct BenchmarkEntry {
    pub source: String,
    pub intelligence: f64,
    pub cost_per_task: Option<f64>,
    pub minutes_per_task: Option<f64>,
    pub effort: Option<Effort>,
}

pub struct ServedModelEntry {
    pub id: String,
    pub description: Option<String>,
    pub best_for: Option<String>,
    pub benchmark: Option<BenchmarkEntry>,
}

/// An agent any account can opt into: its model in each harness that has it.
pub struct CatalogEntry {
    pub name: String,
    pub description: String,
    pub best_for: Option<String>,
    pub class: Option<Class>,
    pub benchmark: Option<BenchmarkEntry>,
    /// Harness name to the model id that harness calls it.
    pub models: BTreeMap<String, String>,
    /// Harness name to the efforts the model takes there: the harness's own
    /// where unset, and none where empty.
    pub efforts: BTreeMap<String, Vec<Effort>>,
}

pub struct AccountEntry {
    pub name: String,
    /// False turns the account off, so a user can drop a built-in account they
    /// have no login for or don't want runs to spend.
    pub enabled: bool,
    /// Agents the account offers that runs mustn't use, e.g. ones a plan
    /// doesn't include.
    pub disabled_agents: Vec<String>,
    /// The harness its catalog agents run in.
    pub harness: Option<String>,
    /// Catalog agents the account offers.
    pub agents: Vec<String>,
    /// Agents of the account's own.
    pub agent: Vec<OwnAgent>,
    pub max_runs: Option<u32>,
    /// A model list (`/v1/models`) saying which model the account's server has
    /// loaded, for an account whose server switches models.
    pub models_url: Option<String>,
    /// For every run on the account, e.g. CLAUDE_CONFIG_DIR for a second login.
    pub env: BTreeMap<String, String>,
    pub args: Vec<String>,
}

impl AccountEntry {
    /// Whether the entry only switches an account or its agents off, which
    /// leaves the definition it's laid over in place, so a user can trim a
    /// built-in account without restating it.
    pub(super) fn only_switches(&self) -> bool {
        let AccountEntry {
            name: _,
            enabled: _,
            disabled_agents: _,
            harness,
            agents,
            agent,
            max_runs,
            models_url,
            env,
            args,
        } = self;
        harness.is_none()
            && agents.is_empty()
            && agent.is_empty()
            && max_runs.is_none()
            && models_url.is_none()
            && env.is_empty()
            && args.is_empty()
    }

    /// Whether the entry is there to turn something off: it only switches,
    /// and switches something off.
    pub(super) fn only_turns_off(&self) -> bool {
        self.only_switches() && (!self.enabled || !self.disabled_agents.is_empty())
    }
}

pub struct OwnAgent {
    pub name: String,
    /// The account's harness when unset.
    pub harness: Option<String>,
    pub model: String,
    pub effort: Option<Effort>,
    /// The efforts its model takes: its harness's own when unset, and none when
    /// empty.
    pub efforts: Option<Vec<Effort>>,
    pub description: String,
    pub best_for: Option<String>,
    pub class: Option<Class>,
    pub benchmark: Option<BenchmarkEntry>,
    pub env: BTreeMap<String, String>,
    pub args: Vec<String>,
}
