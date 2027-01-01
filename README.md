# brigade

A CLI, skill and MCP server for tagging named agents from Claude Code, Codex, Antigravity or your own configured harnesses and having them run in their own CLI on their own model. Ask for "a sol subagent" from Claude Code and you get Sol running in Codex; ask for "a team of three opus subagents" from Codex and you get three Claude Opus runs in Claude Code. It assumes models run best in their native harness. It tracks each account's usage against its limits so you get the most out of your subscriptions, and moves a run to a fallback agent when a limit gets hit. You can add your local inference setup to the brigade too, and the agent scheduling work will use it alongside your cloud subscriptions.

The same roster of agents works from every configured harness. By default it assumes three accounts:

| Account | Agents | Models |
|---|---|---|
| `claude` (Claude Code) | `fable`, `opus`, `sonnet`, `haiku` | Claude Fable, Opus, Sonnet, Haiku |
| `codex` (Codex) | `sol`, `astra`, `terra`, `luna` | `gpt-6.2-sol`, `gpt-6.3-astra`, `gpt-6.1-terra`, `gpt-6-luna` |
| `agy` (Antigravity) | `neon`, `helium`, `carbon` | Gemini Neon, Gemini Helium, Gemini Carbon |

Each has a class, and agents of one class can stand in for each other: deep (`fable`, `astra`, `carbon`), standard (`opus`, `sol`, `neon`), light (`sonnet`, `terra`, `helium`) and fast (`haiku`, `luna`).

You can change these in your own `~/.config/brigade/roster.toml`, e.g. turn off agents your plan doesn't include:

```toml
[[account]]
name = "agy"
disabled_agents = ["carbon"]   # or enabled = false for the whole account
```

## How it works

brigade is three pieces:

- A CLI, `brigade`, that runs a task on a roster agent headless (`claude -p`, `codex exec`, `agy -p`) and prints its final reply, plus a session id to continue it with
- A plugin for each harness, with a subagent per agent and two skills: `brigade` teaches the host agent the roster and how to start each agent, and `orchestrate` how to share work out across all of them
- An MCP server, `brigade mcp`, which the plugin registers. Its tools do what the CLI's commands do, and it tells the host when runs finish and limits change

An agent that already lives in the host stays on the host's own subagents: opus in Claude Code is just the Agent tool with `model: "opus"`. agy's subagents can run on neon's model from a session already on it, or from one on any Gemini model with a personal Google account (agy 1.6.2 or newer); from others, such as a session on a Claude model, neon goes through a forwarder. Every other agent gets a forwarder, a small subagent that hands the task to `brigade run` and returns the reply unchanged.

Runs are read-only unless started with `--write`, or, from a harness, asked to make changes. `--worktree` gives a run its own git worktree on a `brigade/<run id>` branch, so a team of writers doesn't edit the same checkout. [GLOSSARY.md](GLOSSARY.md) defines the terms.

## Install

Install the CLI with mise. It's a prebuilt binary for Linux and for macOS 15 or later, on x86_64 and arm64:

```sh
mise use -g github:sddamico/brigade
```

