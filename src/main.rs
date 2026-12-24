use brigade::access::Access;
use brigade::capacity;
use brigade::effort::Effort;
use brigade::events;
use brigade::install::{self, Change, Failed, Installed};
use brigade::json;
use brigade::output::{print, say};
use brigade::plan::{self, FallbackChoice, RunRequest, plan};
use brigade::process::{self, Lineage, SignalTrap};
use brigade::render;
use brigade::report::{self, EXIT_LIMITED, EXIT_STILL_RUNNING};
use brigade::roster::Roster;
use brigade::run_id::RunId;
use brigade::run_status::RunStatus;
use brigade::runs::{self, CancelOutcome, CancelReason, Outcome, RunDir, State};
use brigade::settings::{DEFAULT_LEASE_SECS, LEASE_VAR, Probes, Settings};
use brigade::time::{DAY_SECS, SystemClock, system_zone};
use brigade::vars::Env;
use brigade::views;
use brigade::views::capacity::RefreshFailureView;
use brigade::views::run::{CancelStatus, CancelView, Standing};
use brigade::worker;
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
    /// Wait for a detached run and print its reply
    Wait {
        /// The run's id, as `brigade run --detach` or `brigade runs` printed it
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
    Exec { run: RunId },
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
    let env = Env::from_process();
    let probes = Probes {
        in_codex_linux_sandbox: process::in_codex_linux_sandbox(),
        local_zone: system_zone(&env),
    };
    let settings = Settings::new(env, probes, Arc::new(SystemClock))?;
    match command {
        Command::Agents { refresh, json } => {
            let roster = load_roster(&settings)?;
            let report =
                views::capacity::agents_report(&settings, &roster, refresh, None).map_err(|e| e.to_string())?;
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
        Command::Mcp => {
            brigade::mcp::serve(settings)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Wait { run, timeout, json } => {
            let (_, dir) = RunDir::open(&settings, &run).map_err(|e| e.to_string())?;
            let started = Instant::now();
            let state = dir.wait(timeout.map(Duration::from_secs), &orphan_check());
            print_state(&settings, &dir, &state, json, started.elapsed().as_secs())?;
            Ok(exit_code(&state))
        }
        Command::Cancel { run, json } => {
            let (_, dir) = RunDir::open(&settings, &run).map_err(|e| e.to_string())?;
            let cancelled = dir.cancel(CancelReason::User, runs::CANCEL_GRACE)?;
            let status = CancelStatus::of(&cancelled);
            let state = cancelled.state(&dir);
            let code = match status {
                // The run ended as the caller wanted.
                CancelStatus::Stopped => ExitCode::SUCCESS,
                CancelStatus::AlreadyFinished => exit_code(&state),
                CancelStatus::StillStopping => ExitCode::from(EXIT_STILL_RUNNING),
            };
            views::run::standing(&settings, &dir, &state, |run| match status {
                _ if json => print_json(&CancelView {
                    run: run.view(None),
                    cancel: status,
                }),
                CancelStatus::Stopped => print_text(run, 0),
                CancelStatus::AlreadyFinished => {
                    say(format_args!("{}\n", report::already_finished(run.record)));
                    print_text(run, 0)
                }
                CancelStatus::StillStopping => print(report::still_stopping(run.record)),
            })
            .map_err(|e| e.to_string())??;
            Ok(code)
        }
        Command::Capacity { clear, refresh, json } => {
            let roster = load_roster(&settings)?;
            if let Some(account) = clear {
                let cleared = capacity::clear(&settings, &roster, &account).map_err(|e| e.to_string())?;
                if json {
                    let report = views::capacity::cleared_report(&settings, &roster, account, cleared, None)
                        .map_err(|e| e.to_string())?;
                    print_json(&report)?;
                } else {
                    print(format_args!("{}\n", report::cleared(&account, &cleared)))?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            let report =
                views::capacity::capacity_report(&settings, &roster, refresh, None).map_err(|e| e.to_string())?;
            if json {
                print_json(&report)?;
            } else {
                warn_of(&report.refresh_failures);
                print(report::capacity(&report.accounts, settings.now()))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Runs { prune: true, .. } => {
            let pruned = runs::prune(&settings, Duration::ZERO, None);
            events::prune_or_warn(&settings, runs::KEEP_RUNS);
            let runs = if pruned == 1 { "run" } else { "runs" };
            print(format_args!("deleted {pruned} finished {runs}\n"))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Runs { state, json, .. } => {
            let runs = runs::list_in(&settings, state);
            let rows = views::run::rows(&settings, &runs).map_err(|e| e.to_string())?;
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
                    match change {
                        Change::Wrote(path) => print(format_args!("wrote {}\n", path.display()))?,
                        Change::Removed(path) => print(format_args!("removed {}\n", path.display()))?,
                        Change::NotOurs(path) => {
                            say(format_args!("left {} alone: brigade didn't write it\n", path.display()));
                        }
                    }
                }
                Ok(())
            };
            let built_in = Roster::built_in();
            let forwarders = render::installed_forwarders(&roster, &built_in);
            match install::install(&settings, forwarders) {
                Ok(Installed::Changed(changes)) => print_changes(changes)?,
                Ok(Installed::UpToDate) => print("the subagents for your roster's agents are up to date\n")?,
                Ok(Installed::NoneToInstall)
                    if roster.turned_off_agents().any(|name| built_in.agent(name).is_none()) =>
                {
                    print("your roster's own agents are all turned off, so there are no subagents to install\n")?
                }
                Ok(Installed::NoneToInstall) => {
                    print("your roster has no agents of its own, so there are no subagents to install\n")?
                }
                Err(Failed { done, error }) => {
                    print_changes(done)?;
                    return Err(error.to_string());
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Exec { run } => {
            let (record, dir) = RunDir::open(&settings, &run).map_err(|e| e.to_string())?;
            if !matches!(dir.state(), State::Finished(_)) {
                worker::execute(&settings, record, &dir, settings.lease);
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn run(settings: &Settings, args: RunArgs) -> Result<ExitCode, String> {
    let roster = load_roster(settings)?;
    let request = RunRequest {
        fallback: FallbackChoice::from_options(args.fallback, args.no_fallback).map_err(|e| e.to_string())?,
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
    let new_run = plan(&roster, settings, request).map_err(|e| e.to_string())?;
    // Read once the run is known to be one that can start, so a refusal
    // doesn't wait for stdin to close.
    let task = plan::task(&read_task(&args.task)?).map_err(|e| e.to_string())?;
    if args.detach {
        let (record, dir, _) = runs::start(settings, new_run, &task, &runs::spawn_worker).map_err(|e| e.to_string())?;
        views::run::started(settings, &record, &dir, |run| {
            if args.json {
                print_json(&run.view(None))
            } else {
                print(report::started(run.record, run.hold))
            }
        })?;
        return Ok(ExitCode::SUCCESS);
    }

    // The worker sits in a session of its own, so the foreground run passes
    // these signals on by cancelling it. Trapped before it starts, so one that
    // comes while it starts cancels it once it has, rather than killing
    // brigade and leaving the worker unwatched.
    let signals = SignalTrap::install(&[libc::SIGINT, libc::SIGTERM, libc::SIGHUP]);
    let (_, dir, mut worker) = runs::start(settings, new_run, &task, &runs::spawn_worker).map_err(|e| e.to_string())?;
    // Reaped here so a worker that dies shows up as gone rather than as a zombie.
    std::thread::spawn(move || worker.wait());
    let orphaned = orphan_check();
    let interrupted = || signals.signal().is_some() || orphaned();
    let started = Instant::now();
    // As often as the worker looks for a slot. A run can wait hours for a
    // limit, so it says what holds it, and again whenever that changes.
    const SAY_WHAT_HOLDS_EVERY: Duration = Duration::from_secs(2);
    let mut said = None;
    let state = loop {
        let state = dir.wait(Some(SAY_WHAT_HOLDS_EVERY), &interrupted);
        if !matches!(state, State::Running | State::Waiting) {
            break state;
        }
        if let Some(signal) = signals.signal() {
            break match dir.cancel(CancelReason::Interrupted { signal }, runs::CANCEL_GRACE)? {
                CancelOutcome::Stopped(outcome) | CancelOutcome::AlreadyFinished(outcome) => State::Finished(outcome),
                CancelOutcome::StillStopping => dir.state(),
            };
        }
        if orphaned() {
            break state;
        }
        if state == State::Waiting
            && let Ok(Some(line)) = views::run::standing(settings, &dir, &state, |run| report::waiting(run.record, run.hold))
            && said.as_ref() != Some(&line)
            // The worker may take its slot while the hold is read, and its
            // own run would then fill the account.
            && dir.state() == State::Waiting
        {
            say(&line);
            said = Some(line);
        }
    };
    print_state(settings, &dir, &state, args.json, started.elapsed().as_secs())?;
    let code = exit_code(&state);
    // A shell's own convention: 128 plus the signal's number.
    Ok(match signals.signal() {
        None => code,
        Some(signal) => u8::try_from(signal)
            .ok()
            .and_then(|signal| signal.checked_add(128))
            .map_or(ExitCode::FAILURE, ExitCode::from),
    })
}

/// The roster, with a line on stderr for each warning it loaded with.
fn load_roster(settings: &Settings) -> Result<Roster, String> {
    let roster = Roster::load(&settings.roster_file).map_err(|e| e.to_string())?;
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

fn print_state(settings: &Settings, dir: &RunDir, state: &State, json: bool, waited: u64) -> Result<(), String> {
    views::run::standing(settings, dir, state, |run| {
        if json {
            print_json(&run.view(None))
        } else {
            print_text(run, waited)
        }
    })
    .map_err(|e| e.to_string())?
}

/// `waited` is how long the caller has waited on the run, in seconds.
fn print_text(run: &Standing, waited: u64) -> Result<(), String> {
    let Standing {
        record, logs, worktree, ..
    } = *run;
    let ended = match run.state {
        State::Finished(Outcome::Done { session, message }) => {
            return print(report::done(record, session.as_deref(), message, worktree));
        }
        State::Finished(Outcome::Failed { error }) => report::failed(record, &error.to_string(), logs, worktree),
        State::Finished(Outcome::Limited(limited)) => {
            report::limited(record, limited, run.account_limited, logs, worktree)
        }
        State::Finished(Outcome::Cancelled { reason }) => report::cancelled(record, reason, logs, worktree),
        State::Running => return print(report::still_running(record, waited)),
        State::Waiting => return print(report::still_waiting(record, run.hold, waited)),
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
