# Glossary

**Roster**: the agents brigade knows, and the accounts that offer them. The built-in roster is `roster.toml` in this repo; the user roster at `~/.config/brigade/roster.toml` (or `$XDG_CONFIG_HOME/brigade/roster.toml`) is laid over it, its catalog entries and accounts replacing built-in ones by name and adding the rest.

**Catalog**: the agents any account can opt into: each one's model id in every harness that has it, the efforts it takes there, and what it's best for.

**Benchmark**: how an agent's model scored on a benchmark source (the Artificial Analysis Intelligence Index by default): its index score, and where known the cost and minutes of one index task and the effort measured at. It's for comparing agents when picking one for a task, and goes stale, so its source names when it was read.

**Benchmark source**: where benchmark figures come from and when they were read, under a key that each benchmark names (`aa` for the built-in Artificial Analysis figures).

**Served model**: the model a server that switches models has loaded, as its `/v1/models` reports it to `capacity --refresh`. When the server lists exactly one model, an account with `models_url` gives each agent it describes, those whose first route is on it, the matching `[[served_model]]` entry's best-for and benchmark, and its description when the entry has one.

**Route**: an agent as one account offers it: the harness, model and account a run on it uses. An agent several accounts offer has a route through each, and a run takes the first route with capacity, in account order. A route the run passed over, limited or full, stays a candidate: the run looks at every route each time, so it takes that one later if it frees up first. `brigade agents` shows each route's state: free, full (its account is running its `max_runs`), limited, probing (a run is trying a limit whose backoff ran out, and the rest wait for it), or unset var (its model, env or args need a variable that isn't set, or its model's variable is blank, so `run` refuses a run that would plan it).

**Agent**: a named intelligence a task can go to, like opus or sol, with a description, what it's best for, a benchmark and optionally a fallback. It comes from a catalog entry, or from an account's own agent, which also says how it runs on that account: its model, harness and optionally an effort and extra environment and CLI arguments. Own agents of one name in several accounts are one agent, described by the first account. The description says what the agent is, not where it runs: each route says that, and a forwarder's description adds every product its routes run in ("Claude Opus in Claude Code or Antigravity" for opus offered by the Claude and agy accounts). With no effort in the roster or on the call, the harness's own default effort applies.

**Harness**: a CLI an agent runs in: one of the built-in harnesses, Claude Code (`claude`), Codex (`codex`) and Antigravity (`agy`), which brigade handles in code, or a custom harness.

**Effort**: a reasoning level a harness accepts. An agent can narrow the harness's levels with `efforts` in the roster, and `efforts = []` says its model takes none. A configured `effort` or a run's `--effort` must be one of the agent's available levels. agy also lists each model once per effort, as `gemini-helium-low`; a run on such an id runs at the effort it names.

**Custom harness**: a harness the user declares in a `[[harness]]` table of their roster: its command line as templates, and where its output keeps the reply, session and errors. Agents run in it like a built-in one. A `[harness.host]` section, with an agents directory and a forwarder template, lets it host brigade agents too.

**Orchestrator**: an agent that splits work and hands the pieces to brigade agents.

**Full brigade**: the user's word to an orchestrator ("you have the full brigade available to you") that it picks the agents itself: the cheapest agent that can do each task well, and another that fits when one hits a usage limit. The plugin's `orchestrate` skill teaches it; its `brigade` skill teaches how to brief, start and follow up an agent once one is picked.

**Host**: the harness the orchestrating agent is working in when it tags an agent in: one of the built-in harnesses, or a custom harness with a host section.

