---
name: brigade
description: Tag in a named agent from the brigade roster (fable, opus, sonnet, sol, astra, terra, neon, hydrogen, carbon, or one from the user's own roster), each running in its own CLI (Claude Code, Codex or Antigravity), alone or as a team. Use when the user asks to spin up, ask, tag in or send a named agent ("spin up a sol subagent", "have opus review this", "use a team of sonnet subagents"), asks which agents brigade has, or tells you "you have the full brigade available to you", which leaves choosing the agents to you.
---

# brigade

A brigade agent is a named worker that runs in one harness's CLI on one model. You hand it a task and get back its reply. `brigade agents` prints the whole roster, including agents the user added in `~/.config/brigade/roster.toml`: what each agent is best for, how it scored on a benchmark, and whether it would take a run now.

| Agent | Runs in | Model | What it is |
|---|---|---|---|
| `fable` | Claude Code | `fable` | Claude Fable |
| `opus` | Claude Code | `opus` | Claude Opus |
| `sonnet` | Claude Code | `sonnet` | Claude Sonnet |
| `sol` | Codex | `gpt-6.2-sol` | GPT-6.2 Sol |
| `astra` | Codex | `gpt-6.2-astra` | GPT-6.2 Astra |
| `terra` | Codex | `gpt-6.1-terra` | GPT-6.1 Terra |
| `neon` | Antigravity | `gemini-4-neon` | Gemini 4 Neon |
| `hydrogen` | Antigravity | `gemini-4-hydrogen` | Gemini 4 Hydrogen |
| `carbon` | Antigravity | `gemini-4-carbon` | Gemini 4 Carbon |

## Briefing an agent

The agent knows only what you put in the task. Write it for a colleague who hasn't seen this conversation: the goal, the files and commands that matter, what you've already ruled out, and what you want back.

Write the task for the agent itself, not for the forwarder that carries it: no "via brigade", "ask sol to" or "return the [brigade] lines". The forwarder hands the task over as written and returns the `[brigade]` lines anyway, and an agent asked to run brigade starts a second run of itself.

Runs are read-only unless the task has to change files. Ask for a write run only then. Name a model or effort only when the user did: without one an agent runs on its roster model, at its roster effort, or the harness's default when the roster names none.

## The full brigade

"You have the full brigade available to you", or words like it, means the user leaves choosing agents to you: split the work and give each piece to whichever agent fits, without waiting to be told which.

1. Run `brigade agents --refresh --json` once at the start, and `brigade agents --json` before each later round of runs (or call brigade's MCP tool `agents`, with `refresh` the first time). It prints `agents` and `refresh_failures`: what the refresh couldn't read, so those accounts' quotas are as they were last read. Each agent has a `description` (what it is), `best_for`, a `benchmark` (an intelligence score out of 100, and where known the cost and minutes of one benchmark task) and its `routes`. A route has the `product` it runs in on that account. Its `state` is `free`, `full` (its account is running all the runs it takes, so a run waits for a slot), `limited`, with `limit.until` (or `limit.retry_at` when the reset time isn't known), `probing` (run `limit.probe` is trying a limit whose backoff ran out; treat it as limited until it ends), or `unset_var` (the route needs the variable `var`, which isn't set where brigade runs or leaves its model blank, so brigade refuses a run that would take it; an agent's `free` is false while one of its routes or its fallback's is in that state). `limit.model` names the model the limit is on, and is left out when the limit covers the whole account. A limit has the harness's `message`, or the `quota` that is used up. Its `quotas` say how much of each usage window is used
2. Give each task the cheapest agent that can do it well. Save the highest scorers for work that needs them: hard debugging, design, ambiguous problems. Well-scoped edits, searches, summaries and high-volume work go to cheaper agents, or to agents on the user's own hardware, which spend no account's usage. Between two that fit, pick the one whose quotas have more room
3. Start agents from your own family as your ordinary subagents. Start the rest with brigade's MCP tool `run` when you have it (always give `cwd` as an absolute path), otherwise as the next section says for your harness. `run` returns at once with the run's id and a `cursor`: `next_event` with that cursor waits for runs to finish (and for limits to hit or lift), and `wait` returns a run's reply. A tool that can't do what you asked returns an `error` with a `kind` and a `message`: `invalid_arguments` means the call itself was wrong, so correct it and call again. Start independent tasks in the same turn, and follow the Teams rules for worktrees and team size
4. When a run hits a usage limit, give its task to another free agent that fits it, and tell the user about the switch. Wait for a limited agent only when no other fits
5. Check each reply before building on it, and tell the user which agent did what

## Starting one, by harness

An agent from your own harness's family runs on your ordinary subagents; brigade only adds the agents that live in another CLI, and agents the user defines in their roster with env or args of their own (another login or model server), which `brigade install-agents` gives a subagent of their own. agy's subagents run on the session's model, so in agy that holds only from a session on the agent's model.

### In Claude Code

- fable, opus and sonnet: use the Agent tool as usual, with `model: "fable"` (or `opus`, `sonnet`) and `effort` if one was asked for
- sol, astra, terra, neon, hydrogen and carbon: `Agent(subagent_type: "brigade:<name>")`, a forwarder that runs the agent's own CLI. Put the routing in the prompt in plain words: "this is a write run", "use model `<id>`", "use effort high", "use your own worktree", or "continue session `<id>` in `<dir>`". Don't set `isolation` on a forwarder's Agent call: ask for a worktree in the prompt and brigade makes it
- An agent from the user's roster: its own subagent, `Agent(subagent_type: "<name>")`, once the user has run `brigade install-agents`. Otherwise `brigade:forward`, with `agent: <name>` as the first line of the prompt

### In Codex

- sol, astra and terra: `spawn_agent` with `model: "gpt-6.2-sol"` (or `gpt-6.2-astra`, `gpt-6.1-terra`) and `reasoning_effort` if one was asked for
- fable, opus, sonnet, neon, hydrogen and carbon: `spawn_agent` with `agent_type: "<name>"`, a forwarder role, with routing in the message as above
- An agent from the user's roster: `agent_type: "<name>"` once the user has run `brigade install-agents`, otherwise `agent_type: "forward"`, with `agent: <name>` as the first line of the message
- Collect replies with `wait_agent`
- Codex runs only a few subagents at once (`[agents] max_concurrent_threads_per_session` in config.toml). Team members beyond the free slots can run from the shell with `brigade run --detach` and `brigade wait`
- Run brigade from the shell with `sandbox_permissions: "require_escalated"`: it starts other agents' CLIs, which need the network, and inside Codex's sandbox it refuses to start a run

### In Antigravity

- neon, hydrogen and carbon, and an agent from the user's roster that runs in Antigravity and has no subagent of its own name: `invoke_subagent` with `TypeName: "self"` when the session is on the agent's model, at any effort (`gemini-4-neon-low` is neon's). agy subagents can only pick a tier, not a model id, so `Model: "inherit"` keeps the session's own model. When the session is on another model, use `TypeName: "forward"` with `agent: <name>` (neon, hydrogen or carbon, or the roster agent's name) at the top of the prompt instead
- fable, opus, sonnet, sol, astra and terra: `invoke_subagent` with `TypeName: "<name>"`, a forwarder, with routing in the prompt as above
- Any other agent from the user's roster: `TypeName: "<name>"` once the user has run `brigade install-agents`, which also gives one to an agent in Antigravity whose env or args, on it or its account, set it apart; otherwise `TypeName: "forward"`, with `agent: <name>` at the top of the prompt. When you can't tell, `forward` runs any agent on its own account
- When agy's terminal sandbox is on, run brigade from the shell with `BypassSandbox: true`: it starts other agents' CLIs, which need the network and config outside the sandbox. With the sandbox off, `run_command` has no such parameter. In print mode under strict permissions, agy denies brigade's commands and the forwarder stops without a reply: tell the user brigade can't run under strict permissions in print mode

### From a shell

Any harness can also run brigade directly:

```
brigade run <agent> [--model <id>] [--effort <level>] [--write] [--worktree] [--cwd <dir>] [--resume <session>] <<'BRIGADE_TASK'
<the task>
BRIGADE_TASK
```

That waits for the reply. `--detach` returns a run id at once instead; `brigade wait <run id> --timeout 100` collects it, and says so if the run is still going.

## Teams

A team is several runs of one agent at once, one task each. Split the work into pieces that don't depend on each other, start every member in the same turn, then collect the replies and combine them yourself. Check with the user before starting more than five.

Read-only members can share the checkout. Write members each need their own worktree: `isolation: "worktree"` on Claude Code's Agent tool for Claude's own subagents, `Workspace: "branch"` on agy's `invoke_subagent`, and "use your own worktree" in a forwarder's prompt, which then runs `brigade run --write --worktree`. Codex subagents have no worktree option, so in Codex a write team of sol, astra or terra runs from the shell: `brigade run <agent> --write --worktree --detach` for each member, then `brigade wait` on each run id.

In a worktree member's brief, give paths relative to the repo root, not the checkout's absolute path: brigade tells the agent where its worktree is, and an agent handed the checkout's path may work there instead.

A brigade worktree starts from HEAD on a branch `brigade/<run id>`, and brigade commits the run's changes on that branch when it finishes; the reply's `[brigade]` lines name the commit, branch and worktree. If the agent left its work where brigade can't put it on that branch (commits on a detached HEAD, or uncommitted changes in the way), the reply names the commit and worktree that have it instead. Merge or cherry-pick each branch, then remove it with `git worktree remove <path>` and `git branch -d <branch>`. A worktree has none of the checkout's uncommitted changes or gitignored files (`.env`, `node_modules`, build output), so commit what members need first, and expect them to install dependencies. A failed or cancelled run that changed nothing has its worktree and branch removed for it. A finished run that changed nothing keeps its worktree, so its session can be continued there, until brigade deletes the run after 7 days.

Runs nest at most 2 deep: the agents you start are the first level, and those on the last level can't start any.

## Stopping

Stopping a forwarder stops its run: a run that nobody has waited on for 90 seconds is cancelled, along with everything its harness started. `brigade cancel <run id>` stops one at once.

## When a run fails

Pass the error on as brigade gave it.

A run that ends with `[brigade] <agent> hit a usage limit in <product>` (exit code 4 from the shell) ran out of usage. brigade remembers the limit: the next run on that model, or on the whole account when the limit covers it, ends at once with `<agent> didn't run: ... is still limited`, without spending a call, until the reset time on the `... is limited until ...` line. Don't retry it, and unless the user gave you the full brigade, don't swap in a different agent either: tell the user which agent hit its limit and when it resets, and let them choose what to do. On a team, report what the other members finished.

An agent more than one account offers (opus on two Claude logins, say) has a route through each, and brigade runs it on the first with capacity: a route that's limited or full is passed over without spending a call, and the reply has a line for each route it left behind (`<agent> on the <account> account is limited: ...`, or `<agent> on the <account> account was passed over: the account was running as many runs as it takes`) and says which account ran it (`<agent> ran in <product> on the <account> account`). "Use the <account> account" in the request pins a route (`--account <account>`).

`brigade capacity` shows every account and agent: free, full (at its `max_runs`), limited and until when, or probing, plus how much of Claude's usage window is gone. In `brigade capacity --json` each account, under `accounts`, has a `state`: `free`, `full`, `limited` or `probing` (with the `limit` on the whole account), `every_model_limited`, `every_agent_unset_var` or `no_agents`; `brigade capacity --refresh` (or `brigade agents --refresh`) first reads every account's quotas from its harness, free, counting usage from every session on the account. `--wait` on a run holds it until a route frees up instead of ending as limited; a run whose routes are only full always waits for a slot. `brigade runs` lists runs and their state.

The user can choose a fallback ahead of time: for every run of an agent in the `[fallbacks]` table of their roster (`brigade agents` shows them), or for one request ("fall back to opus if sol hits its limit"), which goes into the forwarder's prompt in those words, or `--fallback <agent>` from the shell. "Don't fall back" turns it off for a request. Once every route of the agent is limited, the run hands the same task to the fallback; while a route is only full, it waits for that slot instead. Its `[brigade]` lines then start with `<agent> on the <account> account is limited: ...`, followed by `<fallback> ran in <product> on the <account> account`. Tell the user about the switch. Its `continue it with` line names the fallback, so follow-ups go to the fallback. A resumed session never falls back, since only its own harness can continue it.

## Following up

A reply that came through brigade ends with `[brigade]` lines: the run, and for a session the `brigade run ... --resume <session> --cwd <dir>` command that continues it. Send the follow-up to the same forwarder (`SendMessage` in Claude Code, `followup_task` in Codex, `send_message` to the forwarder's conversation in agy); it continues the session itself. A new forwarder needs the session and directory in its prompt ("continue session `<id>` in `<dir>`"), or you can run that command yourself. Follow up with your own native subagents the same way.

## Reporting back

A forwarder's reply always includes the `[brigade]` lines. One without them didn't come from brigade: the forwarder answered by itself. Don't use it or pass it on; start the agent again, or run `brigade run` from the shell. That doesn't apply when the user declined the forwarder's command or stopped it: tell the user the agent didn't run, and don't run it yourself.

The user sees only what you relay. Say which agent did what, and pass on findings with their evidence. Don't present an agent's claims as checked unless you checked them.
