//! brigade's frontends: the command line, the MCP server and the plugin's
//! text. They read what a caller asks, call the backend, and put its answer in
//! that caller's words.

mod forwarders;
mod mcp;
mod options;
mod output;
#[cfg(test)]
mod plugin;
mod report;
#[cfg(test)]
mod testing;
mod views;
mod wording;

use crate::output::{heed, print, say, warn};
use crate::report::{EXIT_LIMITED, EXIT_STILL_RUNNING};
use crate::views::capacity::RefreshFailureView;
use crate::views::run::{CancelStatus, CancelView, RunView};
use crate::wording::{Kinded, Reader};
use brigade_backend::capacity::{self, RefreshFailure};
use brigade_backend::install::{self, Change, Failed, Installed};
use brigade_backend::interactive;
use brigade_backend::json;
use brigade_backend::plan::{self, RunRequest, plan};
use brigade_backend::process::{self, Lineage, SignalTrap};
use brigade_backend::roster_file;
use brigade_backend::runs::{self, CancelReason, Outcome, RunDir, State};
use brigade_backend::settings::{DEFAULT_LEASE_SECS, LEASE_VAR, Probes, Settings, environment};
use brigade_backend::standing::{self, Standing, standing};
use brigade_backend::time::{DAY_SECS, SystemClock, settle_zone, system_zone};
use brigade_backend::worker;
use brigade_domain::access::Access;
use brigade_domain::effort::Effort;
use brigade_domain::plan::InteractiveRequest;
use brigade_domain::roster::Roster;
use brigade_domain::run_id::RunId;
use brigade_domain::run_status::RunStatus;
use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use std::cell::{Cell, RefCell};
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

const ORPHAN_CHECK_EVERY: Duration = Duration::from_secs(2);
const REFRESH_HELP: &str = "First read every account's quotas from its harness, and the models each models_url \
                            lists. Free, but takes a few seconds";