**Native subagent**: the host's ordinary subagent, used for an agent from the host's own family (opus in Claude Code, sol in Codex, neon in agy). brigade ships no definition for these and isn't involved. An agent of your own whose first route has env or args, such as another login or model server, isn't one: a native subagent runs with the session's. A catalog agent stays native in its own host, even where the roster also offers it on another login. agy's subagents run on the session's model, so in agy an agent of its family is native only from a session on that agent's model, at any effort (`gemini-helium-low` is helium's); from another, `forward` runs it through brigade.

**Forwarder**: a subagent definition whose only job is to start a run through the brigade CLI and return the reply. A host gets one for each agent from another harness, and for an agent of the user's own in its family that env or args set apart. Forwarders run on a small model of the host's: sonnet in Claude Code and gpt-6.1-terra in Codex. In agy they run on the session's own model, since agy's small tiers are all Gemini, whose allowance runs out apart from its Claude one. `forward` is the generic forwarder, which takes the agent's name from the request and covers user-roster agents, and in agy its own family from a session on another model. `brigade install-agents` gives each user-roster agent a forwarder of its own by the same rule, in each harness's user-level agents directory.

**Run**: one task handed to one agent through the brigade CLI. Each run has an id (`<agent>-<6 hex digits>`, naming the agent asked for, which stays the id after a fallback; brigade takes nothing else as a run id) and a private directory under `~/.local/state/brigade/runs/` holding the request, the harness's logs (one set per route it tried) and the outcome. Finished runs are deleted after a week.

**Run state**: where a run stands: waiting, running, lost (its worker died without recording an outcome, or whoever started it stopped before it got a worker), or finished as done, failed, limited or cancelled. A run whose recorded outcome can't be read is failed, and says so. A run's `--json` output calls it `status`; `brigade runs` and the `run_finished` event call it `state`.

**Read-only run**: the default. The harness's file-edit tools are removed and the task says not to change files; Codex also sandboxes its shell read-only.

**Write run**: a run started with `--write`, in which the agent may change files.

**Session**: the harness's own conversation id (Claude Code session, Codex thread, agy conversation). Resuming a session continues that conversation.

**Detached run**: a run started with `--detach`, which returns its id at once; `brigade wait` collects the reply. Forwarders use these so a run can outlast the host's limit on one shell call.

**Worker**: the process that runs a run's harness CLI, in a session of its own, with the harness in a process group so cancelling reaches everything the harness started. When a signal kills the harness, the worker stops what it left running; what a harness that exits by itself left running stays.

**Lease**: a run's claim to stay alive, renewed by whoever waits on it. A worker whose lease lapses (90 seconds by default, `BRIGADE_LEASE_SECS`) cancels its run.

**Cancelled run**: a run stopped by `brigade cancel`, by Ctrl-C on a foreground run or by its lease lapsing, or a waiting run whose every route the roster turned off while it waited. Its worker stops the harness and tidies the run's worktree; a cancel that's still waiting on that after 15 seconds says the run is still stopping and leaves the worker to finish.

**Usage limit**: the harness's account running out of usage, such as Claude Code's session or weekly limit, Codex's usage limit or agy's quota. A run that hits one, with no other route or fallback to take it and no `--wait`, ends as limited, with exit code 4, apart from other failures, because retrying it before the limit resets fails the same way.

**Fallback**: the agent a run switches to once every route of its own agent is limited, chosen ahead of time in the user roster's `[fallbacks]` table or with `--fallback` on the call. The fallback gets the same task, in the same directory or worktree, on its own model, and at the effort asked for if it takes it, otherwise its own. While one of the agent's routes is only full, the run waits there for a slot instead. The fallback's routes follow the agent's among the run's candidates, so a run that looks again goes back to an agent's route that freed up. A fallback's own fallback is never followed, and a resumed session never falls back.

**Account**: credentials runs draw on, and so share usage limits and slots with: a Claude subscription, a ChatGPT plan, an agy login, a local model server. It names its harness, the catalog agents it offers and agents of its own, `max_runs`, and environment and arguments for every run on it. The built-in roster's accounts are claude, codex and agy; a user roster turns one off with `enabled = false`, or some of its agents with `disabled_agents`, without restating the rest of it.

**Turned off**: an account (`enabled = false`) or some of its agents (`disabled_agents`) that a roster switches off. No new run takes a turned-off route, and a refusal names the key and the file that turned it off. An agent is turned off when that leaves it no route.

**Quota**: a usage window a set of models on an account share (Claude Code's weekly windows, agy's model groups, Codex's five-hour and weekly limits), as the harness reports it when brigade reads it: on `capacity --refresh`, and after a run hits a limit the harness gave no reset time for. Only the built-in harnesses report quotas; an account on a custom harness has none brigade can read. brigade keeps the harness's name for it and its window when the harness gives one apart from the name (a length in minutes, or the harness's own word such as "weekly"), and shows the two together, as in "codex, 5-hour". It names the models it covers by the model ids runs name them by, where the roster has one, so agy's "Claude Opus 5.5" is `claude-opus-5-5`. A used-up quota holds back every model it covers until it resets.

**Backoff**: how long brigade holds runs on a limit the harness gave no reset time for: 30 minutes at first, doubling each time a run hits the limit after the backoff ran out, up to 8 hours. That run is usually the probe, but one that was already going when the limit hit counts too, since it shows the limit still holds. It ends early when brigade reads the quotas and finds that the one behind the limit has reset since a run last hit it. That quota is the fullest covering the limit in the reading before, as with agy's weekly window, which can stop runs with a sliver left.

**Capacity**: whether an account can take another run now: not while it's limited or a probe is trying its limit, or while it has its `max_runs` running.

**Account availability**: what an account can take now, which `brigade capacity` shows for each of the roster's accounts, in account order, and its `--json` calls the account's `state`: free (a run on at least one of its agents would start), full, limited or probing (a limit on the whole account), every model limited (each agent is held by a limit on its own model), every agent unset var (each agent needs a variable that isn't set or is blank), no agents, or turned off (listed only until the runs still on it end). An agent that needs an unset variable doesn't count towards the others. A limit on a model none of the account's agents use, or a used-up quota that names one, is listed under the account too.

**Limit state**: what brigade remembers about a usage limit: since when, when a run last hit it, the harness's message, and its reset: the time the harness gave, or else a backoff (when it lets one run try again, how long the backoff is, and the probe trying it). Its scope is one model on an account, or the whole account when the limit spans it (Claude Code's five-hour and seven-day windows, and a ChatGPT plan's limit unless Codex names the model it's for). A limit hit on one of agy's effort-suffixed ids is on the model it names, so it holds the model at every effort. A run that gets through clears its model's limit and any on the account, except one a run hit after that run started, which it says nothing about. A run under several limits at once, such as one on its model and one on the account, is held by the one that lifts last, and that is the limit its route shows. A `limit_hit` event likewise names, of the limits on one scope, the one that lifts last. A limit whose backoff ran out still holds every run but its probe while the probe is going.

**Limit in effect**: a limit or used-up quota holding runs back now: its scope, since when, its cause (the harness's message about a limit a run hit, or the name and window of the quota that is used up), and when it lifts. It lifts at the harness's reset time (`until`), when its backoff runs out (`retry_at`), or once the run probing it ends (`probe`). `--json` output shows it as a route's or account's `limit`, under the state `limited`, or `probing` while a run tries it. A run that ends as limited carries its cause and when it lifts, and so does the `limit_hit` event. A run that hit a limit carries the harness's message, and when what holds its model back lifts: a used-up quota brigade read after a hit with no reset time outlasts the backoff. A limit that changes before it lifts (a new reset time or cause, a probe trying it, or a hit after the backoff ran out, which doubles it) is logged in another `limit_hit`.

**Probe**: the one run brigade lets try a limit the harness gave no reset time for, once its backoff runs out. Other runs on the limit wait for it, or end as limited without `--wait`. A probe that gets through clears the limit, and one that's limited again doubles the backoff, unless another run's hit already has. However else its attempt ends, even on a limit on another model or on the account, the next run may try the limit.

**Waiting run**: a run brigade has accepted but holds until one of its routes has capacity: for a slot on a full account, or, when the run asked to `--wait`, for a limit to reset or for the probe trying it to end. `brigade runs` and `brigade capacity` list and count it under the route holding it. A route whose agent or account the roster turns off while the run waits stops being one it can take; a run already running carries on.

**Event**: something an orchestrator may want to act on, kept in brigade's event log: `run_finished` (a run's state), `limit_hit` (an account or model ran out of usage, or its limit changed, and when it lifts) and `limit_lifted`. A run logs `run_finished` as it ends; the MCP server logs the limit events when a client asks it for events, so they say when a server noticed the change. Each has an id one higher than the last, which serves as the cursor for reading what came after it.

**MCP server**: `brigade mcp`, which the plugin registers with each host. It offers brigade's commands as tools, which do what the commands do and return what their `--json` prints, and its events through a blocking `next_event` tool and MCP's Events extension. Runs it starts live as long as it does. A run starts in the `cwd` the call gives, which must be absolute, or else in the host's workspace when the host names exactly one directory as an MCP root; never in the directory the server started in, which is the host's plugin directory.

**Refresh failure**: something `--refresh` couldn't read from an account (its usage, or the models its server lists) or read and couldn't record. The command line prints it to stderr; `--json` and the MCP tools list it under `refresh_failures`, with what the report shows for that account being as it was last read.

**Roster warning**: something in a roster file that loads but does nothing, such as a `disabled_agents` entry naming an agent the account doesn't offer, or an `[[account]]` entry that changes nothing of the account of its name. Every command that reads the roster prints its warnings on stderr, and `brigade agents --json`, `brigade capacity --json` and their MCP tools list them in `roster_warnings`.

**Team**: several runs of one agent at once, one task each.

**Worktree**: a git worktree brigade makes for a run started with `--worktree`, on branch `brigade/<run id>`, so the members of a write team don't edit the same checkout. One the agent left where brigade can't check that branch back out, with commits on a detached HEAD or uncommitted changes in the way, is off-branch: its work is in the worktree but not on the run's branch. A follow-up there is still in that run's worktree: brigade puts it back on the branch if it now can, and otherwise commits the follow-up's changes on the detached HEAD, or leaves them uncommitted when uncommitted changes are what's in the way. A run's branch that was renamed or deleted since is made again at the worktree's HEAD and gets the follow-up's commit; what it was renamed to stays where it is.

**Depth**: how many brigade runs deep a worker is. The host's own session is depth 0 and a run it starts is depth 1; a worker at depth 2 can't start a run.

**Domain**: `crates/domain` (`brigade-domain`), the rules and the types they are about: names, limits and backoff, availability, route choice, which routes a run may take, how a roster resolves, and which events a change calls for. It takes values and returns decisions, with no `std`, no dependencies, no unsafe code, and no stored or printed format.

**Backend**: `crates/backend` (`brigade-backend`), the use cases and everything that touches the machine: state files and their formats, locks, the clock, processes, git, and the harness CLIs. It depends on the domain, reads no command line, and prints nothing.

**Frontend**: the root package `brigade`, which holds the command line, the MCP server, and the plugin's forwarders and text. It depends on the backend and the domain.
