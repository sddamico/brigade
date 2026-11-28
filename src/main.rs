use brigade::accounts::{self, Availability};
use brigade::capacity;
use brigade::harness::{Access, Effort};
use brigade::install::{self, Change};
use brigade::invocation::{UnsetVar, expand};
use brigade::process::Lineage;
use brigade::report;
use brigade::roster::{Agent, Roster};
use brigade::runs::{self, Outcome, RunDir, RunRecord, State};
use brigade::settings::{MAX_DEPTH, Settings};
use brigade::worktree;
use clap::{Args, Parser, Subcommand};
use std::cell::Cell;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

const STILL_RUNNING: u8 = 3;
const LIMITED: u8 = 4;

const ORPHAN_CHECK_EVERY: Duration = Duration::from_secs(2);

/// The signal that told a foreground run to stop, or 0.
static INTERRUPTED: AtomicI32 = AtomicI32::new(0);

/// Tag in named agents (sol, neon, opus...) that run in their own CLI.
#[derive(Parser)]
#[command(name = "brigade", version)]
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
        /// Read every account's quotas from its harness first. Free, but takes a few seconds
        #[arg(long)]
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
        run: String,
        /// Give up after this many seconds and report the run as still running
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Stop a run and everything its harness started
    Cancel {
        /// The run's id, as `brigade run --detach` or `brigade runs` printed it
        run: String,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show which accounts can take runs now: limits and when they reset, and runs going
    Capacity {
        /// Forget the limit on this account, e.g. once agy credits are topped up
        #[arg(long, value_name = "ACCOUNT")]
        clear: Option<String>,
        /// Read every account's quotas from its harness first. Free, but takes a few seconds
        #[arg(long, conflicts_with = "clear")]
        refresh: bool,
        #[arg(long)]
        json: bool,
    },
    /// List runs, oldest first
    Runs {
        /// Only runs in this state
        #[arg(long, value_parser = ["waiting", "running", "done", "failed", "limited", "cancelled", "lost"])]
        state: Option<String>,
        /// Delete every finished run's directory. Finished runs older than a week are deleted anyway
        #[arg(long, conflicts_with = "state")]
        prune: bool,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Serve brigade's commands as MCP tools on stdio, with events as runs finish and limits change. Hosts start
    /// it from the plugin; runs it starts are cancelled about 90s after it exits
    Mcp,
    /// Give each agent from your own roster a subagent of its own in Claude Code, Codex and agy. Run it again
    /// after changing the roster or upgrading brigade
    InstallAgents,
    #[command(name = "__exec", hide = true)]
    Exec { run: String },
}

#[derive(Args)]
struct RunArgs {
    /// A roster agent, e.g. sol or neon (see `brigade agents`)
    agent: String,
    /// Model to use instead of the agent's own
    #[arg(long)]
    model: Option<String>,
    /// Reasoning effort; defaults to the agent's roster effort, or else the harness's own default
    #[arg(long, value_enum)]
    effort: Option<Effort>,
    /// Let the agent change files; runs are read-only otherwise
    #[arg(long)]
    write: bool,
    /// Directory to run in; defaults to the current one
    #[arg(long, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// Run in a new git worktree on its own branch, made from the HEAD of the cwd's repo. Needs --write;
    /// brigade commits the run's changes on that branch when it finishes
    #[arg(long, conflicts_with = "resume", requires = "write")]
    worktree: bool,
    /// Continue the session a previous run printed
    #[arg(long, value_name = "SESSION")]
    resume: Option<String>,
    /// Run on this account's route alone, when more than one account offers the agent
    #[arg(long, value_name = "ACCOUNT")]
    account: Option<String>,
    /// Agent to hand the task to if this one hits its harness's usage limit, in place of the roster's fallback
    #[arg(long, value_name = "AGENT", conflicts_with_all = ["resume", "no_fallback"])]
    fallback: Option<String>,
    /// Don't switch to the roster's fallback agent on a usage limit
    #[arg(long)]
    no_fallback: bool,
    /// If the agent's account is limited, wait for it to free up instead of ending as limited
    #[arg(long)]
    wait: bool,
    /// Start the run in the background, print its id and return. It's cancelled if nobody waits on it for
    /// 90s ($BRIGADE_LEASE_SECS)
    #[arg(long)]
    detach: bool,
    /// Print the result as JSON
    #[arg(long)]
    json: bool,
    /// The task; read from stdin when omitted or `-`. Everything after the agent's options is the task, so
    /// words in it like `--write` stay words. A task that starts with `-` goes after `--`
    #[arg(trailing_var_arg = true)]
    task: Vec<String>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli.command) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("brigade: {error}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(command: Command) -> Result<ExitCode, String> {
    let settings = Settings::from_env(env_var)?;
    match command {
        Command::Agents { refresh, json } => {
            let roster = Roster::load(&settings.roster_file).map_err(|e| e.to_string())?;
            if refresh {
                for failure in capacity::refresh(&settings, &roster, runs::now()) {
                    eprintln!("brigade: {failure}");
                }
            }
            let agents = capacity::agents(&settings, &roster, runs::now(), &env_var);
            if json {
                println!("{}", serde_json::to_string_pretty(&agents).expect("agents serialize"));
            } else {
                print!("{}", report::agents(&agents, &settings.roster_file, runs::now()));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Run(args) => run(&settings, args),
        Command::Mcp => {
            let exe = std::env::current_exe().map_err(|e| format!("can't find brigade's own binary: {e}"))?;
            let cwd = std::env::current_dir().map_err(|e| format!("can't read the current directory: {e}"))?;
            brigade::mcp::serve(settings, exe, cwd)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Wait { run, timeout, json } => {
            let (_, dir) = RunDir::open(&settings, &run)?;
            let started = Instant::now();
            let state = dir.wait(timeout.map(Duration::from_secs), &orphan_check());
            print_state(&settings, &dir, &state, json, started.elapsed().as_secs())
        }
        Command::Cancel { run, json } => {
            let (_, dir) = RunDir::open(&settings, &run)?;
            let state = dir.state();
            if let State::Finished(_) = state {
                if !json {
                    eprintln!("[brigade] run {run} had already finished, so there was nothing to cancel");
                    return print_state(&settings, &dir, &state, json, 0);
                }
                let record = dir.record()?;
                let mut value: serde_json::Value = serde_json::from_str(&report::state_json(
                    &record,
                    &state,
                    dir.path(),
                    dir.worktree_report().as_ref(),
                ))
                .expect("state json parses");
                value["already_finished"] = true.into();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).expect("json values serialize")
                );
                return Ok(exit_code(&state));
            }
            let state = dir.cancel("cancelled with brigade cancel")?;
            let _ = print_state(&settings, &dir, &state, json, 0)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Capacity { clear, refresh, json } => {
            if let Some(account) = clear {
                let roster = Roster::load(&settings.roster_file).map_err(|e| e.to_string())?;
                let known = roster.accounts().iter().any(|a| a.name == account)
                    || accounts::known(&settings).contains(&account);
                if !known {
                    return Err(format!("there's no {account} account"));
                }
                let cleared = accounts::clear(&settings, &account, runs::now())?;
                println!("{}", report::cleared(&account, &cleared));
                return Ok(ExitCode::SUCCESS);
            }
            let roster = Roster::load(&settings.roster_file).map_err(|e| e.to_string())?;
            if refresh {
                for failure in capacity::refresh(&settings, &roster, runs::now()) {
                    eprintln!("brigade: {failure}");
                }
            }
            let accounts = capacity::capacity(&settings, &roster, runs::now(), &env_var);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&accounts).expect("capacity serializes")
                );
            } else {
                print!("{}", report::capacity(&accounts, runs::now()));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Runs { prune: true, .. } => {
            let pruned = runs::prune(&settings, Duration::ZERO, None);
            println!("deleted {pruned} finished run(s)");
            Ok(ExitCode::SUCCESS)
        }
        Command::Runs { state, json, .. } => {
            let runs: Vec<_> = runs::list(&settings)
                .into_iter()
                .filter(|run| state.as_deref().is_none_or(|s| run.state.name() == s))
                .collect();
            if json {
                let rows: Vec<_> = runs
                    .iter()
                    .map(|run| {
                        serde_json::json!({
                            "id": run.record.id,
                            "agent": run.record.agent.name,
                            "account": run.record.agent.account.name,
                            "state": run.state.name(),
                            "started_at": run.record.started_at,
                            "cwd": run.record.cwd,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows).expect("runs serialize"));
            } else {
                print!("{}", report::runs(&runs, runs::now()));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::InstallAgents => {
            let roster = Roster::load(&settings.roster_file).map_err(|e| e.to_string())?;
            let changes = install::install(&roster, &settings, &env_var)?;
            if changes.is_empty() {
                println!("the subagents for your roster's agents are up to date");
            }
            for change in changes {
                match change {
                    Change::Wrote(path) => println!("wrote {}", path.display()),
                    Change::Removed(path) => println!("removed {}", path.display()),
                    Change::NotOurs(path) => {
                        eprintln!("left {} alone: brigade didn't write it", path.display())
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Exec { run } => {
            let (record, dir) = RunDir::open(&settings, &run)?;
            if !matches!(dir.state(), State::Finished(_)) {
                runs::execute(&settings, record, &dir, settings.lease, &env_var);
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn run(settings: &Settings, args: RunArgs) -> Result<ExitCode, String> {
    if settings.in_codex_sandbox {
        return Err(
            "can't start a run inside Codex's sandbox, where a run ends with the shell call that started it \
                    and the agent's CLI may not reach its API. Run brigade with `sandbox_permissions: \
                    \"require_escalated\"`, or outside the sandbox"
                .into(),
        );
    }
    if settings.depth >= MAX_DEPTH {
        return Err(format!(
            "this is already a depth-{} brigade worker, and runs nest at most {MAX_DEPTH} deep",
            settings.depth
        ));
    }
    let roster = Roster::load(&settings.roster_file).map_err(|e| e.to_string())?;
    let routes = roster.routes(&args.agent);
    let first = routes.first().ok_or_else(|| {
        format!(
            "no agent `{}` in the roster; try one of: {}",
            args.agent,
            roster.names().join(", ")
        )
    })?;
    let fallback_name = first.fallback.clone();
    let mut routes: Vec<Agent> = routes.iter().map(|e| e.agent.clone()).collect();
    if let Some(account) = &args.account {
        routes.retain(|agent| &agent.account.name == account);
        if routes.is_empty() {
            return Err(format!("the {account} account doesn't offer {}", args.agent));
        }
    }
    if args.resume.is_some() && args.account.is_none() && routes.len() > 1 {
        let accounts: Vec<&str> = routes.iter().map(|a| a.account.name.as_str()).collect();
        return Err(format!(
            "{} is offered by the {} accounts; say which one the session is on with --account",
            args.agent,
            report::listing(&accounts, "and")
        ));
    }
    // A chosen model, or a session to continue, belongs to one route's harness.
    if args.model.is_some() || args.resume.is_some() {
        routes.truncate(1);
    }
    if let Some(effort) = args.effort {
        let takers: Vec<Agent> = routes.iter().filter(|a| a.supports(effort)).cloned().collect();
        if takers.is_empty() {
            let agent = &routes[0];
            return Err(format!(
                "{} runs in {}, which takes {}",
                agent.name,
                agent.harness,
                agent.effort_levels()
            ));
        }
        routes = takers;
    }
    let first_account = routes[0].account.name.clone();
    let mut routes = routes
        .into_iter()
        .enumerate()
        .map(|(i, route)| match (i, expanded(settings, route)) {
            (1.., Err(error)) => Err(format!("{error}; --account {first_account} runs without that route")),
            (_, result) => result,
        })
        .collect::<Result<Vec<_>, _>>()?;
    let agent = routes.remove(0);
    let effort = args.effort.or(agent.effort);
    if args.resume.is_some() && !agent.harness.can_resume() {
        return Err(format!(
            "{} runs in {}, which can't continue a session: its harness has no resume_args",
            agent.name, agent.harness
        ));
    }
    // A resumed session lives in its own harness, where no other agent can pick it up.
    let fallback = match (&args.fallback, args.no_fallback || args.resume.is_some()) {
        (Some(name), _) => Some(name.clone()),
        (None, false) => fallback_name,
        (None, true) => None,
    };
    if let Some(name) = &fallback {
        if name == &agent.name {
            return Err(format!("{name} can't fall back to itself"));
        }
        let fallback_routes = roster.routes(name);
        if fallback_routes.is_empty() {
            return Err(format!(
                "no agent `{name}` to fall back to; try one of: {}",
                roster.names().join(", ")
            ));
        }
        for entry in fallback_routes {
            let skip = if args.fallback.is_some() {
                "leave out --fallback to run without it"
            } else {
                "--no-fallback runs without it"
            };
            let route = expanded(settings, entry.agent.clone())
                .map_err(|error| format!("{error}; it's {}'s fallback, so {skip}", agent.name))?;
            routes.push(route);
        }
    }
    let task = read_task(&args.task)?;
    let cwd = args
        .cwd
        .map(Ok)
        .unwrap_or_else(std::env::current_dir)
        .map_err(|e| format!("no cwd: {e}"))?;
    let cwd = cwd
        .canonicalize()
        .map_err(|e| format!("can't use {} as the cwd: {e}", cwd.display()))?;
    if !cwd.is_dir() {
        return Err(format!("can't use {} as the cwd: it isn't a directory", cwd.display()));
    }
    runs::prune(settings, runs::KEEP_RUNS, Some(&cwd));

    let (id, dir) = RunDir::allocate(settings, &agent.name)?;
    let (worktree, cwd) = if args.worktree {
        match worktree::create(settings, &cwd, &id) {
            Ok((worktree, run_cwd)) => (Some(worktree), run_cwd),
            Err(error) => {
                dir.discard();
                return Err(error);
            }
        }
    } else {
        (worktree::existing(settings, &cwd), cwd)
    };
    let record = RunRecord {
        id,
        cwd,
        model: args.model.unwrap_or_else(|| agent.model.clone()),
        agent,
        effort,
        access: if args.write { Access::Write } else { Access::ReadOnly },
        worktree,
        resume: args.resume,
        depth: settings.depth + 1,
        started_at: runs::now(),
        next: routes,
        asked_effort: args.effort,
        fell_back_from: Vec::new(),
        waited: None,
        harness_session: None,
        wait: args.wait,
    };
    dir.write_request(&record, &task)?;

    if args.detach {
        runs::spawn_worker(&record, &dir)?;
        if args.json {
            print!("{}", report::state_json(&record, &State::Running, dir.path(), None));
        } else {
            print!("{}", report::started(&record));
        }
        return Ok(ExitCode::SUCCESS);
    }

    trap_interrupt();
    let mut worker = runs::spawn_worker(&record, &dir)?;
    // Reaped here so a worker that dies shows up as gone rather than as a zombie.
    std::thread::spawn(move || worker.wait());
    let orphaned = orphan_check();
    let started = Instant::now();
    let signal = || INTERRUPTED.load(Ordering::SeqCst);
    let state = match dir.wait(None, &|| signal() != 0 || orphaned()) {
        State::Running | State::Waiting if signal() != 0 => dir.cancel(&interrupted_by(signal()))?,
        state => state,
    };
    let code = print_state(settings, &dir, &state, args.json, started.elapsed().as_secs())?;
    // A shell's own convention: 128 plus the signal's number.
    Ok(match signal() {
        0 => code,
        signal => ExitCode::from(128 + signal as u8),
    })
}

/// The route with its model's variables expanded, so a missing variable is
/// reported before anything starts and the record names the model the harness
/// really gets.
fn expanded(settings: &Settings, mut agent: Agent) -> Result<Agent, String> {
    let unset = |UnsetVar(name)| {
        let place = match &settings.mcp_host {
            Some(host) => format!(" in the environment {host} gave brigade's MCP server"),
            None => String::new(),
        };
        format!(
            "`{}` on the {} account needs ${name}, which isn't set{place}",
            agent.name, agent.account.name
        )
    };
    for value in agent.env.values().chain(&agent.args) {
        expand(value, &env_var).map_err(unset)?;
    }
    agent.model = expand(&agent.model, &env_var).map_err(unset)?;
    Ok(agent)
}

/// What a waiting run waits for, as `brigade wait` explains it.
fn waiting_for(settings: &Settings, record: &RunRecord) -> String {
    let account = &record.agent.account;
    let running = || runs::counts(settings).get(&account.name).map_or(0, |c| c.running);
    let availability = accounts::load(settings, &account.name).availability(
        &record.model,
        Some(&record.id),
        &running,
        account.max_runs,
        runs::now(),
        &|id| runs::is_going(settings, id),
    );
    match (availability, account.max_runs) {
        (Availability::Limited { limit, .. }, _) => match limit.until {
            Some(until) => format!("which is limited until {}", accounts::local_time(until)),
            None => format!(
                "which is limited, and brigade tries it again after {}",
                accounts::local_time(limit.retry_at)
            ),
        },
        (Availability::Probing { probe, .. }, _) => format!("which is limited while run {probe} tries it"),
        (Availability::Full, Some(max)) => format!("which is already running as many as it takes ({max})"),
        (Availability::Free | Availability::Full, _) => "for a slot".to_string(),
    }
}

/// True once whoever started this process is gone. A waiter whose forwarder
/// was killed outright lives on as an orphan, and must stop renewing the lease
/// so the run is cancelled. It doesn't cancel by itself: a harness's shell
/// timeout kills the waiter's callers too, and the forwarder then waits again.
fn orphan_check() -> impl Fn() -> bool {
    let lineage = Lineage::of_self();
    let checked = Cell::new(Instant::now());
    let broken = Cell::new(false);
    move || {
        // ps is a process per call; every couple of seconds is plenty.
        if !broken.get() && checked.get().elapsed() >= ORPHAN_CHECK_EVERY {
            checked.set(Instant::now());
            broken.set(lineage.is_broken());
        }
        broken.get()
    }
}

extern "C" fn on_interrupt(signal: libc::c_int) {
    INTERRUPTED.store(signal, Ordering::SeqCst);
}

fn interrupted_by(signal: i32) -> String {
    match signal {
        libc::SIGINT => "interrupted".to_string(),
        libc::SIGHUP => "its terminal closed (SIGHUP)".to_string(),
        libc::SIGTERM => "brigade was told to stop (SIGTERM)".to_string(),
        other => format!("brigade got signal {other}"),
    }
}

/// Ctrl-C, SIGTERM or a closed terminal cancels a foreground run. The worker
/// sits in a session of its own, out of reach of those signals, so brigade
/// passes them on.
fn trap_interrupt() {
    let handler: extern "C" fn(libc::c_int) = on_interrupt;
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(signal, handler as libc::sighandler_t);
        }
    }
}

/// Reads the run afresh, since a run that fell back now names its fallback agent.
fn print_state(settings: &Settings, dir: &RunDir, state: &State, json: bool, waited: u64) -> Result<ExitCode, String> {
    let record = &dir.record()?;
    if json {
        print!(
            "{}",
            report::state_json(record, state, dir.path(), dir.worktree_report().as_ref())
        );
    }
    match state {
        State::Finished(Outcome::Done { session, message }) => {
            if !json {
                print!(
                    "{}",
                    report::done(record, session.as_deref(), message, dir.worktree_report().as_ref())
                );
            }
        }
        State::Finished(Outcome::Failed { error }) => {
            if !json {
                eprint!(
                    "{}",
                    report::failed(record, error, dir.path(), dir.worktree_report().as_ref())
                );
            }
        }
        State::Finished(outcome @ Outcome::Limited { .. }) => {
            if !json {
                eprint!(
                    "{}",
                    report::limited(record, outcome, dir.path(), dir.worktree_report().as_ref())
                );
            }
        }
        State::Finished(Outcome::Cancelled { reason }) => {
            if !json {
                eprint!(
                    "{}",
                    report::cancelled(record, reason, dir.path(), dir.worktree_report().as_ref())
                );
            }
        }
        State::Running => {
            if !json {
                print!("{}", report::still_running(record, waited));
            }
        }
        State::Waiting => {
            if !json {
                print!(
                    "{}",
                    report::still_waiting(record, &waiting_for(settings, record), waited)
                );
            }
        }
        State::Lost => {
            if !json {
                eprint!("{}", report::lost(record, dir.path()));
            }
        }
    }
    Ok(exit_code(state))
}

fn exit_code(state: &State) -> ExitCode {
    match state {
        State::Finished(Outcome::Done { .. }) => ExitCode::SUCCESS,
        State::Finished(Outcome::Limited { .. }) => ExitCode::from(LIMITED),
        State::Finished(Outcome::Failed { .. } | Outcome::Cancelled { .. }) | State::Lost => ExitCode::FAILURE,
        State::Running | State::Waiting => ExitCode::from(STILL_RUNNING),
    }
}

fn read_task(words: &[String]) -> Result<String, String> {
    let task = if words.is_empty() || words == ["-"] {
        let mut stdin = std::io::stdin();
        if stdin.is_terminal() {
            return Err("give the task as arguments or on stdin".into());
        }
        let mut task = String::new();
        stdin
            .read_to_string(&mut task)
            .map_err(|e| format!("can't read the task from stdin: {e}"))?;
        task
    } else {
        words.join(" ")
    };
    let task = task.trim().to_string();
    if task.is_empty() {
        return Err("the task is empty".into());
    }
    Ok(task)
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}