Or download it from [the releases](https://github.com/sddamico/brigade/releases). After an upgrade, restart the sessions you have open, so they start the new version's MCP server.

The plugin:

```sh
claude plugin marketplace add https://github.com/sddamico/brigade.git
claude plugin install brigade@brigade

codex plugin marketplace add https://github.com/sddamico/brigade.git
codex plugin add brigade@brigade
# Codex plugins can't ship subagents; link them in, and again after each plugin update
ln -sfn ~/.codex/plugins/cache/brigade/brigade/<version>/codex/agents ~/.codex/agents/brigade

# agy installs from a directory: Claude Code's copy, or plugin/ in a clone of this repo
agy plugin install ~/.claude/plugins/cache/brigade/brigade/<version>
```

Each agent needs its harness's CLI installed and logged in. Turn off the accounts and agents you don't have, as above.

## Use

From inside any of the harnesses, ask for an agent by name: "spin up a sol subagent to review this diff", "have opus check the migration", "use a team of three sonnet subagents to research these libraries".

Or tell the agent you're talking to "you have the full brigade available to you", which loads the `orchestrate` skill. It reads `brigade agents`, gives each task the cheapest agent that can do it well, and moves a task to another agent when one hits its usage limit, telling you about the switch.

From a shell:

```sh
brigade agents                                      # every agent, what it's best for, and whether it can take a run now
brigade run sol "why does the login test flake?"
brigade run astra --write --effort high "fix the flaky login test"
brigade run sonnet --write --worktree "add a --json flag to the export command"
brigade run sol --resume <session> "now add a regression test"
brigade run sol --fallback opus "review this diff"  # opus takes over if sol hits its usage limit

id=$(brigade run opus --detach "audit the error handling in src/" | awk '{print $4}')
brigade wait "$id"
brigade cancel "$id"
```

To work in an agent's CLI yourself, open it. It's the harness's own interactive CLI, on the account, model and effort from the roster, and anything after `--` goes to it:

```sh
brigade open sol
brigade open opus --account claude-work --effort high -- --resume <session>
```

Each reply ends with `[brigade]` lines saying which agent ran where, the session to continue, and for a worktree run where its changes were committed. A run that hits a usage limit says when it lifts and exits with 4. The commands take `--json` for scripts and orchestrators.

A run lives only while something waits on it. A detached run that nothing waits on for 90 seconds is cancelled, and stopping a forwarder, or the session it ran in, stops its run.

## Make it yours

Everything below goes in `~/.config/brigade/roster.toml`. An account there replaces the built-in one of the same name, unless it only turns things off (`enabled`, `disabled_agents`). Such an entry needs an account of that name to turn off; for an account defined in the same file, put the two keys in its definition. A name in `disabled_agents` that the account doesn't offer turns nothing off, and an entry that neither defines nor turns off anything leaves the account as it is; brigade warns about both. Turning something off doesn't stop runs already going on it, and `brigade capacity` lists a turned-off account until they end; a waiting run takes its other routes, or is cancelled when the roster turned them all off. [roster.toml](roster.toml) is the built-in roster to copy from. Run `brigade install-agents` after changing it, so each harness gets a subagent for your agents from other harnesses, and for those of its own family that env or args set apart.

### More accounts

An account is one login, and every run on it counts against the same usage limits: a Claude subscription, a ChatGPT plan, a local model server. When more than one account offers an agent, a run takes the first one with room, so a second login is extra capacity:

```toml
# opus and sonnet run here when the built-in claude account's are limited or full
[[account]]
name = "claude-work"
harness = "claude"
agents = ["opus", "sonnet"]
env = { CLAUDE_CONFIG_DIR = "$HOME/.claude-work" }
```

`env` and `args` go to the harness's CLI. `$VAR` and `${VAR}` expand from brigade's environment, and `$$` is a literal `$`. `--account <name>` pins a run to one account.

### Local models

Point a harness at your own Anthropic- or OpenAI-compatible server and it joins the roster like any other account. `max_runs` caps how many runs it takes at once; the rest queue.

```toml
[[account]]
name = "local"
max_runs = 2
models_url = "$MY_MODEL_SERVER/v1/models"

[[account.agent]]
name = "local-claude"
harness = "claude"
model = "$MY_MODEL"
description = "The model on my own server"
best_for = "private work that mustn't leave the machine"
class = "light"            # deep, standard, light or fast; optional
env = { ANTHROPIC_BASE_URL = "$MY_MODEL_SERVER" }
```

An agent takes every effort level its harness does. List the ones its model takes in `efforts` where that's fewer, or set `efforts = []` for a model that takes none.

With `models_url`, `brigade capacity --refresh` asks the server which model is loaded and describes the agent from that model's `[[served_model]]` entry, so switching models needs no roster edit:

```toml
[[served_model]]
id = "example-model-30b"   # as the server's /v1/models reports it
description = "Example Model 30B"
best_for = "private, simple or high-volume work"
```

Codex starts MCP servers with a bare environment, so a roster read from Codex can't see variables like `$MY_MODEL_SERVER`. Write those values into the roster itself.

### Fallbacks

A run switches to its fallback once every account its agent is on is limited:

```toml
[fallbacks]
sol = "opus"
opus = "sol"
```

`--fallback <agent>` picks one for a single run and `--no-fallback` turns it off.

### Your own harness

Any CLI that can run a task headless and print the reply can join through a `[[harness]]` table:

```toml
[[harness]]
name = "muse"
product = "Muse Code"
program = "muse-code"
args = ["exec", "--json", "--model", "{model}"]
read_only_args = ["--read-only"]
write_args = ["--yolo"]
resume_args = ["--resume", "{session}"]

[harness.output]
format = "json"          # or jsonl (an event per line), or text (stdout is the reply)
reply = "/result"        # JSON pointers into the output
session = "/session_id"
error = "/error"
limit_signs = ["usage limit", "RESOURCE_EXHAUSTED"]

[[account]]
name = "muse"
harness = "muse"

[[account.agent]]
name = "muse"
model = "muse-2"
description = "Muse 2"
```

An error containing one of `limit_signs` counts as a usage limit, with the same fallbacks as the built-in harnesses. `efforts` and `effort_args` pass an effort level, and `{prompt}` in an argument puts the task there instead of on stdin. A `[harness.host]` section with an `agents_dir`, `file` and `template` makes that harness a host too: `install-agents` writes forwarders there, so it can call brigade agents as subagents. `file` names each forwarder from `{name}`, the only placeholder it takes.

## Limits

brigade remembers when an account or model hits its usage limit and when it resets, so the next run skips it without spending a call. When an agent's accounts are all limited, a run goes to its fallback, waits with `--wait`, or ends as limited with the reset time. Where a harness gives no reset time, brigade reads the account's quotas from its harness, and a used-up quota covering the model holds runs until it resets; otherwise one run tries again after a backoff.

```sh
brigade capacity                 # every account: free, full, or limited until when
brigade capacity --refresh       # read each account's quotas from its harness first
brigade capacity --clear codex   # forget limits you know are over, like topped-up credits
brigade runs                     # runs and their state
```

Quotas come from Claude Code's `/usage`, `agy usage` and Codex's rate limits, and count every session on the account, not only brigade's.

## Development

The tests need `git`, `curl`, `sh` and `python3` on `PATH`.

```sh
scripts/check-blood             # checks, lints, unit tests, generated-file drift
scripts/blood-suite cli         # brigade's commands against fake harness CLIs
scripts/blood-suite harness     # brigade against the real CLIs
scripts/generate                # rewrite plugin/ after changing roster.toml, the forwarders or a skill's template
```

brigade is written in [Blood](https://github.com/anomalyco/blood), in `blood/`; `mise install` gets the compiler. `src/` and `crates/` are the Rust it was rewritten from, which releases up to 0.23.1 were built from. The two compared on an x86_64 Linux desktop, with 460 past runs on disk. Times and the commands' memory are medians:

| | Rust 0.23.1 | Blood |
|---|---|---|
| Binary | 4.4 MB | 2.8 MB |
| `brigade agents --json` | 27 ms, 22 MB | 4.4 ms, 2.9 MB |
| `brigade capacity --json` | 51 ms, 22 MB | 5.2 ms, 2.9 MB |
| `brigade runs --json` | 23 ms, 22 MB | 13 ms, 5.3 MB |
| Time added to a run | 740 ms | 100 ms |
| MCP server's memory after 1,000 calls | 118 MB | 3.4 MB |

Much of the speedup comes from work the rewrite stopped doing, such as reading every finished run to count the ones still going, and from noticing sooner that a run has ended.

The harness suite needs Claude Code, Codex and agy on `PATH`. The CLIs talk to a mock model server from a temporary home, so the tests take no login and spend no quota. They run daily on GitHub against the newest version of each. `scripts/blood-suite harness --tag signed_in` checks that your own accounts' usage and agy's model list can be read.

`plugin/` is generated and committed, because marketplaces install straight from git. Edit the skills in `skills/<name>/SKILL.template.md`, then run `scripts/generate`.

## License

MIT
