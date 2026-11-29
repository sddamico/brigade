//! Takes a slot on the run's account and supervises the harness.

use crate::access::Access;
use crate::accounts::{self, Availability, Limit, Usage};
use crate::harness::Harness;
use crate::invocation::{self, ParseFailure, Request};
use crate::lock::write_atomic;
use crate::process::{SignalTrap, Tree, stop};
use crate::runs::{Outcome, POLL, RunDir, RunRecord, Skip, StoredRoute, TERM_GRACE, Waited, counts, is_going, note};
use crate::settings::{DEPTH_VAR, Settings};
use crate::worktree::{self, WorktreeReport};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How often the worker saves the harness's process tree, so whoever finds the
/// worker gone can stop what it left behind.
const TREE_SAVE: Duration = Duration::from_secs(2);
/// Linux's limit on one command-line argument. agy takes the whole task as one.
const MAX_ARG_BYTES: usize = 128 * 1024;

/// How often a waiting run looks for a slot on its account. Each look takes the
/// account's lock and reads every run, so it's slower than the lease checks.
const SLOT_POLL: Duration = Duration::from_secs(2);
/// Claude Code's usage windows that span every model on the account.
const ACCOUNT_WINDOWS: [&str; 2] = ["five_hour", "seven_day"];

/// The worker's job: takes a slot on the run's account, runs the harness CLI
/// until it exits, the run is cancelled or its lease lapses, and records the
/// outcome. A limited account, known beforehand or hit during the run, hands
/// the run to its fallback when it has one.
pub fn execute(settings: &Settings, record: RunRecord, dir: &RunDir, lease: Duration) -> Outcome {
    let signals = SignalTrap::install(&[libc::SIGTERM, libc::SIGHUP]);
    let mut record = record;
    let task = dir.task();
    let outcome = match &task {
        Err(error) => Outcome::Failed { error: error.clone() },
        Ok(task) => loop {
            let outcome = match take_slot(settings, &record, dir, lease, &signals) {
                Slot::Taken(index, skip, waited) => {
                    if index > 0 {
                        record = record.switch(index - 1, skip.expect("a route left behind says why"));
                    }
                    if let Some(waited) = waited {
                        let before = record.waited.as_ref().map_or(0, |w| w.secs);
                        record.waited = Some(Waited {
                            secs: before + waited.secs,
                            why: waited.why,
                        });
                    }
                    // Written before it starts, so a waiter reports the route that runs.
                    if let Err(error) = dir.write_record(&record) {
                        break Outcome::Failed { error };
                    }
                    let (outcome, session) = run_harness(settings, &record, dir, task, lease, &signals);
                    if !matches!(outcome, Outcome::Done { .. }) && session.is_some() {
                        record.harness_session = session;
                        let _ = dir.write_record(&record);
                    }
                    outcome
                }
                Slot::Limited { limit, model, probe } => Outcome::Limited {
                    error: limit.message,
                    ran: false,
                    until: limit.until,
                    retry_at: (limit.until.is_none() && probe.is_none()).then_some(limit.retry_at),
                    model,
                    probe,
                },
                Slot::Ended(outcome) => outcome,
            };
            match &outcome {
                Outcome::Limited { error, ran: true, .. } if !record.next.is_empty() => {
                    let skip = Skip {
                        error: error.clone(),
                        limited: true,
                    };
                    record = record.switch(0, skip);
                    // The run gives up its slot and waits for one on the next route's account.
                    if let Err(error) = dir.write_record(&record).and_then(|_| dir.mark_waiting()) {
                        break Outcome::Failed { error };
                    }
                }
                // A run asked to wait outlasts a limit it hits, too.
                Outcome::Limited { ran: true, .. } if record.wait => {
                    if let Err(error) = dir.mark_waiting() {
                        break Outcome::Failed { error };
                    }
                }
                _ => break outcome,
            }
        },
    };
    let record = &record;
    // A read-only run in a worktree, such as a review of a team member's work,
    // leaves whatever is in it alone.
    if let Some(worktree) = record.worktree.as_ref().filter(|_| record.access == Access::Write) {
        let state = match &outcome {
            Outcome::Done { .. } => worktree::commit(
                worktree,
                &worktree::commit_message(
                    task.as_deref().unwrap_or(""),
                    &record.id,
                    &record.route.agent,
                    &record.route.account,
                ),
            ),
            Outcome::Failed { .. } | Outcome::Limited { .. } | Outcome::Cancelled { .. } => worktree::tidy(worktree),
        };
        let report = WorktreeReport {
            worktree: state,
            checkout_changed: worktree::checkout_change(worktree),
        };
        let _ = write_atomic(
            &dir.file("worktree.json"),
            &serde_json::to_vec_pretty(&report).expect("reports serialize"),
        );
    }
    // A `brigade cancel` that gave up on the worker may have recorded the
    // outcome already.
    if dir.outcome().is_none()
        && let Err(error) = dir.write_outcome(&outcome)
    {
        return Outcome::Failed { error };
    }
    outcome
}

