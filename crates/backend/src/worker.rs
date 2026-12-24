//! Runs a run: takes a slot for it and supervises the harness.

use crate::accounts::{self, ChangeError, Update};
use crate::invocation::{self, HarnessLimit, LimitScope, ParseFailure, Request, RunUsage, UsageWindow};
use crate::json;
use crate::process::{SignalTrap, Tree, pid, stop};
use crate::roster_file;
use crate::runs::{
    CancelReason, HarnessEnd, HarnessSession, Limited, Outcome, POLL, RunDir, RunError, RunRecord, TERM_GRACE, Warned,
    is_going,
};
use crate::settings::{DEPTH_VAR, Settings};
use crate::slots::{Slot, left_on_hitting, take_slot};
use crate::usage;
use crate::worker_log::WorkerLog;
use crate::worktree::{self, Finish};
use brigade_domain::limits::{
    AccountState, At, Cause, FIVE_HOURS_MINS, LimitInEffect, Scope, Usage, UsageStatus, WEEK_MINS, Window,
};
use brigade_domain::run_id::RunId;
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How often the worker saves the harness's process tree, so whoever finds the
/// worker gone can stop what it left behind.
const TREE_SAVE: Duration = Duration::from_secs(2);
/// Linux's limit on one command-line argument. agy takes the whole task as one.
const MAX_ARG_BYTES: usize = 128 * 1024;

/// The worker's job: takes a slot on the first of the run's routes that has
/// capacity, its fallback's only once every route of its own agent is
/// limited, runs the harness CLI until it exits, the run is cancelled or its
/// lease lapses, and records the outcome. A limit hit during the run sends it
/// back to look at its routes again. `word_change` is what its log says of an
/// account's state that couldn't be changed.
pub fn execute(
    settings: &Settings,
    record: RunRecord,
    dir: &RunDir,
    lease: Duration,
    word_change: fn(&ChangeError) -> String,
) {
    let log = &WorkerLog::new(settings, word_change);
    let signals = SignalTrap::install(&[libc::SIGTERM, libc::SIGHUP]);
    let mut record = record;
    let stopped = || stop_reason(dir, lease, &signals, log);
    let task = dir.task();
    // The limit the run hit on its route, which it ends with if it looks
    // again and no route can take it.
    let mut hit: Option<Cause> = None;
    let outcome = match &task {
        Err(error) => Outcome::Failed { error: error.clone() },
        Ok(task) => loop {
            let outcome = match (
                take_slot(settings, &mut record, hit.as_ref(), dir, stopped, log),
                hit.take(),
            ) {
                (Slot::Taken, _) => {
                    let (outcome, session) = run_harness(settings, &record, dir, task, lease, &signals, log);
                    if let Some(id) = session.filter(|_| !matches!(outcome, Outcome::Done { .. })) {
                        record.harness_session = Some(HarnessSession {
                            route: record.current,
                            id,
                        });
                        save(dir, &record, log);
                    }
                    outcome
                }
                (Slot::Limited { left, route, limit }, hit) => {
                    record.end_on(route, left);
                    save(dir, &record, log);
                    break Outcome::Limited(match hit {
                        Some(cause) => Limited {
                            cause,
                            ..Limited::new(true, limit)
                        },
                        None => Limited::new(false, limit),
                    });
                }
                (Slot::Ended(outcome), _) => break outcome,
            };
            match &outcome {
                // A run with other routes, or asked to wait, outlasts a limit it hits.
                Outcome::Limited(Limited { cause, ran: true, .. }) if record.routes.len() > 1 || record.wait => {
                    // The run gives up its slot and looks at every route again.
                    if let Err(error) = dir.give_up_slot(&record, left_on_hitting(&record, cause)) {
                        break Outcome::Failed {
                            error: RunError::File { error },
                        };
                    }
                    hit = Some(cause.clone());
                }
                Outcome::Limited(_) | Outcome::Done { .. } | Outcome::Failed { .. } | Outcome::Cancelled { .. } => {
                    break outcome;
                }
            }
        },
    };
    let finish = match &outcome {
        Outcome::Done { .. } => Finish::Commit {
            message: worktree::commit_message(
                task.as_deref().unwrap_or(""),
                &record.id,
                &record.route().agent,
                &record.route().account,
            ),
        },
        Outcome::Failed { .. } | Outcome::Limited(_) | Outcome::Cancelled { .. } => Finish::Tidy,
    };
    noted(dir.finish_worktree(&record, finish), log);
    if let Err(error) = noted(dir.write_outcome(&outcome), log) {
        log.note(&format!("couldn't record the run's outcome: {error}"));
    }
}

