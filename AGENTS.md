# brigade

A Rust CLI (`src/`) plus a plugin for Claude Code, Codex and agy (`plugin/`). The terms are in GLOSSARY.md; keep it current when they change.

## Layout

- `roster.toml`: the built-in roster, embedded into the binary
- `src/roster.rs`: the roster as the glossary has it. `Agent` holds what an agent is whichever account runs it: its description, best-for and benchmark, from the catalog entry or from the first account that defines it as its own, and its fallback, from `[fallbacks]`. `Account` is the credentials, and `Route` an agent on one account: harness, model, efforts, env and args. `Roster::load` works in steps: `merge` lays the user roster over the built-in one, `resolve_catalog` checks the harnesses, benchmark sources and catalog once, `build_routes` makes the accounts, routes and agents, and `set_fallbacks` checks the fallbacks with `check_fallback`, the rule a call's `--fallback` goes through too. `RosterError::Invalid` names the file (`Origin`) and what in it (`Subject`) can't work; `Parse` is for a file that isn't a roster's TOML
- `src/harness.rs`: `Harness`, a built-in harness (`BuiltIn`, with `ALL`) or a custom one, and `Host`, a harness forwarders go into: every built-in one, and a custom one with a host section (`Roster::hosts`). `BuiltIn::host_facts` is how each built-in host takes forwarders: where the plugin keeps them, their format, its shell tool and the forwarder's model. render.rs builds every built-in host's forwarder from it
- `src/invocation.rs` holds every harness quirk: it builds command lines, names the files a harness writes, and reads an attempt's reply, session (on a failure too), usage and, for a usage limit, its scope and reset time
- `src/vars.rs`: `Env`, the snapshot of environment variables `main.rs` takes at startup, and the one rule for expanding `$VAR` in roster templates and naming what needs a variable that isn't set
- `src/settings.rs`: `Settings`, what brigade reads from that snapshot, the Codex sandbox probe and the machine's zone, all taken by `main.rs`, and the clock every time rule reads through `settings.now()`
- `src/access.rs` and `src/effort.rs` define the access modes and effort levels shared by the built-in and custom harnesses
- `src/time.rs`: the `Clock` (`SystemClock`, and `FixedClock` for unit tests), the machine's zone, the next-day rule for clock times, and conversions between epoch seconds and local or UTC times
- `src/plan.rs`: `plan`, from a `RunRequest` to the `NewRun` that `runs::start` starts. It owns the rules for which routes a run may take (`--account`, one route for a chosen model, the routes that take an asked effort, then the fallback's, one hop) and every refusal before a run starts, as `PlanError`. `task` checks the task, which a caller reads only once `plan` has let the run through, so a refusal never waits for stdin. Whatever starts runs calls both; `main.rs` only reads the options, the cwd and the task
- `src/runs.rs` manages run directories, leases, waiting, cancellation and worker startup. `start` makes a planned run, or leaves nothing behind when it can't and says why as a `StartError`. `RunDir` keeps its file names to itself and owns the run's transitions: `take_slot`, `give_up_slot`, `cancel` and `reap_lost`. run.json stores a versioned `RunRecord` with unexpanded env and args in each `StoredRoute`. Brigade drops records from other versions
- `src/run_id.rs`: `RunId`, `<agent name>-<6 hex digits>`, parsed wherever an id comes in from outside, so one never names a directory outside the runs directory
- `src/names.rs`: the rule for agent, account and harness names, which run ids start with
- `src/worker.rs` claims account slots, looking at a run's routes afresh each time (`look_over`: its own agent's, and its fallback's once those are all limited), and supervises harness attempts. It stops what a harness killed by a signal left running. `waiting_for` tells what holds a waiting run back by the same rule, `hold` the same for a run in any state, and `listed_on` the route it's counted and listed under
- `src/run_status.rs`: `RunStatus`, the states a run can be in, as `runs --state`, the views and the event log name them
- `src/kinded.rs`: `Kinded`, an error with a `kind()` a caller can branch on and a message for an MCP host's session. The error types the MCP tools return implement it. `RunOption` names an option of `brigade run` in a message as its reader passes it: `--no-fallback` on the command line, `no_fallback` to the `run` tool
- `src/views.rs`: what `--json` and the MCP tools print about runs (`RunView`, `CancelView`, `RunRow`). `standing` gathers a run as it stands for both to show, and `rows` the runs of a listing. Output goes through these, never through run.json's record, so a route's env and args never reach stdout
- `src/worker_log.rs`: `note`, a timestamped line in worker.log, the worker's stderr
- `src/process.rs` traps signals, stops harness process trees and tracks waiter lineage so orphaned waiters stop renewing leases
- `src/accounts.rs` stores limits, reset times and usage in a versioned state file per account. `update` is how it changes: it locks, loads, runs the change and saves. `clear` alone also replaces a file that can't be read. `AccountState::availability` is the shared rule for whether an account can take a run, held by whichever limit lifts last, and `LimitInEffect` is what a limit or used-up quota holding runs back looks like to everything else. Brigade drops state files from other versions
- `src/usage.rs`: reads an account's quotas from its harness without spending a run: Claude Code's and agy's `/usage`, and the Codex app server's rate limits. `readable` is the one rule for which accounts it can read: those on a built-in harness
- `src/capacity.rs`: what each account and route can take now, for `brigade capacity` and `brigade agents`, with the types `--json` shows a limit and a state through (`LimitView`, `RouteState`, `AccountAvailability`), so the stored limit never reaches stdout. `agents_report` and `capacity_report` are what `--json` and the MCP tools print: the agents or accounts, and what a refresh that was asked for couldn't read, worded for the MCP host the report goes to when there is one. Also `refresh` and `clear`
- `src/events.rs`: the event log (`events.jsonl` in the state directory): runs append `run_finished` as they end; `reconcile` appends `limit_hit` and `limit_lifted` from the accounts' state. `after` is the one rule for reading on from a cursor: a `Page` of events, the cursor to ask again with, and whether any were lost or are left
- `src/mcp.rs`: `brigade mcp`, the MCP server on stdio. Each tool (`Tool`) reads its arguments into a struct that refuses unknown names and wrong types, and makes the library calls its command makes: `plan::plan`, `plan::task` and `runs::start` for `run`, the reports for `agents` and `capacity`. A tool that can't do what it was asked, or can't take its arguments, says so in its result: an `error` with the `kind()` its `Kinded` error gives and a message worded for the host. Only a call that isn't one (an unknown tool, arguments that aren't an object) is a protocol error. The server renews the leases of runs it started, and serves the event log as tools and as the MCP Events extension. It speaks 2026-07-28 (`server/discover`) and the `initialize` handshake before it
- `src/lock.rs` provides file locks and atomic writes for state files
- `src/custom.rs`: custom harnesses as the user roster declares them: command-line templates, the output spec (`OutputSpec`, whose JSON formats require a reply pointer) and the checks on both. `src/invocation/custom.rs` runs one: it fills the templates and reads the output by the spec
- `src/install.rs`: `brigade install-agents`, which writes the forwarders `render::installed_forwarders` gives each host into its user-level agents directory, marked so it only touches its own files
- `src/render.rs`: renders everything under `plugin/` (and `.claude-plugin/marketplace.json`) from the roster and the skill's template, with the package's description, license and repository from Cargo.toml. A host only gets forwarders for agents from other harnesses; its own family stays on its ordinary subagents, unless env or args set an agent apart. `sync_plan` lists the files to write and the stale ones to remove: the generator applies it, and the drift test fails unless it's empty
- `skills/brigade/SKILL.template.md`: the skill as written. render fills its `{{name}}` placeholders with roster facts and constants (the roster table, each host's own and forwarded agents and their models, the wait slice, depth and lease), and a placeholder it doesn't fill or a value the template doesn't use is an error. `plugin/skills/brigade/SKILL.md` is generated from it in full: edit the template, never the generated file
- `tests/fixtures/`: harness stdout and stderr cases shared by the fake CLI and parser tests
- `tests/dst.rs`: a test binary of its own, so it can set `TZ` before anything reads local time

## Open source

brigade is public and meant for anyone's setup. Nothing in the code, plugin text, docs or tests may assume one user's machine: no hostnames or addresses, no names of someone's own agents, local models, environment variables or tools. Whatever a setup needs goes through the roster (accounts, catalog entries, custom harnesses, `models_url`, `[[served_model]]`), and examples use placeholders (`$MY_MODEL_SERVER`, `example-model-30b`). A user's own values live in their own roster file.

## Workflow

- After changing `roster.toml`, `src/render.rs`, the skill's template or the version, run `cargo run --example generate` and commit the result. `cargo test` fails while `plugin/` is stale
- `cargo fmt`, `cargo clippy --all-targets -- -D warnings` and `cargo test` must pass; CI runs them on Linux and macOS
- The CLI tests in `tests/cli.rs` run the binary against `tests/fixtures/fake-cli.sh`. When a harness's flags or output change, update `src/invocation.rs` and the relevant fixture or fake CLI together, and confirm against the real CLI before trusting either

## Releasing

1. Bump `version` in `Cargo.toml`, run `cargo run --example generate`, commit
2. Tag `vX.Y.Z` and push the tag. The marketplaces read the plugin from `main`
3. Wait for CI to pass on the tagged commit
4. Run `scripts/release-binaries` locally. It builds the CLI for Linux and macOS on x86_64 and arm64 with the tools pinned in `rust-toolchain.toml` and `mise.toml` and attaches the archives to the tag's GitHub release, where mise's `github:` backend finds them
