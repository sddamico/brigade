---
name: brigade
description: Tag in a named agent from the brigade roster (fable, opus, sonnet, haiku, sol, astra, terra, luna, neon, helium, carbon, or one from the user's own roster), each running in its own CLI (Claude Code, Codex or Antigravity), alone or as a team. Use when the user asks to spin up, ask, tag in or send a named agent ("spin up a sol subagent", "have opus review this", "use a team of sonnet subagents") or asks which agents brigade has. Also how to start, follow up and stop the agents the orchestrate skill picks.
---

# brigade

A brigade agent is a named worker that runs in one harness's CLI on one model. You hand it a task and get back its reply. `brigade agents` prints the whole roster, including agents the user added in `~/.config/brigade/roster.toml`: what each agent is best for, how it scored on a benchmark, and whether it would take a run now.

| Agent | Class | Runs in | Model | What it is |
|---|---|---|---|---|
| `fable` | deep | Claude Code | `fable` | Claude Fable |
| `opus` | standard | Claude Code | `opus` | Claude Opus |
| `sonnet` | light | Claude Code | `sonnet` | Claude Sonnet |
| `haiku` | fast | Claude Code | `haiku` | Claude Haiku |
| `sol` | standard | Codex | `gpt-6.2-sol` | GPT-6.2 Sol |
| `astra` | deep | Codex | `gpt-6.3-astra` | GPT-6.3 Astra |
| `terra` | light | Codex | `gpt-6.1-terra` | GPT-6.1 Terra |
| `luna` | fast | Codex | `gpt-6-luna` | GPT-6 Luna |
| `neon` | standard | Antigravity | `gemini-4-neon` | Gemini Neon |
| `helium` | light | Antigravity | `gemini-helium` | Gemini Helium |
| `carbon` | deep | Antigravity | `gemini-4-carbon` | Gemini Carbon |

## Briefing an agent

The agent knows only what you put in the task. Write it for a colleague who hasn't seen this conversation: the goal, the files and commands that matter, what you've already ruled out, and what you want back.

Write the task for the agent itself, not for the forwarder that carries it: no "via brigade", "ask sol to" or "return the [brigade] lines". The forwarder hands the task over as written and returns the `[brigade]` lines anyway, and an agent asked to run brigade starts a second run of itself.

Runs are read-only unless the task has to change files. Ask for a write run only then. Name a model or effort only when the user did: without one an agent runs on its roster model, at its roster effort, or the harness's default when the roster names none.

## Starting one, by harness

An agent from your own harness's family runs on your ordinary subagents; brigade only adds the agents that live in another CLI, and agents the user defines in their roster with env or args of their own (another login or model server), which `brigade install-agents` gives a subagent of their own. In agy that holds only when the session can give a subagent the agent's model.

### In Claude Code

- fable, opus, sonnet and haiku: use the Agent tool as usual, with `model: "fable"` (or `opus`, `sonnet`, `haiku`) and `effort` if one was asked for
- sol, astra, terra, luna, neon, helium and carbon: `Agent(subagent_type: "brigade:<name>")`, a forwarder that runs the agent's own CLI. Put the routing in the prompt in plain words: "this is a write run", "use model `<id>`", "use effort high", "use your own worktree", or "continue session `<id>` in `<dir>`". Don't set `isolation` on a forwarder's Agent call: ask for a worktree in the prompt and brigade makes it
- An agent from the user's roster: its own subagent, `Agent(subagent_type: "<name>")`, once the user has run `brigade install-agents`. Otherwise `brigade:forward`, with `agent: <name>` as the first line of the prompt

### In Codex

- sol, astra, terra and luna: `spawn_agent` with `model: "gpt-6.2-sol"` (or `gpt-6.3-astra`, `gpt-6.1-terra`, `gpt-6-luna`) and `reasoning_effort` if one was asked for
- fable, opus, sonnet, haiku, neon, helium and carbon: `spawn_agent` with `agent_type: "<name>"`, a forwarder role, with routing in the message as above
- An agent from the user's roster: `agent_type: "<name>"` once the user has run `brigade install-agents`, otherwise `agent_type: "forward"`, with `agent: <name>` as the first line of the message
- Collect replies with `wait_agent`
- Codex runs only a few subagents at once (`[agents] max_concurrent_threads_per_session` in config.toml). Team members beyond the free slots can run from the shell with `brigade run --detach` and `brigade wait`
- Run brigade from the shell with `sandbox_permissions: "require_escalated"`: it starts other agents' CLIs, which need the network, and inside Codex's sandbox it refuses to start a run

### In Antigravity

- neon, helium and carbon, and an agent from the user's roster that runs in Antigravity and has no subagent of its own name: take the first of these that works:
  1. When `invoke_subagent`'s `Model` parameter lists the agent's model: `TypeName: "self"` with that `Model`. It lists models by name and effort (`Gemini Neon (Low)` is neon at low effort) and refuses ids; `agy models` shows the name of each id. Pick the effort that was asked for, otherwise the roster's, otherwise the session's own, or the closest one listed. agy lists them only in a session on a Gemini model with a personal Google account
  2. When the session is on the agent's model, at any effort (`gemini-4-neon-low` is neon's), and no other effort was asked for: `TypeName: "self"` with `Model: "inherit"`
  3. Otherwise `TypeName: "forward"`, with `agent: <name>` (neon, helium or carbon, or the roster agent's name) at the top of the prompt. Don't use the tiers (`flash`, `pro`): they don't say which model runs
- fable, opus, sonnet, haiku, sol, astra, terra and luna: `invoke_subagent` with `TypeName: "<name>"`, a forwarder, with routing in the prompt as above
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

Read-only members can share the checkout. Write members each need their own worktree: `isolation: "worktree"` on Claude Code's Agent tool for Claude's own subagents, `Workspace: "branch"` on agy's `invoke_subagent`, and "use your own worktree" in a forwarder's prompt, which then runs `brigade run --write --worktree`. Codex subagents have no worktree option, so in Codex a write team of sol, astra, terra or luna runs from the shell: `brigade run <agent> --write --worktree --detach` for each member, then `brigade wait` on each run id.

In a worktree member's brief, give paths relative to the repo root, not the checkout's absolute path: brigade tells the agent where its worktree is, and an agent handed the checkout's path may work there instead.

A brigade worktree starts from HEAD on a branch `brigade/<run id>`, and brigade commits the run's changes on that branch when it finishes; the reply's `[brigade]` lines name the commit, branch and worktree. If the agent left its work where brigade can't put it on that branch (commits on a detached HEAD, or uncommitted changes in the way), the reply names the commit and worktree that have it instead. Merge or cherry-pick each branch, then remove it with `git worktree remove <path>` and `git branch -d <branch>`. A worktree has none of the checkout's uncommitted changes or gitignored files (`.env`, `node_modules`, build output), so commit what members need first, and expect them to install dependencies. A failed or cancelled run that changed nothing has its worktree and branch removed for it. A finished run that changed nothing keeps its worktree, so its session can be continued there, until brigade deletes the run after 7 days.

Runs nest at most 2 deep: the agents you start are the first level, and those on the last level can't start any.

## Stopping

Stopping a forwarder stops its run: a run that nobody has waited on for 90 seconds is cancelled, along with everything its harness started. `brigade cancel <run id>` stops one at once.

## When a run fails

Pass the error on as brigade gave it.

A run that ends with `[brigade] <agent> hit a usage limit in <product>` (exit code 4 from the shell) ran out of usage. brigade remembers the limit: the next run on that model, or on the whole account when the limit covers it, ends at once with `<agent> didn't run: ... is still limited`, without spending a call, until the reset time on the `... is limited until ...` line. Don't retry it, and unless the user left choosing agents to you (the orchestrate skill), don't swap in a different agent either: tell the user which agent hit its limit and when it resets, and let them choose what to do. On a team, report what the other members finished.

An agent more than one account offers (opus on two Claude logins, say) has a route through each, and brigade runs it on the first with capacity: a route that's limited or full is passed over without spending a call, and the reply has a line for each route it left behind (`<agent> on the <account> account is limited: ...`, or `<agent> on the <account> account was passed over: the account was running as many runs as it takes`) and says which account ran it (`<agent> ran in <product> on the <account> account`). "Use the <account> account" in the request pins a route (`--account <account>`).

`brigade capacity` shows every account and agent: free, full (at its `max_runs`), limited and until when, or probing, plus how much of Claude's usage window is gone. `brigade capacity --json` prints `accounts`, `refresh_failures` and `roster_warnings`. `refresh_failures` lists what a refresh couldn't read, each with its `account`, `what` (usage or served_models), `kind` and `message`; the rest is then as it was last read. `roster_warnings` lists what in the user's roster loads but does nothing, each with a `kind` and a `message` to pass on to the user. Each account has a `state`: `free` (a run on at least one of its agents would start), `full` (at its `max_runs`), `limited` (held by `limit` on the whole account), `probing` (run `limit.probe` is trying `limit` on the whole account), `every_model_limited` (each agent is held by a limit on its own model), `every_agent_unset_var` (each agent needs a variable that isn't set or is blank), `no_agents` (offers no agents) or `turned_off` (turned off in the roster, listed only until the runs still on it end). `brigade capacity --refresh` (or `brigade agents --refresh`) first reads every account's quotas from its harness, free, counting usage from every session on the account. `--wait` on a run holds it until a route frees up instead of ending as limited; a run whose routes are only full always waits for a slot. `brigade runs` lists runs and their state.