/// What `warned` came to, once its warnings are in the worker's log.
fn noted<T>(warned: Warned<T>, log: &WorkerLog) -> T {
    for warning in &warned.warnings {
        log.note(&warning.to_string());
    }
    warned.value
}

/// Saves what a run that's ending came to know: the session to resume, or the
/// route it ends on. The outcome is still to be written, so a failure is only
/// the log's to tell.
fn save(dir: &RunDir, record: &RunRecord, log: &WorkerLog) {
    if let Err(error) = dir.write_record(record) {
        log.note(&format!("couldn't save the run's record: {error}"));
    }
}

fn stop_reason(dir: &RunDir, lease: Duration, signals: &SignalTrap, log: &WorkerLog) -> Option<CancelReason> {
    if let Some(signal) = signals.signal() {
        return Some(CancelReason::WorkerSignal { signal });
    }
    noted(dir.cancel_reason(), log).or_else(|| {
        dir.lease_lapsed(lease)
            .then_some(CancelReason::LeaseLapsed { secs: lease.as_secs() })
    })
}

/// Runs the harness once, and returns the outcome and the session the harness
/// reported, if any.
fn run_harness(
    settings: &Settings,
    record: &RunRecord,
    dir: &RunDir,
    task: &str,
    lease: Duration,
    signals: &SignalTrap,
    log: &WorkerLog,
) -> (Outcome, Option<String>) {
    let ran = run_harness_once(settings, record, dir, task, lease, signals, log);
    // A run probes a limit for one attempt. Getting through or hitting the
    // same limit again already settled it; however else the attempt ended,
    // even on another limit, the next run may try it.
    record_on_account(settings, &record.route().account, log, |state| {
        state.release_probe(&record.id)
    });
    ran
}

/// How the harness process ended.
enum HarnessExit {
    Exited(ExitStatus),
    Stopped(CancelReason),
}

