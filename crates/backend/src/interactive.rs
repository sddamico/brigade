//! Opening an agent's harness as its own interactive CLI, for a person to work
//! in: on the agent's route, and otherwise as if they had started it. It isn't
//! a run, so it has no record, lease or slot.

use crate::accounts::{self, Unreadable};
use crate::invocation;
use crate::runs;
use crate::settings::Settings;
use brigade_domain::limits::At;
use brigade_domain::plan::{InteractiveRequest, InteractiveRoute, Refusal, interactive_routes};
use brigade_domain::roster::Roster;
use brigade_domain::run_id::RunId;
use std::convert::Infallible;
use std::io::ErrorKind;
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Why an agent's CLI didn't open.
#[derive(Debug)]
pub enum CantOpen {
    Refused(Refusal),
    /// The state of an account that decides which route it opens on.
    Unreadable(Unreadable),
    NotOnPath {
        program: String,
    },
    Start {
        program: String,
        error: String,
    },
}

/// Becomes the CLI `request` asks for, given `args` after brigade's own, so
/// whoever started this process has the CLI itself for a child. It returns
/// only when it can't.
pub fn open(
    roster: &Roster,
    settings: &Settings,
    request: &InteractiveRequest<'_>,
    args: &[String],
) -> Result<Infallible, CantOpen> {
    let routes = interactive_routes(roster, &settings.env, request).map_err(CantOpen::Refused)?;
    let InteractiveRoute {
        route,
        harness,
        resolved,
        effort,
    } = first_unlimited(settings, routes).map_err(CantOpen::Unreadable)?;
    let program = route.harness.program().to_string();
    let error = Command::new(&program)
        .args(invocation::interactive_args(harness, &resolved, effort))
        .args(args)
        .envs(settings.own_zone())
        .envs(resolved.env)
        .exec();
    Err(if error.kind() == ErrorKind::NotFound {
        CantOpen::NotOnPath { program }
    } else {
        CantOpen::Start {
            program,
            error: error.to_string(),
        }
    })
}

/// The first route no limit holds back, or the first of all when one holds
/// back each. A person may still want a limited agent's CLI, as to read a
/// session, so a limit decides only between routes. A full account doesn't:
/// its `max_runs` is for runs.
fn first_unlimited<'a>(
    settings: &Settings,
    mut routes: Vec<InteractiveRoute<'a>>,
) -> Result<InteractiveRoute<'a>, Unreadable> {
    let alive = |id: &RunId| runs::is_going(settings, id);
    let at = At::new(settings.now(), &alive);
    let mut open = 0;
    if routes.len() > 1 {
        for (i, on) in routes.iter().enumerate() {
            let state = accounts::load(settings, &on.route.account)?;
            if state.holding(on.limit_model(), None, at).is_none() {
                open = i;
                break;
            }
        }
    }
    Ok(routes.swap_remove(open))
}
