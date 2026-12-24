pub use brigade_backend::{
    accounts, install, invocation, json, lock, process, roster_file, runs, settings, slots, standing, time, usage,
    worker, worktree,
};
pub use brigade_domain::{
    access, custom, effort, harness, limits, names, roster, routing, run_id, run_status, vars, words,
};

/// What accounts and agents can take now: the domain's rules, and the
/// backend's reading of what they go by.
pub mod capacity {
    pub use brigade_backend::capacity::{
        ClearError, RefreshError, RefreshFailure, Refreshed, agents, capacity, clear, refresh,
    };
    pub use brigade_domain::capacity::{
        AccountAvailability, AccountCapacity, AgentCapacity, ListedAgent, ListedRoute, RouteState,
    };
}
/// The event log: the domain's rules for it, and the backend's file.
pub mod events {
    pub use brigade_backend::events::{LogError, after, latest, reconcile};
    pub use brigade_domain::events::{Event, EventName, Kind, Page};
}
pub mod forwarders;
pub mod mcp;
pub mod options;
pub mod output;
/// Planning a run: the domain's rules for the routes it may take, and the
/// backend's for where it runs.
pub mod plan {
    pub use brigade_backend::plan::{PlanError, RunRequest, plan, task};
    pub use brigade_domain::plan::{Blank, FallbackChoice, NamedBy, Refusal, RouteEfforts, RouteRole, Unset};
}
#[cfg(test)]
mod plugin;
pub mod report;
#[cfg(test)]
mod testing;
pub mod views;
pub mod wording;
