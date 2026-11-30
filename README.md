# brigade

A Rust CLI and Skills/MCP to unlock tagging named agents from Claude Code, Codex, Antigravity or your own configured harnesses and have them run on their own CLI on their own model. Ask for "a sol subagent" from Claude Code and you get Sol running in Codex; ask for "a team of three opus subagents" from Codex and you get three Claude Opus runs in Claude Code. This project operates under the assumption that models run best under their native harness and helps you track your model usage against limits to maximize subscription usage across accounts with fallbacks for when limits get hit. Easily add your local inference setup to the brigade and have your agent scheduling work utilize it efficiently alongside your cloud subscriptions!

The same roster of agents work from all configured harnesses. By default it assumes two accounts:

| Account | Agents | Models |
|---|---|---|
| `claude` (Claude Code) | `fable`, `opus`, `sonnet` | Claude Fable, Opus, Sonnet |
| `codex` (Codex) | `sol`, `astra`, `terra` | `gpt-6.2-sol`, `gpt-6.2-astra`, `gpt-6.1-terra` |

You can opt into others (e.g. add haiku to claude or add an agy account for neon, hydrogen, carbon, argon agents to your brigade), in your own `~/.config/brigade/roster.toml`.

agy is API-access only right now. Google's [Antigravity FAQ](https://antigravity.google/docs/faq/) says wrapping `agy` inside third-party coding agents or applications isn't supported under consumer plans, and section 6 of the [Antigravity Additional Terms](https://antigravity.google/terms) treats using third-party software to access the service as a breach that may get Antigravity and Gemini CLI accounts suspended.

if you dare to risk it or have a corporate account that isn't bound by the same usage policy:

```toml
[[account]]
name = "agy"
harness = "agy"
agents = ["neon", "hydrogen"]
```

## How it works

brigade is three pieces:

- A CLI, `brigade`, that runs a task on a roster agent headless (`claude -p`, `codex exec`, `agy -p`) and prints its final reply, plus a session id to continue it with
- A plugin for all three harnesses. It has a skill that teaches the host agent the roster and how to start agents, and a subagent definition per agent in each harness's own format
- An MCP server, `brigade mcp`, which the plugin registers with each harness. It offers the CLI's commands as tools, and tells an orchestrator when runs finish and limits change

brigade only stands in for agents that live in another CLI. An agent from the host's own family stays on the host's ordinary subagents: opus in Claude Code is the Agent tool with `model: "opus"`, and sol in Codex is `spawn_agent` with `model: "gpt-6.2-sol"`. An agent of your own that env or args set apart, such as one on another login or model server, can't: an ordinary subagent runs with the session's. That one, and every agent from another harness, gets a forwarder, a subagent that hands the task to `brigade run` and returns the reply unchanged. A forwarder runs on a small model in Claude Code and Codex, and on the session's own model in agy, whose small tiers draw on a separate Gemini allowance. A catalog agent stays native in its own host, even where your roster also offers it on another login.

| Host | Its own agents (no brigade) | Every other agent, through a brigade forwarder |
|---|---|---|
| Claude Code | the ones that run in Claude Code, like opus | `Agent(subagent_type: "brigade:<name>")` |
| Codex | the ones that run in Codex, like sol | `spawn_agent(agent_type: "<name>")` |
| agy | the ones that run in agy, like neon from an agy account in your roster | `invoke_subagent(TypeName: "<name>")` |

agy's own subagents can only pick a model tier, so a native "neon subagent" runs on the session's model; when that isn't neon, the generic `forward` forwarder runs neon exactly.

Runs are read-only unless asked to write. They use the agent's model unless the call picks one, and the effort the call picks, else the agent's `effort` in the roster, else the harness's default. A run with `--worktree` gets its own git worktree on a `brigade/<run id>` branch, which is how a team of writers avoids editing the same checkout. See [GLOSSARY.md](GLOSSARY.md) for the terms.

## Install

The CLI, a prebuilt binary for Linux or macOS on x86_64 or arm64, with mise:

```sh
mise use -g github:sddamico/brigade
```

Or download `brigade-<tag>-<target>.tar.gz` from [the releases](https://github.com/sddamico/brigade/releases) and put `brigade` on your PATH, or build it with cargo:

```sh
cargo install --git https://github.com/sddamico/brigade --tag v<version>
```

The plugin, from this repo's marketplace:

```sh
claude plugin marketplace add https://github.com/sddamico/brigade.git
claude plugin install brigade@brigade

codex plugin marketplace add https://github.com/sddamico/brigade.git
codex plugin add brigade@brigade
```

agy installs plugins from a directory. With Claude Code's copy of the plugin, installed as above:

```sh
agy plugin install ~/.claude/plugins/cache/brigade/brigade/<version>
```

Without Claude Code, from a clone of this repo at the release's tag:

```sh
git clone --depth 1 --branch v<version> https://github.com/sddamico/brigade.git
agy plugin install brigade/plugin
```

Codex plugins can't ship subagent roles, so link the roles from Codex's copy of the plugin into `~/.codex/agents`, which Codex searches recursively. Re-point it after a plugin update:

```sh
ln -sfn ~/.codex/plugins/cache/brigade/brigade/<version>/codex/agents ~/.codex/agents/brigade
```

Each agent needs its harness's CLI installed and logged in.

## Use

From inside any of the three harnesses, ask for an agent by name: "spin up a sol subagent to review this diff", "have opus check the migration", "use a team of three sonnet subagents to research these libraries".

Or leave the choice to the agent you're talking to: tell it "you have the full brigade available to you". It reads `brigade agents`, gives each task the cheapest agent that can do it well, saving the strongest for the hard parts, and moves a task to another agent when one hits its usage limit, telling you about the switch.

From a shell:

```sh
brigade agents
brigade run sol "why does the login test flake?"
brigade run astra --write --effort high <<'EOF'
Fix the flaky login test in tests/auth_test.rs; the race is in the session fixture.
EOF
brigade run sonnet --write --worktree "add a --json flag to the export command"
brigade run sol --model gpt-6.1-sol --effort high "same question, previous Sol"
brigade run sol --resume <session> --cwd <dir> "now add a regression test"
brigade run sol --fallback opus "review this diff"   # opus takes over if sol hits its usage limit

id=$(brigade run opus --detach "audit the error handling in src/" | awk '{print $4}')
brigade wait "$id" --timeout 100
brigade cancel "$id"
```

Each reply ends with `[brigade]` lines. A run that's done names the agent, where it ran and the run's id, and for a session the command that continues it. One that failed, was limited or was cancelled says why, names the harness's session if it started one, and gives the run's logs directory. A run that hits its harness's usage limit says so in a `[brigade] <agent> hit a usage limit` line, with when the limit lifts, and exits with 4 rather than 1.

Every run belongs to whoever waits on it. `brigade wait` and a foreground `brigade run` renew the run's lease while they wait; a run nobody has waited on for 90 seconds is cancelled, along with everything its harness started. So stopping a forwarder subagent, or the session it was in, stops the agent it started. Ctrl-C, SIGTERM or closing the terminal on a foreground run, and `brigade cancel <run id>`, stop one at once. A worker still tidying a run after 15 seconds finishes on its own: `cancel` says the run is still stopping and exits 3, and `brigade wait` then reports how it ended. If brigade's own worker process dies, the next `brigade wait`, or the MCP server that started the run, stops what the harness left running and reports the run as failed. If a signal kills the harness, the worker stops what it left running; a harness that exits by itself leaves what it started in the background, such as a server the task asked for.

A run's directory under `$XDG_STATE_HOME/brigade/runs` (`~/.local/state/brigade/runs`) holds its task and the harness's whole output, readable only by you. Finished runs are deleted after a week; `brigade runs --prune` deletes them all now. A run another brigade version started can't be waited on or cancelled after an upgrade, and is deleted once its worker has exited.

A write run in a worktree commits its changes with the task's first line as the subject. A read-only run never commits, even inside a worktree. An agent that commits on a detached HEAD, or leaves uncommitted changes that stop brigade checking the run's branch back out, leaves the worktree off that branch: brigade leaves it as it is, and the reply names the commit and worktree that have the work. A run that changed nothing keeps its worktree, so its session can be continued there, until the run is deleted.

brigade can't start a run from inside a host's sandbox, since the agent's CLI needs the network and its own config. Its forwarders ask to run outside it: with `BypassSandbox` in agy, and with `sandbox_permissions: "require_escalated"` in Codex, which asks you to approve it unless your approval settings already allow `brigade`. agy in print mode (`agy --print`) under request-review or strict permissions denies those commands without telling the session, so headless agy needs always-proceed for brigade.

## Accounts and routes

The roster is a catalog of agents, and the accounts that offer them. An account is a set of credentials runs draw on and share limits with: a Claude subscription, a ChatGPT plan, an agy login, a local model server. It names its harness, opts into catalog agents, and can define agents of its own. A user roster's accounts replace built-in ones of the same name and add the rest:

```toml
# Opts into agy, at your own risk on a consumer plan (see above). Its Claude
# allowance is separate from its Gemini one, so opus runs there when the
# Claude subscription's opus is limited.
[[account]]
name = "agy"
harness = "agy"
agents = ["neon", "hydrogen", "opus"]

# A second Claude login: opus and sonnet run here when the built-in claude
# account's are limited or full.
[[account]]
name = "claude-work"
harness = "claude"
agents = ["opus", "sonnet"]
env = { CLAUDE_CONFIG_DIR = "$HOME/.claude-work" }

# Claude Code on a model server of your own (any Anthropic-compatible
# endpoint), which serves two runs at once.
[[account]]
name = "local"
max_runs = 2

[[account.agent]]
name = "local-claude"
harness = "claude"
model = "$MY_MODEL"
effort = "medium"   # optional; without it the harness's default applies
description = "The model on my own server"   # what it is; its routes say where it runs
best_for = "private work that mustn't leave the machine"
env = { ANTHROPIC_BASE_URL = "$MY_MODEL_SERVER" }
```

An agent more than one account offers has a route through each. `brigade run opus` takes the first route with capacity, in account order: built-in accounts first, a user account that replaces one keeping its place, then the user's others. A route that's limited or full is passed over without spending a call, but stays a candidate: each time a run looks for a slot it goes through its agent's routes in order, then its fallback's once all of those are limited, so a route it passed over is taken later if it frees up first. A run that hits a limit while running looks again the same way, and waits while any of its routes is full. `--account <account>` pins a route. `env` and `args` go to the harness's CLI, and `$VAR` and `${VAR}` expand from brigade's environment. `$$` is one literal `$`, so `pa$$word` gives `pa$word` and `$$HOME` gives the text `$HOME`. Catalog entries of your own (`[[catalog]]`, as in [roster.toml](roster.toml)) add agents any account can opt into. `brigade agents` shows every agent, what it's best for, how its model scored on a benchmark (by default the Artificial Analysis Intelligence Index score, and the cost and minutes of one of its tasks), and its routes: whether each would take a run now, or is full, limited and until when, probing, or needs a variable that isn't set, and the quotas covering it. `--json` gives the same for an orchestrator, and `--refresh` reads the quotas first. Each `benchmark = { source = "aa", ... }` names one of the roster's `[benchmark_sources]`, so your own figures stay labelled as yours.

An account on a server that switches models, like a local one, names its model list with `models_url`. `brigade capacity --refresh` asks it which model is loaded, and each agent whose first route is on the account takes the best-for and benchmark of that model's `[[served_model]]` entry, and its description when the entry has one, so switching models needs no roster edit. An agent another account describes, such as a catalog agent the account also offers, stays as the roster has it. That takes a server that lists only the model it has loaded: when it lists several, as a router listing every model it can load does, the agents keep their own. A failed read forgets what the server served before. For the `local` account above:

```toml
[benchmark_sources.mine]
name = "My own runs of the index's tasks"
url = "https://example.com/my-evals"
read = "2026-11-27"

# One entry per model the server can load, by the id its /v1/models reports.
[[served_model]]
id = "example-model-30b"
description = "Example Model 30B"
best_for = "private, simple or high-volume work"
benchmark = { source = "mine", intelligence = 30 }

[[account]]
name = "local"
max_runs = 2
models_url = "$MY_MODEL_SERVER/v1/models"

[[account.agent]]
name = "local-claude"
# ...as above
```

## Limits and quotas

brigade remembers when a route hits a usage limit and until when, so the next run on it doesn't spend a call. A limit covers that model alone, since usage can run out for one model and not another (agy's Gemini models and its Claude models draw on separate allowances), except where it covers the account: Claude Code's five-hour and seven-day windows, and a ChatGPT plan's limit unless Codex names the model it's for. A run whose routes are all limited:

- with a fallback, goes straight to the fallback
- with `--wait`, waits until a route frees up, and waits out a limit it hits while running, too
- otherwise ends at once as limited, naming the reset time

The reset time comes from Claude Code's `rate_limit_event`s (it streams them with every run, along with how much of the usage window is gone), from Codex's limit message, or, where the harness gives none, from a backoff: 30 minutes, doubling each time the one run let through to try it (the probe) is limited again. While the probe is going, its route shows as `probing` and holds other runs like a limit. A run that gets through clears its model's limit and any on the account, except one a run hit after it started.

In `--json` output a held route has a `limit`: the harness's `message` about it, or the `quota` that is used up (its `name` and `window`); `since` when; the `model` it's on (left out when it covers the whole account); and one of `until` (the reset time), `retry_at` (when the backoff runs out) or `probe` (the run trying it now). A run that ends as limited has them at the top level, beside its `status`, with the harness's message as `error` and no `since`, plus `ran`, false when brigade knew of the limit and didn't start the harness. The `limit_hit` event has the `account`, the `message` or `quota`, the `model` when the limit is on one, and one of `until`, `retry_at` or `probe`, with no `since`, `error` or `ran`. A route whose model, env or args need a variable that isn't set, or whose model's variable is blank, has the state `unset_var` and names the variable in `var`. `run` refuses a run that would plan such a route, so an agent's `free` is false while one of its routes, or of its fallback's, is in that state. `brigade capacity --json` lists the roster's accounts in the order runs try them and gives each a `state`: `free`, `full`, `limited` or `probing` with the `limit` on the whole account, `every_model_limited`, `every_agent_unset_var`, or `no_agents`. A limit on a model none of the account's agents use, which a run reaches with `--model`, or a used-up quota that names such a model, is in the account's `other_limits`, each with its `state` and `limit`.

`brigade capacity --refresh` (or `brigade agents --refresh`) reads each account's quotas from its harness, without spending a run: Claude Code's `/usage`, agy's `/usage` and the Codex app server's rate limits. A custom harness has no way to report them, so accounts on one are skipped, and so are accounts with no harness of their own, like `local` above, whatever their agents run in. They count every session on the account, not just brigade's, so usage from your other sessions shows. A used-up quota holds back every model it covers until it resets, or until `capacity --clear`. `capacity --clear` is also the way out when brigade can't read an account's state file: commands that need the file fail and name it, and the clear replaces it and says so. In `--json` output a quota has the harness's `name` for it, its `window` when the harness gives one apart from the name (`{"minutes": 300}`, or `{"named": "weekly"}` in the harness's own word; Claude Code's `/usage` doesn't, and names its quotas like `Current week (all models)`), the share `used`, `resets_at`, and the `models` it covers when that isn't all of them, each by the model id runs name it by when the roster has one (agy's "Claude Opus 5.5" is `claude-opus-5-5`). brigade reads them only when asked, and once a quota resets, forgets what it read about it. `brigade agents --json` prints `{"agents": [...], "refresh_failures": [...]}` and `brigade capacity --json` `{"accounts": [...], "refresh_failures": [...]}`. `brigade capacity --clear <account> --json` adds `cleared`: the `account` and the `outcome`, `forgot` with the number of `limits` and used-up `quotas` it forgot and `used_up_window`, or `replaced` with the unreadable state's `file` and `error`; the accounts are as they stand after the clear. A refresh failure names the `account`, `what` wasn't read (`usage` or `served_models`), its `kind` and a `message`; without `--json` the message goes to stderr.

```sh
brigade capacity                 # every account and agent: free, full, limited until when, or probing
brigade capacity --refresh       # read every account's quotas first (a few seconds)
brigade capacity --json
brigade capacity --clear codex   # forget limits and used-up quotas you know are over, like topped-up credits
brigade runs --state waiting     # runs and their state: waiting, running, done, failed, limited, cancelled, lost
brigade run sol --wait "..."     # wait out sol's limit instead of ending as limited
brigade run opus --account claude-work "..."
```

## MCP server

`brigade mcp` serves brigade on stdio, and the plugin registers it with Claude Code, Codex and agy. Its tools are `agents`, `capacity`, `clear_limits`, `run`, `wait`, `cancel`, `runs` and `next_event`, each making the same calls as its command, so they behave as the commands do and return what `--json` prints. A tool that can't do what it was asked returns an `error` with a `kind`, such as `no_such_agent` or `unset_var`, and a `message`. An argument of the wrong type, one the tool doesn't have, or a value it can't read comes back the same way, as `invalid_arguments`, so the model that made the call can put it right. `clear_limits` with an `account` does what `capacity --clear <account> --json` does, and a tool error about an account's state file that brigade can't read names that tool rather than the command. `run` returns at once with the run's id; the server renews the run's lease while it's up, so a run lives as long as the session that started it, and is cancelled once its lease runs out after that: 90 seconds by default, or `BRIGADE_LEASE_SECS`.

brigade keeps an event log in its state directory (`events.jsonl`, pruned after a week): `run_finished` when a run ends, `limit_hit` when an account or model runs out of usage, and `limit_lifted` when it can take runs again. A run logs `run_finished` itself as it ends. The limit events come from the MCP server: each time a client asks it for events (`next_event`, `events/poll`, `events/stream`), at most once a second, it compares the accounts' limits with what the log last said and logs what changed. So a limit event's time is when a server noticed it, which can come after the `run_finished` of the run that hit it, and a limit that came and went while no client was asking leaves no events. A limit that changes before it lifts logs `limit_hit` again: a new reset time or cause, or a probe limited again, which doubles the backoff. A backoff that runs out logs `limit_lifted`, since one run may try it, and `limit_hit` with the `probe` once a probe does. `next_event` waits for the next one after a cursor, which `run` and `next_event` both return, so an orchestrator hears about every run it started without polling. Hosts that speak MCP's Events extension (2026-07-28) can also `events/poll` or `events/stream` them by name.

Codex starts MCP servers with only a few environment variables (`HOME`, `PATH` and the like). The plugin asks it to pass the ones brigade reads (`XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `BRIGADE_DEPTH`, `BRIGADE_LEASE_SECS`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`), but a roster that reads others, like `$MY_MODEL_SERVER`, can't expand them there: write those values into the roster itself. `agents` and `capacity` show a route that needs one as `unset_var`.

## Your own agents

`brigade install-agents` gives each of your agents a subagent of its own in every harness but the one its first route runs in, and in that one too when it's an agent you define whose env or args set it apart, so a host can pick it by name like a built-in one. It writes them to `~/.claude/agents` (or `$CLAUDE_CONFIG_DIR/agents`), `~/.codex/agents` (or `$CODEX_HOME/agents`) and `~/.gemini/config/agents`, and only ever rewrites or removes files it wrote. Run it again after changing the roster or upgrading brigade. Until then, the generic `forward` subagent runs your agents.

A `[fallbacks]` table names the agent a run switches to once every route of its own agent is limited. While one of them is only full, the run waits there for a slot. The fallback gets the same task and reports the switch. Its routes come after the agent's, which stay candidates, so a run that looks again, after a limit or while waiting, goes back to one of its agent's routes that has freed up.

```toml
[fallbacks]
sol = "opus"
astra = "opus"
opus = "sol"
```

`--fallback <agent>` picks one for a single run and `--no-fallback` turns it off.

## Your own harnesses

A CLI brigade doesn't know can join through a `[[harness]]` table in your roster, which says how to start it and where its output keeps the reply. Agents then run in it by name, and with a `[harness.host]` section it can tag in brigade agents too.

```toml
[[harness]]
name = "muse"
product = "Muse Code"               # what replies call it; the name when unset
program = "muse-code"
args = ["exec", "--json", "--model", "{model}"]
efforts = ["low", "medium", "high"]
effort_args = ["--effort", "{effort}"]
read_only_args = ["--read-only"]
write_args = ["--yolo"]
resume_args = ["--resume", "{session}"]

[harness.output]
format = "json"
reply = "/result"
session = "/session_id"
error = "/error"
limit_signs = ["usage limit", "RESOURCE_EXHAUSTED"]

[harness.host]
agents_dir = "~/.muse/agents"
file = "{name}.md"
template = """
---
# {marker}
name: {name}
description: {description}
---

{instructions}
"""

[[account]]
name = "muse"
harness = "muse"

[[account.agent]]
name = "muse"
model = "muse-2"
description = "Muse 2"
```

- **Command line**: `args`, which must use `{model}`, then `effort_args` when the run has an effort (one of `efforts`, from brigade's low to ultra), `read_only_args` or `write_args`, `resume_args` for a resumed run, and the agent's own `args`. `{prompt}` in an argument puts the task there instead of on stdin, and `{cwd}` is the run's directory
- **Read-only**: without `read_only_args`, a read-only run is read-only only because its task says so
- **Output**: `format` is `json` (one object on stdout), `jsonl` (an event per line: the session from the first event that has one, the reply and error from the last) or `text` (stdout is the reply, and a failing exit status a failure). `reply`, `session` and `error` are JSON pointers, which only `json` and `jsonl` take, and they need `reply`
- **Failures and limits**: a non-empty error fails the run. One that contains any of `limit_signs`, or a stderr that does, is a usage limit, which gets the same handling and fallbacks as the built-in harnesses' limits
- **Hosting**: `brigade install-agents` writes a forwarder for every agent from another harness, and for an agent you define in its family that env or args set apart, plus `forward`, into `agents_dir` (`~/` and `$VAR` expand). It names each file from `file` and fills `template` from `{name}`, `{description}` (quoted, so it fits YAML and TOML), `{instructions}` and `{marker}`, the line brigade knows its own files by, which goes in a comment. `shell_tool` names the harness's shell tool in the instructions, `shell` by default. brigade cleans up a host's directory only while its host section is in the roster
- The built-in harnesses' names, claude, codex and agy, are taken

## Development

The tests need `git`, `curl`, `sh` and `python3` on `PATH`.

```sh
cargo test                      # unit tests, CLI tests against fake harness CLIs, generated-file drift
cargo run --example generate    # rewrite plugin/ after changing roster.toml, src/render.rs or the skill's template
```

`plugin/` is generated from `roster.toml` and committed, because marketplaces install straight from git. The skill is generated too: edit `skills/brigade/SKILL.template.md`, whose `{{name}}` placeholders take the roster's agents and models and brigade's wait and lease times and nesting depth, then generate.

## License

MIT