enum Slot {
    /// A slot on the route at this index of the run's routes, the current one
    /// first, why the current one was left behind if it was, and how long the
    /// run waited for it.
    Taken(usize, Option<Skip>, Option<Waited>),
    /// Every route is limited and the run won't wait: the first route's limit,
    /// its model when the limit is on the model alone, and the run trying it
    /// if one is.
    Limited {
        limit: Limit,
        model: Option<String>,
        probe: Option<String>,
    },
    Ended(Outcome),
}

/// Takes a slot on the first route that has capacity. Waits while a route is
/// only full, or when the run asked to wait out its limits.
fn take_slot(settings: &Settings, record: &RunRecord, dir: &RunDir, lease: Duration, signals: &SignalTrap) -> Slot {
    let started = Instant::now();
    let mut next_look = started;
    let mut waiting_for: Option<String> = None;
    loop {
        if let Some(reason) = stop_reason(dir, lease, signals) {
            return Slot::Ended(Outcome::Cancelled { reason });
        }
        if Instant::now() >= next_look {
            let routes = std::iter::once((&record.route, record.model.as_str()))
                .chain(record.next.iter().map(|route| (route, route.model.as_str())));
            let (mut skip, mut first_limit, mut any_full) = (None, None, false);
            for (index, (route, model)) in routes.enumerate() {
                let (limit, model, probe) = match claim(settings, route, model, &record.id, dir) {
                    Ok(Availability::Free) => {
                        let waited = waiting_for.map(|why| Waited {
                            secs: started.elapsed().as_secs(),
                            why,
                        });
                        return Slot::Taken(index, skip, waited);
                    }
                    Ok(Availability::Limited { limit, model }) => (limit, model, None),
                    Ok(Availability::Probing { limit, model, probe }) => (limit, model, Some(probe)),
                    Ok(Availability::Full) => {
                        if index == 0 {
                            skip = Some(Skip {
                                error: format!("the {} account was running as many runs as it takes", route.account),
                                limited: false,
                            });
                        }
                        any_full = true;
                        continue;
                    }
                    Err(error) => return Slot::Ended(Outcome::Failed { error }),
                };
                if index == 0 {
                    skip = Some(Skip {
                        error: limit.message.clone(),
                        limited: true,
                    });
                }
                first_limit.get_or_insert(Slot::Limited { limit, model, probe });
            }
            if !any_full
                && !record.wait
                && let Some(limited) = first_limit
            {
                return limited;
            }
            waiting_for = Some(if any_full {
                "for a free slot".to_string()
            } else {
                "for a usage limit to reset".to_string()
            });
            next_look = Instant::now() + SLOT_POLL;
        }
        std::thread::sleep(POLL);
    }
}