fn run_harness_once(
    settings: &Settings,
    record: &RunRecord,
    dir: &RunDir,
    task: &str,
    lease: Duration,
    signals: &SignalTrap,
    log: &WorkerLog,
) -> (Outcome, Option<String>) {
    let failed = |error: RunError| (Outcome::Failed { error }, None);
    let logs = noted(dir.fresh_harness_logs(), log);
    let route = record.route();
    let resolved = match record.resolve(&settings.env) {
        Ok(resolved) => resolved,
        Err(unset) => return failed(RunError::UnsetVar(unset)),
    };
    let invocation = invocation::build(
        Request {
            harness: &route.harness,
            resolved,
            effort: record.effort(),
            access: record.access,
            cwd: &record.cwd,
            resume: record.resume.as_deref(),
            task,
            worktree: record.worktree.as_ref(),
        },
        dir.path(),
    );

    if let Some(arg) = invocation.args.iter().find(|a| a.len() >= MAX_ARG_BYTES) {
        return failed(RunError::TaskTooLong {
            bytes: arg.len(),
            max: MAX_ARG_BYTES,
            program: invocation.program,
        });
    }
    let (stdout, stderr) = match (fs::File::create(&logs.stdout), fs::File::create(&logs.stderr)) {
        (Ok(out), Ok(err)) => (out, err),
        (Err(e), _) | (_, Err(e)) => return failed(RunError::Logs { error: e.to_string() }),
    };
    let mut command = Command::new(&invocation.program);
    // The agent's git commands are for the run's directory. A route's own env,
    // set after this, can still name a repo.
    worktree::without_repo_vars(&mut command)
        .args(&invocation.args)
        .envs(invocation.env.iter().map(|(k, v)| (k, v)))
        .env(DEPTH_VAR, record.depth.to_string())
        .current_dir(&invocation.cwd)
        .stdin(match invocation.stdin {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0);
    #[cfg(target_os = "linux")]
    // SAFETY: prctl is async-signal-safe. The harness dies with the worker
    // rather than running on unwatched if the worker is killed.
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    let started = settings.now();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == ErrorKind::NotFound && !invocation.cwd.is_dir() => {
            return failed(RunError::CwdGone { cwd: invocation.cwd });
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return failed(RunError::NotOnPath {
                program: invocation.program,
            });
        }
        Err(e) => {
            return failed(RunError::CantStart {
                program: invocation.program,
                error: e.to_string(),
            });
        }
    };
    // Without its pid or its tree, nobody could stop the harness if this
    // worker died.
    if let Err(error) = dir.save_harness(child.id()) {
        log.note(&format!("couldn't save the harness's pid: {error}"));
    }
    log.note(&format!("started `{}` as pid {}", invocation.program, child.id()));
    if let (Some(mut pipe), Some(prompt)) = (child.stdin.take(), invocation.stdin.clone()) {
        std::thread::spawn(move || {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a harness that exits early closes the pipe, and its exit status tells the story"
            )]
            let _ = pipe.write_all(prompt.as_bytes());
        });
    }

    let mut tree = Tree::default();
    let mut last_save: Option<Instant> = None;
    let exit = loop {
        if last_save.is_none_or(|at| at.elapsed() >= TREE_SAVE) {
            match tree.relisted(pid(child.id())) {
                Ok(relisted) => tree = relisted,
                Err(error) => note_unlisted(&error, log),
            }
            if let Err(error) = dir.save_tree(&tree.saved()) {
                log.note(&format!("couldn't save the harness's process tree: {error}"));
            }
            last_save = Some(Instant::now());
        }
        match child.try_wait() {
            Ok(Some(status)) => break HarnessExit::Exited(status),
            Ok(None) => {}
            Err(e) => {
                return failed(RunError::LostTrack {
                    program: invocation.program,
                    error: e.to_string(),
                });
            }
        }
        if let Some(reason) = stop_reason(dir, lease, signals, log) {
            log.note(&format!("stopping it: {}", json::compact(&reason)));
            let stopped = stop(&mut child, TERM_GRACE);
            if let Some(error) = &stopped.unlisted {
                note_unlisted(error, log);
            }
            log.note(match stopped.on_sigterm {
                true => "it stopped on SIGTERM",
                false => "it was still running after SIGTERM, so it got SIGKILL",
            });
            break HarnessExit::Stopped(reason);
        }
        std::thread::sleep(POLL);
    };

    let succeeded = matches!(exit, HarnessExit::Exited(status) if status.success());
    let output = invocation::read_output(&invocation, &logs.stdout, &logs.stderr, succeeded);
    let parsed = invocation::parse(&route.harness, &output, settings.now(), settings.local_zone.as_deref());
    let status = match exit {
        HarnessExit::Exited(status) => status,
        // A stopped harness may already have named the conversation it began.
        HarnessExit::Stopped(reason) => return (Outcome::Cancelled { reason }, parsed.session),
    };
    let ended = HarnessEnd::from(status);
    log.note(&format!("it {ended}"));
    // A harness a signal killed never got to stop the commands it was
    // running. One that exits by itself chose what to leave, such as a server
    // the task asked it to start.
    if status.signal().is_some()
        && let Err(error) = Tree::kill_left(&tree.saved(), pid(child.id()), None)
    {
        log.note(&format!("couldn't stop what it left running: {error}"));
    }
    let attempt = match parsed.result {
        Ok(reply) => Attempt::Ended(match (&record.resume, &parsed.session) {
            (Some(asked), Some(got)) if asked != got => Outcome::Failed {
                error: RunError::OtherSession {
                    product: route.harness.product().to_string(),
                    asked: asked.clone(),
                    started: got.clone(),
                },
            },
            _ => Outcome::Done {
                session: parsed.session.clone(),
                message: reply.message,
            },
        }),
        // The harness's own error already says it all; its stderr would repeat it.
        Err(ParseFailure::Limited(limit)) => Attempt::HitLimit(limit),
        Err(ParseFailure::Reported(error)) => Attempt::Ended(Outcome::Failed {
            error: RunError::Said(error),
        }),
        Err(ParseFailure::NoResult(problem)) => Attempt::Ended(Outcome::Failed {
            error: RunError::NoResult {
                program: invocation.program,
                problem,
                ended,
                stderr: tail_lines(&output.stderr, 20),
            },
        }),
    };
    (
        note_account(settings, record, attempt, started, parsed.usage, log),
        parsed.session,
    )
}

/// Says in the worker's log, the first time, that the harness's processes can't
/// be listed.
fn note_unlisted(error: &str, log: &WorkerLog) {
    static NOTED: AtomicBool = AtomicBool::new(false);
    if !NOTED.swap(true, Ordering::SeqCst) {
        log.note(&format!(
            "can't list the harness's processes, so only its process group is stopped: {error}"
        ));
    }
}

/// How a harness attempt ended, as its reply showed.
enum Attempt {
    Ended(Outcome),
    /// On a usage limit, which the account's state then says when it lifts.
    HitLimit(HarnessLimit),
}

