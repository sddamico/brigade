# brigade

brigade in [Blood](https://github.com/anomalyco/blood) (`blood/`), and a plugin for Claude Code, Codex and agy (`plugin/`). The terms are in GLOSSARY.md; keep it current when they change. Releases up to 0.23.1 were built from Rust, which 0.24.0's tag still has.

## Layers

Each layer is a package, `blood/<name>/`, with a namespace of its name. Dependencies point inward, and there are no cycles.

- **Domain (`domain`)**: the rules, and the types they are about. Values in, decisions out: no `caps`, no dependencies and no services, so no I/O, clock or environment
- **Formats (`wire`, `stored`)**: `wire` is JSON and TOML as values that know where in the text they are. `stored` is brigade's files as text to and from the domain's values, with the roster's. Neither touches the machine
- **Services (`port`)**: what a frontend asks the machine for, with the types those services speak in
- **Backend (`backend`)**: the use cases and everything that touches the machine. Its layers, in `live.blood`, do what `port`'s services say. It reads no command line and prints nothing
- **Frontends (`frontend`)**: the command line, the MCP server and the plugin's text. They need `port`'s services and `std.sys.Stdio` alone, and don't depend on `backend`, because a package has to be granted whatever its dependencies can do
- **Programs**: `brigade` wires the layers together, and `plugin` is the plugin's generator
- **Tests from outside**: `cli_suite`, `crash_suite` and `harness_suite` judge the binary, on what `sandbox` shares between them

A package's `caps` keep it from giving itself access to the machine, but a function can still ask its caller for it with `needs`. `scripts/check-blood` refuses a function that asks for more than its layer may have.

What no check holds, so review has to:

- a sentence in the backend or the domain that names one of brigade's flags, commands or tools. A `Show` there stays one sentence for every reader. What a harness or another program is asked, such as Claude Code's `/usage`, is part of what went wrong and reads the same to everyone
- a backend or domain parameter that stands for who is reading. `Reader` is the frontends'
- a run's env and args in something printed: they can hold secrets, and a view leaves them out
- two open compiler bugs that give wrong results: never read and change one value in the arguments of one call (`f(v, g(mut v))`, anomalyco/blood#917), and bind `v[i]` with `let` before an expression whose other side can fail (anomalyco/blood#3996)

## Layout

- `roster.toml`: the built-in roster. Blood can't embed a file, so the program has it as a literal, `blood/stored/built_in_roster.blood`, which `scripts/generate` writes and `scripts/check-blood` compares
- `scripts/generate`: rewrites that and `plugin/`, by running the generator in `blood/plugin`
- `skills/<name>/SKILL.template.md`: the plugin's skills as written: `brigade`, how to brief, start and follow up each agent, and `orchestrate`, how to share work out across the brigade. The generator fills their `{{name}}` placeholders with roster facts, constants, and the output states and report fields from `frontend/views/capacity.blood`. A placeholder nothing fills, or a value the template doesn't use, is an error. Edit the template, never `plugin/skills/<name>/SKILL.md`

### Domain

One namespace, with a file for each subject and its tests beside it in `*_tests.blood`. A type with no sentence for a user has no `Show`, so its insides can't end up in a message.

- `names.blood`, `run_id.blood`: `AgentName`, `AccountName` and `RunId` are made only by parsing, or from parts already parsed, so a run id never names a directory outside the runs directory
- `access.blood`, `effort.blood`, `class.blood`, `run_status.blood`: the fixed sets. Each has a constant with its values in order, `name`, which is where their names are written, and `parse`. The command line's values, the MCP schemas and the stored files come from those
- `harness.blood`: `Harness`, a built-in one (`BuiltIn`) or a custom one, and `Host`, a harness forwarders go into. `ModelId` is the rule for the model an id names, without agy's effort suffix, which is the model an account keeps a route's limits by
- `custom.blood`: custom harnesses as the roster declares them: command-line templates, the output spec, and the checks on both
- `vars.blood`: `Env`, a snapshot of the environment, and the one rule for expanding `$VAR` in roster templates and naming what needs a variable that isn't set
- `roster.blood`: the roster as the glossary has it. `Agent` holds what an agent is whichever account runs it, `Account` is the credentials, and `Route` an agent on one account. `roster_entries.blood` is a file's entries as written, `roster_build.blood` makes a roster from them, and `roster_errors.blood` words what's wrong, naming the key and the file
- `limits.blood`: `AccountState`, what brigade remembers of an account: its limits, their backoffs and probes, its quotas and its usage. `AccountState.availability` is the one rule for whether an account can take a run, and `in_effect` gives every limit in effect, which the events and `capacity` both read
- `routing.blood`: which of a run's routes it takes. `look_over` looks at its own agent's in order, then at its fallback's once those are all limited or turned off. `Holding` is what the run waits for when none is free
- `plan.blood`: which routes a run may take, or the `Refusal` for the first thing wrong with the call's options. `plan_bare` is the same for a run that names only an agent, and `interactive_routes` for `brigade open`
- `capacity.blood`: what each account and agent can take now, as facts with no wording
- `events.blood`: what an orchestrator hears of. `EventLog.page` is the one rule for reading on from a cursor, and `limit_changes` for which limit events a log needs
- `run.blood`, `outcome.blood`, `worktree.blood`: a run, how it ended and its worktree, here because the frontends read what they hold. `Run.follow_up` is the one rule for what continuing a run's session takes. `RunError` has a case for each cause of a failed run that brigade finds itself, and `Said` for the harness's own words

### Formats

- **What can't be read is refused in the same words, at the same place, as in every version of brigade**, since users and scripts know them. They are `serde_json`'s and the `toml` crate's, from when brigade was in Rust: `tests/fixtures/wire/` has texts with what those two said of each. A `Node`'s `Marks` are the places each kind of mistake is said to be at
- `stored/kept_tests.blood` reads and writes back every file in `tests/fixtures/stored/`: run.json, result.json, worktree.json, account states and event logs, one file for each case. run.json's version covers result.json too. Brigade drops files from other versions

### Services

- There's one for each concern: `Runs`, `Accounts`, `Events`, `Installer`, `Clock`, `Caller` (whoever started this process, and its signals), `Worker` for `__mind` and `__exec`, `Opener` for `brigade open`, and `Launcher` for `__launch`. A run is known by its id. `Wording` goes the other way: the frontends provide it, for what a worker's log says
- `Runs`, `Accounts`, `Events` and `Clock` are `shareable`, since the MCP server answers requests at once, and a layer of theirs can only use services that are too. That's why the environment a program is started with comes from `backend.Environment`, a snapshot, and not `std.sys.Env`

### Backend

- `settings.blood`: `Settings`, what brigade reads from its environment, in one place. It has no clock: whatever reads the time needs `std.sys.Clock`, so a test provides a layer of its own
- `time.blood`: local times, asked of the C library through the `Calendar` service, and the next-day rule for clock times. `settle_zone` changes this process's `$TZ` when it names a summer time without its dates (`EST5EDT`), which musl reads as summer all year; what brigade starts gets the user's own
- `lock.blood`: file locks for the state files. Every version of brigade takes the same `flock` on the same files, so an older one can share the state directory
- `accounts.blood`: each account's state file. `update_account` is how it changes: it locks, loads, runs the change and saves. `clear_account` alone also replaces a file that can't be read
- `events.blood`: the event log. Runs append `run_finished` as they end, and `reconcile` the `limit_hit` and `limit_lifted` that the accounts' state calls for. Nothing is appended to a log that can't be read, so an id is never reused
- `plan.blood`: from what a caller asks for to the run `start_run` starts. Every refusal before a run starts is a `PlanError`
- `runs.blood`: run directories, leases, waiting, cancellation and worker startup. `RunDir` owns the run's transitions. `keep_alive` is what whoever holds a run does each time they look: it renews the lease, reaps a run whose worker died and logs its end if the worker didn't. `start_run` leaves nothing behind when it can't start one. Nothing here prints: a `Warning` is what went wrong without stopping it, for the caller to say
- `slots.blood`: `take_slot` claims a run's slot by the domain's rule, under the account's lock, and `waiting_for` tells what holds a waiting run back by the same one. While a run waits, it reads an account's quotas again when a backoff has outlasted the quota behind it, one run at a time
- `minder.blood`: `brigade __mind <run>` is a run's minder. On Linux it starts the worker, `brigade __exec --minder <pid> <run>`, and is then blocked until that exits. Linux gives a process that loses its parent to the worker, or to the minder once the worker is gone, so what a harness started is listed only when it has to be stopped, and there's no `tree.json`. Both hold the worker's lock and are in one process group, and a run's `pid` file has the minder's. macOS has no minder: its worker asks the kernel for the harness's processes (`listed_by_kernel`) every 2 seconds, and writes `tree.json` when they changed
- `process.blood`: process trees, signals and waiter lineage. `Tree` is a process and all it started, in sessions of their own too. `stop` gives a harness time to tidy up, and `run_until` runs a short-lived program. Whatever kills or reaps every child of its process (`kill_started`, `reaped_with_orphans`) is for the minder and its worker alone: a unit test shares its process with others' children, so the CLI and crash suites test it
- `spawn.blood`, `launch.blood`: starting a worker and its harness. `brigade __launch <worker> <fault> <path> <name> <args>` becomes the program at `<path>`, run as `<name>`, after asking Linux to kill it when the process `<worker>` that started it dies, which Blood can't ask for while starting a process. When it can't, it leaves the number of the system's error in the file `<fault>`
- `invocation.blood`: what the harnesses share of building a command line and reading an attempt's reply, session, usage and limits. `invocation_claude.blood`, `invocation_codex.blood` and `invocation_agy.blood` hold each one's quirks, and `invocation_custom.blood` runs a custom one by its templates and output spec
- `usage.blood`: reads an account's quotas from its harness without spending a run, and the models a model server lists
- `worktree.blood`: making a run's git worktree, committing what the agent left, putting it back on the run's branch, and tidying up. An agent can point its `.git` at another repo, so nothing is committed, removed or continued before brigade knows git still works on that worktree. `turn_at` is held around whatever adds or removes a worktree or moves a branch, since git fails on another's half-written files; it waits 10 seconds at most. `without_repo_vars` is the one rule for which of git's variables a run starts without, whatever git hook brigade was started from
- `standing.blood`: where runs stand, for the frontends to show. It owns the order of the reads, since a worker changes its run meanwhile. Frontends take the state, and the exit code, from the `Standing` they print, never from a read of their own
- `capacity.blood`: reads each account's state and counts its runs for the domain's `capacity`. Also the refresh, which records nothing when it's stopped, and clearing limits
- `install.blood`: brings each host's user-level agents directory in line with the forwarders it's given. They carry a mark, so it only touches brigade's own

Waiting and repeating cost CPU for as long as a run goes, so:

- a worker and whoever waits on it look every 50 ms whether the harness or the run has ended (`END_POLL`), and every 500 ms at everything else (`POLL`). What looks over and over does no work twice: `RosterSeen` and `LogSeen` parse a file only when its text has changed, `EndedRuns` remembers the runs with an outcome, and a lease is written once a second at most. Nothing runs `ps` while nothing is wrong
- `clone()` copies everything inside, so nothing made for each run holds the `Settings`, which have the whole environment, and `wire` gives views of what it finds in a document, which can be a harness's whole transcript
- brigade keeps a week of finished runs, so what only asks about the others reads them with `list_unfinished`, not `list_runs`

### Frontends

- `args.blood` reads the command line into a typed command, and `help.blood` is the help, written out: a new option goes in both. `options.blood` reads a call's options for the command line and the MCP tools alike
- `cli.blood` does what was read, and `runs.blood` has the commands over one run. `run_bare` is what takes no settings, so it works when they're broken
- `wording/`: what the frontends say about the errors the rest of brigade returns: a kind a caller can branch on, and a sentence for its `Reader`, the command line or a session in an MCP host
- `views/`: what `--json` and the MCP tools print. A view is a function from the domain's value to a `wire.Node`, which names each key it prints, so renaming a stored or domain field changes no output. `views/capacity.blood` is the one place output states and report fields are described, for the skills and the MCP tool descriptions
- `report.blood` is the text for one run, including the `[brigade]` footer, and `listings.blood` for the rest. They word the domain's values themselves, not the views
- `forwarders.blood`: the text of a forwarder in each host, for the plugin and for `brigade install-agents`
- `mcp/`: `brigade mcp`, the MCP server on stdio. It speaks 2026-07-28 (`server/discover`) and the `initialize` handshake before it. `tools.blood` reads a call before it does anything, and a tool's schema in `tool_schemas.blood` is what says which arguments there are. A tool that can't do what it was asked says so in its result; only a call that isn't one is a protocol error. What a session knows is in services of its own, since its requests are answered at once: `Client`, the other end of stdio, `Host`, what it said of itself, `Held`, the runs the session keeps alive, and `LimitEvents`, when the limits were last looked at. `at_once.blood` is how its requests and its runs' renewals share tasks, so a long session gathers none

### Tests

- Unit tests are beside what they test. **Properties** take a tape, `test "…" (seed: u64, mut t: std.Tape)`, in `*_property_tests.blood`. Plain `blood test` tries a few seeds, `scripts/check-blood` 300 and the nightly job 8,000 new ones, or fewer of the slow ones that make git worktrees (`scripts/blood-properties`). One that reads a file or calls C, as anything that takes a lock or reads a local time does, takes only the seed and makes its tape with `std.tape.fresh(seed)`. A failure is shrunk and prints a token for `blood test --replay`: fix it with a plain test for the bug
- `scripts/blood-suite <cli|crash|harness>` runs a suite, on the checkout as it stands unless `BRIGADE_BINARY` names another binary
- `cli_suite`: the commands and the MCP server against fake harness CLIs (`tests/fixtures/fake-cli.sh`), with a file for each subject. A test of a rule reads the fact from `--json`, not from a `[brigade]` line. `documents_tests.blood` compares what brigade prints, whole, with the transcripts in `tests/fixtures/documents/`, and `varying.blood` is what's left out of the comparison
- `crash_suite`: brigade killed before each thing it does to the world, and judged by the commands a user runs next. `shim.c`, which the script compiles, is preloaded into the binary and does the killing, so brigade has no hook for it; it acts only on a program called `brigade`. The steps come from a trace, so a new write is covered as it's added. The full sweep, which also fails each write, is tagged `slow`. Linux only
- `harness_suite`: brigade against the real Claude Code, Codex and agy, which a mock model server answers. `.github/workflows/harnesses.yml` runs it daily with the newest version of each. The tests that read a real login are tagged `signed_in`
- `scripts/smoke <binary>`: a short check in Python for an Intel Mac, where Blood has no compiler and so no suite. The CLI suite judges the same binary under Rosetta
- A closure given to something that starts tasks can't let a failure through or use a service that isn't `shareable`, `std.sys.Env` and `std.test.Asserts` among them. That's why the harness suite's checks give a `Result` and fail through `sandbox.fail_with`

## Decisions

GLOSSARY.md says how each of these behaves. These are the choices behind them, to keep unless they're reopened on purpose. `docs/scheduling.md` is the original design note for limits and scheduling, kept for its reasoning; it isn't updated.

- **brigade is for agents from other harnesses.** A host's own family stays on its native subagents, so installing the plugin never changes what "an opus subagent" means in Claude Code
- **brigade does the mechanical part, the orchestrator decides.** brigade tracks limits, holds runs and switches to a fallback chosen ahead of time. Which agent fits a task is the orchestrator's call. brigade has no task queue, only runs waiting for capacity
- **The two skills split the same way:** `brigade` is how to run an agent, `orchestrate` is which agent gets what. There was a separate scheduler skill, removed until something needs it
- **Fallback is for usage limits only.** A full route frees up in minutes, so the run waits for it, and any other failure is the caller's to see. That goes for a signed-out login and a model the account can't use too: someone has to fix those, and falling back would hide them while it spent another account's usage
- **Stopping the caller stops the work.** Runs live on a lease that waiters renew, because a host can kill a forwarder without any signal reaching brigade
- **Forwarders need a model that relays faithfully.** Smaller ones (haiku, gpt-6-luna, agy's flash-lite) reworded replies or made them up without starting a run. Check relays before moving a forwarder to a cheaper model
- **Reading usage never spends a run,** and happens only on `--refresh`, after a limit with no reset time, or when the quota behind such a limit resets while a run waits on it. When a reset time can't be read, brigade backs off rather than guessing
- **`brigade open` hands over and is gone.** It's for a person, or a program that manages terminals, to work in an agent's CLI without knowing the route's env and args, which `agents --json` leaves out because they can hold secrets. brigade tracks nothing about it, adds no permission option, and isn't told how it ended
- **`--model` is taken literally.** `$VAR` expands in the roster, not in a call's options
- **The MCP server calls the backend, not the CLI,** so a tool and its command can't drift apart
- **The built-in roster stays small,** and a user turns off what they don't have (`enabled`, `disabled_agents`). A `disabled_agents` name the account doesn't offer only warns, so dropping a built-in agent doesn't break a roster that had turned it off
- **Tests never spend quota.** They use the fake CLIs or, for the real ones, the mock model server. The `signed_in` tests only read usage and model lists

## Open source

brigade is public and meant for anyone's setup. Nothing in the code, plugin text, docs or tests may assume one user's machine: no hostnames or addresses, no names of someone's own agents, local models, environment variables or tools. Whatever a setup needs goes through the roster (accounts, catalog entries, custom harnesses, `models_url`, `[[served_model]]`), and examples use placeholders (`$MY_MODEL_SERVER`, `example-model-30b`). A user's own values live in their own roster file.

## Workflow

- `scripts/check-blood` and `scripts/blood-suite cli` must pass before a push, and `scripts/blood-suite crash` after a change to what brigade writes or starts. CI runs the first on Linux and macOS, and the Blood build the CLI suite on every release platform
- After changing `roster.toml`, the forwarders, the generator (`blood/plugin`), a skill's template or the version, run `scripts/generate` and commit the result. `scripts/check-blood` fails while `plugin/` is stale
- After changing what brigade prints, run `BRIGADE_WRITE_DOCUMENTS=1 scripts/blood-suite cli_suite/documents_tests.blood`, read the diff of `tests/fixtures/documents/` and commit it. A refactor leaves them as they are
- A file in `tests/fixtures/stored/` is what a user already has on disk, so a refactor never changes one. Add a file for a new variant or field, written by brigade's own code. Only a new format version replaces them
- Run a change to `process.blood` in a pid namespace first, since a mistake there can signal any process of yours: `unshare -rpf --mount-proc sh -c 'blood test backend; true'`
- `scripts/check-blood` also makes the program for macOS as far as that goes without a Mac, which refuses a call that only Linux has: the compiler leaves one out only when the `if` right around it tests `std.os.target()`
- After changing a rule a property covers, run it at length: `scripts/blood-properties quick 0:8000`
- `.github/workflows/nightly.yml` runs what's too slow for every push: the properties at length, the full crash sweep, and `scripts/repeat-blood-tests`, which runs the process tests over and over to find flaky ones. Its input is new each night, so a failure may be an old bug. Fix a flaky test's cause rather than rerunning it. A test waits on what it can see (a file the fake CLI writes, a run's `--json`, its lease), never on a few seconds being enough
- When a harness's flags or output change, update its `backend/invocation_*.blood` and the relevant fixture or fake CLI together, and confirm against the real CLI with `scripts/blood-suite harness` before trusting either. A harness behavior brigade relies on belongs in that suite too
- The compiler is pinned, in `blood/workspace.blood` and `mise.toml` together, and `BLOOD_TOOLCHAIN=local blood pkg update` moves `blood/package.lock` to match. Blood breaks things between releases, so moving the pin is a change of its own: read each release's `UPGRADE.md`, and `blood rewrite --to <new> --from <old>` lists what it touches here

## Releasing

1. Bump `VERSION` in `blood/port/settings.blood`, run `scripts/generate`, commit
2. Tag `vX.Y.Z` and push the tag. The marketplaces read the plugin from `main`
3. Wait for CI and the Blood build to pass on the tagged commit
4. Run `scripts/release-binaries` locally. It refuses a commit either hasn't passed. It takes the binaries that `.github/workflows/blood-build.yml` made from that commit and tested, for Linux and macOS 15 on x86_64 and arm64, since only a Mac can build the macOS ones. It attaches their archives to a draft of the tag's GitHub release. `.github/workflows/check-release.yml` then tests what each archive holds on its own platform, with the CLI suite, or `scripts/smoke` on an Intel Mac. The script publishes the release once they pass, where mise's `github:` backend finds the archives