#[derive(Parser)]
#[command(name = "brigade", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List every agent: what it's best for, how it scored, and whether each of its routes would take a run
    /// now. The built-in agents plus your own from your roster file ($XDG_CONFIG_HOME/brigade/roster.toml, or
    /// ~/.config/brigade/roster.toml)
    Agents {
        #[arg(long, help = REFRESH_HELP)]
        refresh: bool,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Hand a task to a roster agent and print its reply
    Run(RunArgs),
    /// Open an agent's own interactive CLI in this terminal, on its account, model and effort. It isn't a run:
    /// brigade doesn't track it, count it against max_runs or stop it
    Open(OpenArgs),
    /// Wait for a detached run and print its reply
    Wait {
        /// The run's id, as `brigade run --detach` or `brigade runs` printed it
        #[arg(value_parser = run_id)]
        run: RunId,
        /// Give up after this many seconds and report the run as still running or waiting. Without one, wait
        /// until the run ends
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Stop a run and everything its harness started
    Cancel {
        /// The run's id, as `brigade run --detach` or `brigade runs` printed it
        #[arg(value_parser = run_id)]
        run: RunId,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show which accounts can take runs now: limits and when they reset, and runs going
    Capacity {
        /// Forget this account's limits and used-up quotas, e.g. once agy credits are topped up
        #[arg(long, value_name = "ACCOUNT")]
        clear: Option<String>,
        #[arg(long, conflicts_with = "clear", help = REFRESH_HELP)]
        refresh: bool,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// List runs, oldest first
    Runs {
        /// Only runs in this state
        #[arg(long, value_parser = named(described_states(), RunStatus::parse))]
        state: Option<RunStatus>,
        #[arg(long, conflicts_with_all = ["state", "json"], help = prune_help())]
        prune: bool,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    #[command(about = mcp_about())]
    Mcp,
    /// Give the agents from your own roster subagents in Claude Code, Codex and agy: in each, one for every agent
    /// from another harness, and for one of its own family that env or args set apart. Run it again after
    /// changing the roster or upgrading brigade
    InstallAgents,
    #[command(name = "__exec", hide = true)]
    Exec {
        #[arg(value_parser = run_id)]
        run: RunId,
    },
}

#[derive(Args)]
struct OpenArgs {
    /// A roster agent, e.g. sol or opus (see `brigade agents`)
    agent: String,
    /// Open it on this account, when more than one offers the agent; defaults to the first that isn't limited
    #[arg(long, value_name = "ACCOUNT")]
    account: Option<String>,
    /// Reasoning effort; defaults to the agent's roster effort, or else the CLI's own default
    #[arg(long, value_parser = named(Effort::ALL.map(Effort::as_str), Effort::parse))]
    effort: Option<Effort>,
    /// Arguments for the CLI itself, such as a prompt, a session to resume or its permission options
    #[arg(last = true)]
    args: Vec<String>,
}

#[derive(Args)]
struct RunArgs {
    /// A roster agent, e.g. sol or opus (see `brigade agents`)
    agent: String,
    /// Model to use instead of the agent's own, passed to its harness as written
    #[arg(long)]
    model: Option<String>,
    /// Reasoning effort; defaults to the agent's roster effort, or else the harness's own default
    #[arg(long, value_parser = named(Effort::ALL.map(Effort::as_str), Effort::parse))]
    effort: Option<Effort>,
    /// Let the agent change files; runs are read-only otherwise
    #[arg(long)]
    write: bool,
    /// Directory to run in; defaults to the current one
    #[arg(long, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// Run in a new git worktree on its own branch, made from the HEAD of the cwd's repo. Needs --write;
    /// brigade commits the run's changes on that branch when it finishes
    #[arg(long)]
    worktree: bool,
    /// Continue the session a previous run printed
    #[arg(long, value_name = "SESSION")]
    resume: Option<String>,
    /// Run on this account's route alone, when more than one account offers the agent. A usage limit there
    /// still hands the task to the fallback, unless --no-fallback
    #[arg(long, value_name = "ACCOUNT")]
    account: Option<String>,
    /// Agent to hand the task to once every route of this one hits a usage limit, in place of the roster's
    /// fallback
    #[arg(long, value_name = "AGENT")]
    fallback: Option<String>,
    /// Don't switch to the roster's fallback agent on a usage limit
    #[arg(long)]
    no_fallback: bool,
    /// Wait until one of its routes has capacity instead of ending as limited
    #[arg(long)]
    wait: bool,
    #[arg(long, help = detach_help())]
    detach: bool,
    /// Print the result as JSON
    #[arg(long)]
    json: bool,
    /// The task; read from stdin when omitted or `-`. Everything after the agent's options is the task, so
    /// words in it like `--write` stay words. A task that starts with `-` goes after `--`
    #[arg(trailing_var_arg = true)]
    task: Vec<String>,
}

/// Takes one of `names` and reads it with `parse`. `--help` and a refusal list
/// the names.
fn named<T: Clone + Send + Sync + 'static>(
    names: impl Into<PossibleValuesParser>,
    parse: fn(&str) -> Option<T>,
) -> impl TypedValueParser<Value = T> {
    names
        .into()
        .try_map(move |name| parse(&name).ok_or("isn't a name brigade can read"))
}

fn run_id(text: &str) -> Result<RunId, String> {
    options::run_id(text, Reader::CommandLine)
}

/// Every state a run can be in, with what it means for `--help`.
fn described_states() -> impl Into<PossibleValuesParser> {
    RunStatus::ALL.map(|status| PossibleValue::new(status.as_str()).help(status.described()))
}

fn prune_help() -> String {
    format!(
        "Delete every finished run's directory. Finished runs older than {} days are deleted anyway",
        runs::KEEP_RUNS.as_secs() / DAY_SECS
    )
}

fn mcp_about() -> String {
    format!(
        "Serve brigade's commands as MCP tools on stdio, with events as runs finish and limits change. Hosts start \
         it from the plugin; runs it starts are cancelled about {DEFAULT_LEASE_SECS}s (${LEASE_VAR}) after it exits"
    )
}

fn detach_help() -> String {
    format!(
        "Start the run in the background, print its id and return. It's cancelled if nobody waits on it for \
         {DEFAULT_LEASE_SECS}s (${LEASE_VAR})"
    )
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli.command) {
        Ok(code) => code,
        Err(error) => {
            say(format_args!("brigade: {error}\n"));
            ExitCode::FAILURE
        }
    }
}

fn dispatch(command: Command) -> Result<ExitCode, String> {
    let env = environment();
    let probes = Probes {
        in_codex_linux_sandbox: process::in_codex_linux_sandbox(),
        local_zone: system_zone(&env),
    };
    settle_zone(&env);
    let settings = Settings::new(env, probes, Arc::new(SystemClock))?;
    match command {
        Command::Agents { refresh, json } => {
            let roster = load_roster(&settings)?;
            let failures = match refreshed(&settings, &roster, refresh) {
                Ok(failures) => failures,
                Err(Interrupted { signal }) => return Ok(exit_code_of_signal(signal)),
            };
            let report =
                views::capacity::agents_report(&settings, &roster, failures, Reader::CommandLine).map_err(message)?;
            if json {
                print_json(&report)?;
            } else {
                warn_of(&report.refresh_failures);
                let agents = report::agents(&report.agents, settings.now());
                print(agents)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Run(args) => run(&settings, args),
        Command::Open(OpenArgs {
            agent,
            account,
            effort,
            args,
        }) => {
            let roster = load_roster(&settings)?;
            let request = InteractiveRequest {
                agent: &agent,
                account: account.as_deref(),
                effort,
            };
            match interactive::open(&roster, &settings, &request, &args) {
                Err(cant) => Err(message(cant)),
            }
        }
        Command::Mcp => {
            mcp::serve(settings)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Wait { run, timeout, json } => {
            let (_, dir) = RunDir::open(&settings, &run).map_err(message)?;
            let started = Instant::now();
            heed(dir.wait(timeout.map(Duration::from_secs), &orphan_check()));
            let run = standing(&settings, &dir).map_err(message)?;
            print_standing(&run, json, started.elapsed().as_secs())?;
            Ok(exit_code(&run.state))
        }
        Command::Cancel { run, json } => {
            let (_, dir) = RunDir::open(&settings, &run).map_err(message)?;
            let cancelled = heed(dir.cancel(CancelReason::User, runs::CANCEL_GRACE)).map_err(message)?;
            let run = standing(&settings, &dir).map_err(message)?;
            let status = CancelStatus::of(&cancelled, &run.state);
            run.warning.iter().for_each(warn);
            match status {
                _ if json => print_json(&CancelView {
                    run: RunView::new(&run, Reader::CommandLine),
                    cancel: status,
                }),
                CancelStatus::Stopped => print_text(&run, 0),
                CancelStatus::AlreadyFinished => {
                    say(report::already_finished(&run.record));
                    print_text(&run, 0)
                }
                CancelStatus::StillStopping => print(report::still_stopping(&run.record)),
            }?;
            Ok(match status {
                // The run ended as the caller wanted.
                CancelStatus::Stopped => ExitCode::SUCCESS,
                CancelStatus::AlreadyFinished => exit_code(&run.state),
                CancelStatus::StillStopping => ExitCode::from(EXIT_STILL_RUNNING),
            })
        }
        Command::Capacity { clear, refresh, json } => {
            let roster = load_roster(&settings)?;
            if let Some(account) = clear {
                let cleared = capacity::clear(&settings, &roster, &account).map_err(message)?;
                if json {
                    let report =
                        views::capacity::cleared_report(&settings, &roster, account, cleared, Reader::CommandLine)
                            .map_err(message)?;
                    print_json(&report)?;
                } else {
                    print(report::cleared(&account, &cleared))?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            let failures = match refreshed(&settings, &roster, refresh) {
                Ok(failures) => failures,
                Err(Interrupted { signal }) => return Ok(exit_code_of_signal(signal)),
            };
            let report =
                views::capacity::capacity_report(&settings, &roster, failures, Reader::CommandLine).map_err(message)?;
            if json {
                print_json(&report)?;
            } else {
                warn_of(&report.refresh_failures);
                print(report::capacity(&report.accounts, settings.now()))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Runs { prune: true, .. } => {
            let pruned = heed(runs::prune(&settings, Duration::ZERO, None));
            print(report::pruned(pruned))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Runs { state, json, .. } => {
            let runs = standing::list_in(&settings, state).map_err(message)?;
            let rows = views::run::rows(&runs);
            if json {
                print_json(&rows)?;
            } else {
                print(report::runs(&rows, state, settings.now()))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::InstallAgents => {
            let roster = load_roster(&settings)?;
            let print_changes = |changes: Vec<Change>| -> Result<(), String> {
                for change in changes {
                    let line = report::installed(&change);
                    match change {
                        Change::Wrote(_) | Change::Removed(_) => print(line)?,
                        Change::NotOurs(_) => say(line),
                    }
                }
                Ok(())
            };
            let built_in = roster_file::built_in();
            let forwarders = forwarders::installed_forwarders(&roster, &built_in);
            match install::install(&settings, forwarders) {
                Ok(Installed::Changed(changes)) => print_changes(changes)?,
                Ok(Installed::UpToDate) => print(report::installs_up_to_date())?,
                Ok(Installed::NoneToInstall) => {
                    let turned_off = roster
                        .turned_off_agents()
                        .any(|name| built_in.find_agent(name).is_err());
                    print(report::none_to_install(turned_off))?
                }
                Err(Failed { done, error }) => {
                    print_changes(done)?;
                    return Err(error.to_string());
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Exec { run } => {
            let (record, dir) = RunDir::open(&settings, &run).map_err(message)?;
            if !matches!(dir.state(), State::Finished(_)) {
                worker::execute(&settings, record, &dir, settings.lease, |error| {
                    error.message(Reader::CommandLine)
                });
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn run(settings: &Settings, args: RunArgs) -> Result<ExitCode, String> {
    let roster = load_roster(settings)?;
    let request = RunRequest {
        fallback: options::fallback_choice(args.fallback, args.no_fallback).map_err(message)?,
        cwd: args
            .cwd
            .map(Ok)
            .unwrap_or_else(std::env::current_dir)
            .map_err(|e| format!("no cwd: {e}"))?,
        agent: args.agent,
        model: args.model,
        effort: args.effort,
        access: Access::of(args.write),
        worktree: args.worktree,
        resume: args.resume,
        account: args.account,
        wait: args.wait,
    };
    let new_run = plan(&roster, settings, request).map_err(message)?;
    // Read once the run is known to be one that can start, so a refusal
    // doesn't wait for stdin to close.
    let task = plan::task(&read_task(&args.task)?).map_err(message)?;
    if args.detach {
        let (record, dir) = heed(runs::start(settings, new_run, &task)).map_err(message)?;
        let run = standing::started(settings, record, &dir);
        if args.json {
            print_json(&RunView::new(&run, Reader::CommandLine))?;
        } else {
            print(report::started(&run.record, run.hold.as_ref()))?;
        }
        return Ok(ExitCode::SUCCESS);
    }

    // The worker sits in a session of its own, so the foreground run passes
    // these signals on by cancelling it. Trapped before it starts, so one that
    // comes while it starts cancels it once it has, rather than killing
    // brigade and leaving the worker unwatched.
    let signals = SignalTrap::install(&[libc::SIGINT, libc::SIGTERM, libc::SIGHUP]);
    let (_, dir) = heed(runs::start(settings, new_run, &task)).map_err(message)?;
    let orphaned = orphan_check();
    let interrupted = || signals.signal().is_some() || orphaned();
    let started = Instant::now();
    // As often as the worker looks for a slot. A run can wait hours for a
    // limit, so it says what holds it, and again whenever that changes.
    const SAY_WHAT_HOLDS_EVERY: Duration = Duration::from_secs(2);
    let mut said = None;
    loop {
        let state = heed(dir.wait(Some(SAY_WHAT_HOLDS_EVERY), &interrupted));
        if !matches!(state, State::Running | State::Waiting) {
            break;
        }
        if let Some(signal) = signals.signal() {
            heed(dir.cancel(CancelReason::Interrupted { signal }, runs::CANCEL_GRACE)).map_err(message)?;
            break;
        }
        if orphaned() {
            break;
        }
        if let Ok(run) = standing(settings, &dir)
            && let Some(line) = report::waiting(&run.record, run.hold.as_ref())
            && said.as_ref() != Some(&line)
        {
            say(&line);
            said = Some(line);
        }
    }
    let run = standing(settings, &dir).map_err(message)?;
    print_standing(&run, args.json, started.elapsed().as_secs())?;
    let code = exit_code(&run.state);
    Ok(signals.signal().map_or(code, exit_code_of_signal))
}

/// A shell's own convention: 128 plus the signal's number.
fn exit_code_of_signal(signal: i32) -> ExitCode {
    u8::try_from(signal)
        .ok()
        .and_then(|signal| signal.checked_add(128))
        .map_or(ExitCode::FAILURE, ExitCode::from)
}

/// The signal that stopped a refresh.
struct Interrupted {
    signal: i32,
}

/// What a refresh couldn't read, if `refresh` asks for one. A signal ends it once
/// what it started is stopped: each program it runs is in a process group of its
/// own, out of a terminal's reach.
fn refreshed(settings: &Settings, roster: &Roster, refresh: bool) -> Result<Vec<RefreshFailure>, Interrupted> {
    if !refresh {
        return Ok(Vec::new());
    }
    let signals = SignalTrap::install(&[libc::SIGINT, libc::SIGTERM, libc::SIGHUP]);
    let failures = capacity::refresh(settings, roster, settings.now(), &|| signals.signal().is_some());
    match signals.signal() {
        Some(signal) => Err(Interrupted { signal }),
        None => Ok(failures.unwrap_or_default()),
    }
}

fn message(error: impl Kinded) -> String {
    error.message(Reader::CommandLine)
}

/// The roster, with a line on stderr for each warning it loaded with.
fn load_roster(settings: &Settings) -> Result<Roster, String> {
    let roster = roster_file::load(&settings.roster_file).map_err(message)?;
    for warning in roster.warnings() {
        say(format_args!("brigade: warning: {warning}\n"));
    }
    Ok(roster)
}

/// In text, what a refresh couldn't read goes to stderr, apart from what it
/// could.
fn warn_of(failures: &[RefreshFailureView]) {
    for failure in failures {
        say(format_args!("brigade: {}\n", failure.message));
    }
}

/// True once whoever started this process is gone. A waiter whose forwarder
/// was killed outright lives on as an orphan, and must stop renewing the lease
/// so the run is cancelled. It doesn't cancel by itself: a harness's shell
/// timeout kills the waiter's callers too, and the forwarder then waits again.
/// A waiter that can't read the process table can't tell, so it keeps the
/// lease, and says so once.
fn orphan_check() -> impl Fn() -> bool {
    let cant_tell = |error: String| {
        say(format_args!(
            "brigade: can't tell when whoever started this wait is gone, so it holds the run until it ends: {error}\n"
        ));
    };
    let lineage = RefCell::new(Lineage::of_self().map_err(cant_tell).ok());
    let checked = Cell::new(Instant::now());
    let broken = Cell::new(false);
    move || {
        // ps is a process per call; every couple of seconds is plenty.
        if !broken.get() && checked.get().elapsed() >= ORPHAN_CHECK_EVERY {
            checked.set(Instant::now());
            let mut lineage = lineage.borrow_mut();
            if let Some(links) = lineage.as_ref() {
                match links.is_broken() {
                    Ok(is_broken) => broken.set(is_broken),
                    Err(error) => {
                        cant_tell(error);
                        *lineage = None;
                    }
                }
            }
        }
        broken.get()
    }
}

/// `waited` is how long the caller has waited on the run, in seconds.
fn print_standing(run: &Standing, json: bool, waited: u64) -> Result<(), String> {
    run.warning.iter().for_each(warn);
    if json {
        print_json(&RunView::new(run, Reader::CommandLine))
    } else {
        print_text(run, waited)
    }
}

fn print_text(run: &Standing, waited: u64) -> Result<(), String> {
    let Standing { record, logs, .. } = run;
    let worktree = run.worktree.as_ref();
    let ended = match &run.state {
        State::Finished(Outcome::Done { message, .. }) => {
            let follow_up = record.follow_up(&run.state);
            return print(report::done(record, follow_up.as_ref(), message, worktree));
        }
        State::Finished(Outcome::Failed { error }) => report::failed(
            record,
            &wording::runs::failure(error, Reader::CommandLine),
            logs,
            worktree,
        ),
        State::Finished(Outcome::Limited(limited)) => {
            report::limited(record, limited, run.account_limited, logs, worktree)
        }
        State::Finished(Outcome::Cancelled { reason }) => report::cancelled(record, reason, logs, worktree),
        State::Running => return print(report::still_running(record, waited)),
        State::Waiting => return print(report::still_waiting(record, run.hold.as_ref(), waited)),
        State::Lost => report::lost(record, logs),
    };
    say(ended);
    Ok(())
}

fn print_json(value: &impl Serialize) -> Result<(), String> {
    print(format_args!("{}\n", json::pretty(value)))
}

fn exit_code(state: &State) -> ExitCode {
    match state {
        State::Finished(Outcome::Done { .. }) => ExitCode::SUCCESS,
        State::Finished(Outcome::Limited(_)) => ExitCode::from(EXIT_LIMITED),
        State::Finished(Outcome::Failed { .. } | Outcome::Cancelled { .. }) | State::Lost => ExitCode::FAILURE,
        State::Running | State::Waiting => ExitCode::from(EXIT_STILL_RUNNING),
    }
}

fn read_task(words: &[String]) -> Result<String, String> {
    if words.is_empty() || words == ["-"] {
        let mut stdin = std::io::stdin();
        if stdin.is_terminal() {
            return Err("give the task as arguments or on stdin".into());
        }
        let mut task = String::new();
        stdin
            .read_to_string(&mut task)
            .map_err(|e| format!("can't read the task from stdin: {e}"))?;
        Ok(task)
    } else {
        Ok(words.join(" "))
    }
}