/// The route's availability to this run, read under the account's lock so two
/// runs can't both take the last slot. On `Free` the run has taken the slot,
/// and becomes the probe of any backoff on the route that ran out.
fn claim(
    settings: &Settings,
    route: &StoredRoute,
    model: &str,
    run: &str,
    dir: &RunDir,
) -> Result<Availability, String> {
    let now = settings.now();
    let account = &route.account;
    let _lock = accounts::lock(settings, account)?;
    let mut state = accounts::load(settings, account);
    let running = || counts(settings).get(account).map_or(0, |c| c.running);
    let availability = state.availability(model, Some(run), &running, route.max_runs, now, &|id| {
        is_going(settings, id)
    });
    if availability == Availability::Free {
        if state.claim_probe(model, run, now) {
            accounts::save(settings, account, &state)?;
        }
        fs::remove_file(dir.file("waiting")).map_err(|e| format!("can't take a slot: {e}"))?;
    }
    Ok(availability)
}

fn stop_reason(dir: &RunDir, lease: Duration, signals: &SignalTrap) -> Option<String> {
    match signals.signal() {
        None => {}
        Some(libc::SIGHUP) => return Some("brigade's worker got SIGHUP".to_string()),
        _ => return Some("brigade's worker got SIGTERM".to_string()),
    }
    dir.cancel_reason().or_else(|| {
        dir.lease_lapsed(lease)
            .then(|| format!("nobody waited on it for {}s", lease.as_secs()))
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
) -> (Outcome, Option<String>) {
    let outcome = run_harness_once(settings, record, dir, task, lease, signals);
    // A run probes a limit for one attempt. Getting through or hitting the
    // same limit again already settled it; however else the attempt ended,
    // even on another limit, the next run may try it.
    if let Err(error) = accounts::release_probe(settings, &record.route.account, &record.id) {
        note(&format!("couldn't let go of the limits the run was probing: {error}"));
    }
    let stdout = fs::read_to_string(dir.file("stdout.log")).unwrap_or_default();
    (outcome, invocation::session(&record.route.harness, &stdout))
}

fn run_harness_once(
    settings: &Settings,
    record: &RunRecord,
    dir: &RunDir,
    task: &str,
    lease: Duration,
    signals: &SignalTrap,
) -> Outcome {
    let last_message_file = dir.file("last-message.txt");
    let resolved = match record.resolve(&settings.env) {
        Ok(resolved) => resolved,
        Err(error) => {
            return Outcome::Failed {
                error: error.to_string(),
            };
        }
    };
    let invocation = invocation::build(Request {
        harness: &record.route.harness,
        resolved,
        effort: record.effort,
        access: record.access,
        cwd: &record.cwd,
        resume: record.resume.as_deref(),
        task,
        last_message_file: &last_message_file,
        worktree: record.worktree.as_ref(),
    });

    if let Some(arg) = invocation.args.iter().find(|a| a.len() >= MAX_ARG_BYTES) {
        return Outcome::Failed {
            error: format!(
                "`{}` takes the task as a command-line argument, and this one is {} bytes, where the system \
                 takes fewer than {MAX_ARG_BYTES}; put the long part in a file and point the task at it",
                invocation.program,
                arg.len(),
            ),
        };
    }
    let (stdout_path, stderr_path) = (dir.file("stdout.log"), dir.file("stderr.log"));
    // A run that moved to another route keeps each attempt's logs.
    if stdout_path.exists() {
        let attempt = (1..)
            .find(|n| !dir.file(&format!("stdout.{n}.log")).exists())
            .expect("a free name");
        let _ = fs::rename(&stdout_path, dir.file(&format!("stdout.{attempt}.log")));
        let _ = fs::rename(&stderr_path, dir.file(&format!("stderr.{attempt}.log")));
    }
    let (stdout, stderr) = match (fs::File::create(&stdout_path), fs::File::create(&stderr_path)) {
        (Ok(out), Ok(err)) => (out, err),
        (Err(e), _) | (_, Err(e)) => {
            return Outcome::Failed {
                error: format!("can't create the run's logs: {e}"),
            };
        }
    };
    let mut command = Command::new(&invocation.program);
    command
        .args(&invocation.args)
        .envs(invocation.env.iter().map(|(k, v)| (k, v)))
        .env(DEPTH_VAR, record.depth.to_string())
        .current_dir(&invocation.cwd)
        .stdin(if invocation.stdin.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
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
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == ErrorKind::NotFound && !invocation.cwd.is_dir() => {
            return Outcome::Failed {
                error: format!("can't run in {}: it no longer exists", invocation.cwd.display()),
            };
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Outcome::Failed {
                error: format!("`{}` isn't on PATH", invocation.program),
            };
        }
        Err(e) => {
            return Outcome::Failed {
                error: format!("can't start `{}`: {e}", invocation.program),
            };
        }
    };
    let _ = dir.write_pid("harness.pid", child.id());
    note(&format!("started `{}` as pid {}", invocation.program, child.id()));
    if let Some(mut stdin) = child.stdin.take() {
        let prompt = invocation.stdin.clone();
        // A harness that exits early closes the pipe; its exit status tells the story.
        std::thread::spawn(move || {
            let _ = stdin.write_all(prompt.as_bytes());
        });
    }

    let mut next_save = Instant::now();
    let status = loop {
        if Instant::now() >= next_save {
            let saved = Tree::of(child.id() as i32).saved();
            let _ = write_atomic(
                &dir.file("tree.json"),
                &serde_json::to_vec(&saved).expect("trees serialize"),
            );
            next_save = Instant::now() + TREE_SAVE;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                return Outcome::Failed {
                    error: format!("lost track of `{}`: {e}", invocation.program),
                };
            }
        }
        if let Some(reason) = stop_reason(dir, lease, signals) {
            note(&format!("stopping it: {reason}"));
            stop(&mut child, TERM_GRACE);
            return Outcome::Cancelled { reason };
        }
        std::thread::sleep(POLL);
    };
    note(&format!("it exited with {status}"));

    let stdout = fs::read_to_string(&stdout_path).unwrap_or_default();
    let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
    let last_message = fs::read_to_string(&last_message_file).ok();
    let usage = invocation::usage(&record.route.harness, &stdout);
    let outcome = match invocation::parse(
        &record.route.harness,
        &stdout,
        &stderr,
        last_message.as_deref(),
        status.success(),
    ) {
        Ok(reply) => match (&record.resume, &reply.session) {
            (Some(asked), Some(got)) if asked != got => Outcome::Failed {
                error: format!(
                    "{} didn't continue session {asked}; it started session {got} instead, so the earlier \
                     conversation isn't in it",
                    record.route.harness.product()
                ),
            },
            _ => Outcome::Done {
                session: reply.session,
                message: reply.message,
            },
        },
        // The harness's own error already says it all; its stderr would repeat it.
        Err(ParseFailure::Limited(error)) => Outcome::Limited {
            error,
            ran: true,
            until: None,
            retry_at: None,
            model: None,
            probe: None,
        },
        Err(ParseFailure::Reported(error)) => Outcome::Failed { error },
        Err(ParseFailure::NoResult(error)) if status.success() => Outcome::Failed { error },
        Err(ParseFailure::NoResult(error)) => {
            let tail = tail_lines(&stderr, 20);
            let detail = if tail.is_empty() {
                String::new()
            } else {
                format!("\n{tail}")
            };
            Outcome::Failed {
                error: format!("`{}` exited with {status}: {error}{detail}", invocation.program),
            }
        }
    };
    note_account(settings, record, outcome, usage)
}

/// Records what the run showed about its account, and fills a limited
/// outcome in with when the account frees up.
fn note_account(settings: &Settings, record: &RunRecord, outcome: Outcome, usage: Option<Usage>) -> Outcome {
    let account = &record.route.account;
    let now = settings.now();
    let rejected = usage.as_ref().filter(|u| u.status == "rejected");
    let rejected_until = rejected.and_then(|u| u.resets_at);
    // Claude Code names the window it hit. Its five-hour and seven-day windows
    // cover the whole account; anything else, and every other harness's limit,
    // is taken to be the model's own.
    let claude_window = rejected
        .and_then(|u| u.window.as_deref())
        .is_some_and(|w| ACCOUNT_WINDOWS.contains(&w));
    // A ChatGPT plan's usage limit covers every model on it, unless Codex says
    // which model it's for.
    let codex_plan = record.route.harness == Harness::Codex
        && matches!(&outcome, Outcome::Limited { error, .. } if !error.contains("usage limit for"));
    let account_wide = claude_window || codex_plan;
    let model = (!account_wide).then_some(record.model.as_str());
    if let Some(usage) = usage {
        let _ = accounts::record_usage(settings, account, Usage { at: now, ..usage });
    }
    match outcome {
        Outcome::Limited { error, ran, .. } => {
            // A reset already past, as from a clock or time zone that differs
            // from the harness's, is no reset time at all.
            let until = rejected_until
                .or_else(|| accounts::reset_in_message(&error, now))
                .or_else(|| claude_reset_in(record, &error, settings.local_zone.as_deref(), now))
                .filter(|until| *until > now);
            let limit = accounts::record_limit(settings, account, model, &error, until, now);
            Outcome::Limited {
                error,
                ran,
                until,
                retry_at: limit.ok().filter(|l| l.until.is_none()).map(|l| l.retry_at),
                model: model.map(String::from),
                probe: None,
            }
        }
        Outcome::Done { .. } => {
            let _ = accounts::record_success(settings, account, &record.model);
            outcome
        }
        outcome => outcome,
    }
}

/// Claude Code's limit message names its reset ("resets 1am
/// (America/New_York)") even when no rate-limit event came with a time.
fn claude_reset_in(record: &RunRecord, error: &str, local_zone: Option<&str>, now: u64) -> Option<u64> {
    if record.route.harness != Harness::Claude {
        return None;
    }
    let (_, when) = error.rsplit_once("resets ")?;
    accounts::claude_reset(when, now, local_zone)
}

fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::State;
    use crate::runs::tests::{neon, settings, waiting_run};

    /// Records a backoff limit on the route's model now, and returns when it runs out.
    fn backoff(settings: &Settings, route: &StoredRoute) -> u64 {
        accounts::record_limit(
            settings,
            &route.account,
            Some(&route.model),
            "credits too low",
            None,
            settings.now(),
        )
        .unwrap()
        .retry_at
    }

    #[test]
    fn when_a_backoff_runs_out_one_run_probes_and_the_rest_are_held() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let neon = neon();
        let ran_out = backoff(&settings, &neon);
        let runs: Vec<(String, RunDir)> = (0..3).map(|_| waiting_run(&settings, &neon)).collect();
        let try_claim = |(run, dir): &(String, RunDir)| claim(&settings, &neon, &neon.model, run, dir).unwrap();

        clock.set(ran_out - 1);
        for run in &runs {
            assert!(
                matches!(try_claim(run), Availability::Limited { .. }),
                "the backoff holds every run"
            );
        }

        clock.set(ran_out);
        let (probe, probe_dir) = &runs[0];
        assert_eq!(try_claim(&runs[0]), Availability::Free);
        assert_eq!(probe_dir.state(), State::Running);
        for run in &runs[1..] {
            match try_claim(run) {
                Availability::Probing { probe: holder, .. } => assert_eq!(&holder, probe),
                other => panic!("the run should be held by the probe: {other:?}"),
            }
            assert_eq!(run.1.state(), State::Waiting);
        }

        // The probe hits the limit again, as the worker records it.
        clock.set(ran_out + 60);
        backoff(&settings, &neon);
        accounts::release_probe(&settings, &neon.account, probe).unwrap();
        for run in &runs[1..] {
            assert!(
                matches!(try_claim(run), Availability::Limited { .. }),
                "the new backoff holds the rest"
            );
        }
    }

    #[test]
    fn a_run_that_finds_the_account_full_doesnt_become_the_probe() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, clock) = settings(dir.path());
        let mut neon = neon();
        neon.max_runs = Some(1);
        clock.set(backoff(&settings, &neon));
        let (_, going) = waiting_run(&settings, &neon);
        fs::remove_file(going.file("waiting")).unwrap();
        let (run, run_dir) = waiting_run(&settings, &neon);

        assert_eq!(
            claim(&settings, &neon, &neon.model, &run, &run_dir),
            Ok(Availability::Full)
        );
        let state = accounts::load(&settings, &neon.account);
        assert_eq!(state.models[&neon.model].probe, None);
    }
}