/// Records what the attempt, which began at `started`, showed about the run's
/// account, and gives the run's outcome: for a limit it hit, with when the
/// limit lifts.
fn note_account(
    settings: &Settings,
    record: &RunRecord,
    attempt: Attempt,
    started: u64,
    usage: Option<RunUsage>,
    log: &WorkerLog,
) -> Outcome {
    let route = record.route();
    let model = record.model_meant_on(record.current);
    let now = settings.now();
    let usage = usage.map(|usage| stored_usage(usage, now));
    match attempt {
        Attempt::Ended(outcome) => {
            record_on_account(settings, &route.account, log, |state| {
                if let Some(usage) = &usage {
                    state.record_usage(usage.clone(), model, started);
                }
                if let Outcome::Done { .. } = &outcome {
                    state.record_success(model, started);
                }
            });
            outcome
        }
        Attempt::HitLimit(limit) => {
            let scope = match limit.scope {
                LimitScope::Account => Scope::Account,
                LimitScope::Model => Scope::Model(model.to_string()),
            };
            let in_effect = record_on_account(settings, &route.account, log, |state| {
                if let Some(usage) = &usage {
                    state.usage = Some(usage.clone());
                }
                state.record_limit(&scope, &limit.message, limit.resets_at, now)
            });
            let held = match limit.resets_at {
                Some(_) => None,
                None => holding_after_quotas(settings, record, model, now, log),
            };
            Outcome::Limited(Limited {
                cause: Cause::Message(limit.message),
                ..Limited::new(true, held.unwrap_or(in_effect))
            })
        }
    }
}

/// After a limit hit that gave no reset time, reads the account's quotas, as
/// `capacity --refresh` does, and records them, so that a used-up quota
/// covering `model` holds runs back until it resets instead of only for the
/// backoff. Returns what holds a run on `model` back once they're recorded;
/// None when the account's quotas can't be read, which leaves the backoff.
fn holding_after_quotas(
    settings: &Settings,
    record: &RunRecord,
    model: &str,
    now: u64,
    log: &WorkerLog,
) -> Option<LimitInEffect> {
    let roster = roster_file::load(&settings.roster_file)
        .map_err(|error| {
            log.note(&format!(
                "couldn't load the roster to read the account's usage: {error}"
            ))
        })
        .ok()?;
    let account = roster.account(&record.route().account)?;
    let quotas = usage::read(settings, &roster, account, now)?
        .map_err(|error| log.note(&format!("couldn't read the {} account's usage: {error}", account.name)))
        .ok()?;
    let alive = |id: &RunId| is_going(settings, id);
    record_on_account(settings, &account.name, log, |state| {
        state.record_quotas(quotas.clone(), now);
        state.holding(model, Some(&record.id), At::new(now, &alive))
    })
}

/// What the account's state keeps of the harness's usage report.
fn stored_usage(reported: RunUsage, at: u64) -> Usage {
    Usage {
        at,
        status: match reported.status {
            invocation::UsageStatus::Allowed => UsageStatus::Allowed,
            invocation::UsageStatus::AllowedWarning => UsageStatus::AllowedWarning,
            invocation::UsageStatus::Rejected => UsageStatus::Rejected,
            invocation::UsageStatus::Other(status) => UsageStatus::Other(status),
        },
        window: match reported.window {
            Some(UsageWindow::FiveHour) => Window::Minutes(FIVE_HOURS_MINS),
            Some(UsageWindow::SevenDay) => Window::Minutes(WEEK_MINS),
            Some(UsageWindow::Other(window)) => Window::Named(window),
            None => Window::Unnamed,
        },
        utilization: reported.utilization,
        resets_at: reported.resets_at,
    }
}

/// Changes the stored state of a run's account as an attempt ends. The run's
/// outcome doesn't wait on the change reaching the file: a failure goes to
/// the worker's log, and the caller still gets what `f` made of the attempt,
/// worked out against no earlier state when the account's can't be read.
fn record_on_account<T>(settings: &Settings, account: &str, log: &WorkerLog, f: impl Fn(&mut AccountState) -> T) -> T {
    match accounts::update(settings, account, &f) {
        Update::Saved(recorded) => recorded,
        Update::Unsaved { value, error } => {
            log.note(&format!("couldn't save the {account} account's state: {error}"));
            value
        }
        Update::NotRun(error) => {
            log.note(&format!("couldn't record what the run showed: {}", log.change(&error)));
            f(&mut AccountState::default())
        }
    }
}

fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let skipped = lines.len().saturating_sub(n);
    lines.get(skipped..).unwrap_or_default().join("\n")
}