The user can choose a fallback ahead of time: for every run of an agent in the `[fallbacks]` table of their roster (`brigade agents` shows them), or for one request ("fall back to opus if sol hits its limit"), which goes into the forwarder's prompt in those words, or `--fallback <agent>` from the shell. "Don't fall back" turns it off for a request. Once every route of the agent is limited, the run hands the same task to the fallback; while a route is only full, it waits for that slot instead. Its `[brigade]` lines then start with `<agent> on the <account> account is limited: ...`, followed by `<fallback> ran in <product> on the <account> account`. Tell the user about the switch. Its `continue it with` line names the fallback, so follow-ups go to the fallback. A resumed session never falls back, since only its own harness can continue it.

## Following up

A reply that came through brigade ends with `[brigade]` lines: the run, and for a session the `brigade run ... --resume <session> --cwd <dir>` command that continues it. Send the follow-up to the same forwarder (`SendMessage` in Claude Code, `followup_task` in Codex, `send_message` to the forwarder's conversation in agy); it continues the session itself. A new forwarder needs the session and directory in its prompt ("continue session `<id>` in `<dir>`"), or you can run that command yourself. For a run you started with brigade's MCP tool `run`, call it again with everything in the `follow_up` that `wait` returned and the new `task`. Follow up with your own native subagents the same way.

## Reporting back

A forwarder's reply always includes the `[brigade]` lines. One without them didn't come from brigade: the forwarder answered by itself. Don't use it or pass it on; start the agent again, or run `brigade run` from the shell. That doesn't apply when the user declined the forwarder's command or stopped it: tell the user the agent didn't run, and don't run it yourself.

The user sees only what you relay. Say which agent did what, and pass on findings with their evidence. Don't present an agent's claims as checked unless you checked them.
