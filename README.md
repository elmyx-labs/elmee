<h1 align="center"><img src="assets/elmee-logo.svg" alt="elmee logo" width="250"></h1>

[![CI](https://github.com/elmyx-labs/elmee/actions/workflows/ci.yml/badge.svg)](https://github.com/elmyx-labs/elmee/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/elmyx-labs/elmee)](https://github.com/elmyx-labs/elmee/releases)
[![npm](https://img.shields.io/npm/v/@elmyx-labs/elmee)](https://www.npmjs.com/package/@elmyx-labs/elmee)
[![crates.io](https://img.shields.io/crates/v/elmee)](https://crates.io/crates/elmee)
[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](LICENSE)

**A 3.7 MB native agent engine — use it as your terminal coding agent, or build custom harnesses on top of it in any language.**

elmee is one standalone Rust binary with no runtime to install. Start it with no
arguments and it is a fast, inline terminal coding agent; start it with `--watch`
and it is a reactive headless daemon that sleeps at ~7 MB RAM until an external
event wakes it; start it with `--acp` and it is an embeddable agent *engine*
over the [Agent Client Protocol](https://agentclientprotocol.com) — ready in
six milliseconds, serving any number of sessions from one process, with your own
Python, TypeScript, Go, or Rust code supplying domain tools over the same pipe.

```sh
elmee -m ollama/qwen3-coder                       # interactive terminal agent
elmee -m codex/gpt-5.6-terra "fix the failing test"  # one-shot headless run
elmee --watch --json --role triage                # reactive daemon woken by events
elmee --acp                                       # embeddable engine for IDEs & custom harnesses
```

## Benchmarks

Other coding agents are heavyweight applications. elmee is built to be an
ephemeral, almost invisible part of whatever you are building.

| Measured on one machine, 2026-12-28 | elmee | pi | OpenCode | Codex | Claude Code |
| --- | ---: | ---: | ---: | ---: | ---: |
| On disk | **3.7 MB** | 149 MB + Node | 137 MB | 289 MB | 324 MB |
| Ready to take a prompt, as a server | **6.3 ms** | ≈175 ms | 795 ms | 157 ms | 283 ms |
| A second session in the same process | **1.0 ms** | — | 2.0 ms | 35.8 ms | 144 ms |
| Memory while idle, as a server | **7.2 MB** | 173 MB | 806 MB | 290 MB | 625 MB |
| Overhead of one headless text turn | **13 ms** | 178 ms | 1281 ms | 233 ms | 104 ms |
| Peak memory, headless | **5 MB** | 125 MB | 639 MB | 118 MB | 133 MB |
| A warm turn, as a server | **0.9 ms** | 1.7 ms | 33.8 ms | 28.9 ms | 7.5 ms |
| Overhead of one tool call (headless) | **3.0 ms** | 5.0 ms | 26.3 ms | 22.2 ms | 117 ms |
| 8-tool-call turn, as a server | **34.3 ms** | 36.5 ms | 255 ms | 525 ms | 205 ms |
| First request payload (system + tools) | **7.9 KB** | 5.8 KB | 30.1 KB | 37.3 KB | 48.7 KB |

All five harnesses were measured against the same instant local stub in
interleaved runs (`N = 15` headless, `5 × 20` warm embedded server runs,
`15/15` and `5/5` verified tool completions across all five). The scripts,
method and raw results are in [`benchmarks/harnesses`](benchmarks/harnesses)
(elmee 0.3.6, pi 1.4.0, OpenCode 1.18.29, Codex 0.180.0, Claude Code 2.1.358;
Apple M4 Max).

## Philosophy: compose around the kernel, not inside it

Most extensible agents embed a scripting runtime (Node, Bun, Python, Lua) inside
the agent process so plugins can monkey-patch the loop and UI. That buys quick
in-process hacks at the cost of a 150–800 MB runtime, plugin ordering bugs,
unpredictable prompt-cache invalidation, and lock-in to one host language.

elmee takes the opposite stance — **a small, boring, statically composed
microkernel, extensible from the outside**:

- **A frozen, explainable kernel.** Inside the binary, `core` owns one
  provider-neutral turn loop and nothing else. Native plugins declare typed
  roles (`Service`, `Handler`, `Middleware`) that commute regardless of
  registration order and freeze before anything runs. `elmee --explain-plugins`
  prints the resolved graph with zero side effects.
- **Any language can build a custom harness on top.** Instead of forcing your
  extension code into one embedded runtime, elmee exposes clean process and
  protocol boundaries:
  - *No-code harnesses* via `.elmee/roles/*.md` (custom system prompt, tool &
    skill allowlists, `reasoning`, `max_steps`), `SKILL.md` commands,
    `.elmee/hooks.json` (including `before_compaction` to preserve custom memory
    or domain invariants across compactions), and MCP servers.
  - *Polyglot programmatic harnesses* in ~40 lines of Python, TypeScript, Go, or
    anything that speaks JSON-RPC over stdio: ACP + client-served MCP tools
    (`mcpCapabilities.acp`) let your host process expose native functions directly
    to the model with no separate MCP server or open port.
  - *Native Rust harnesses* by composing `elmee-core` and `plugins/*` in your own
    thin binary.
- **Reactive push, never polling.** Long-running `exec` commands, live `wake_on`
  log-line triggers, external `elmee notify` events, subagents, and deferred
  MCP `2026-07-28` tasks all deliver into one background inbox that wakes an
  idle agent automatically — zero `sleep` loops, zero wasted model turns.
- **Prompt-cache discipline and local-model fit.** The prompt prefix is
  byte-stable on every run, old tool output is pruned before summarizing, and
  every budget — tool outputs, skill listings, `AGENTS.md`, compaction — scales
  to the model's context window. An 8k local model and a 200k frontier model
  run the same harness.
- **No false boundaries.** No daemon to manage, no telemetry, no mandatory
  account. State is plain files under `~/.elmee`; a session is one append-only
  JSONL file you can copy, inspect, branch, and rewind.

Read the full rationale in [docs/philosophy.md](docs/philosophy.md).

## Install

One command downloads the prebuilt binary from GitHub Releases, verifies its
SHA-256 checksum, and installs it to `~/.local/bin` (macOS and Linux, x86_64 and
arm64):

```sh
curl -fsSL https://raw.githubusercontent.com/elmyx-labs/elmee/main/install.sh | sh
```

Or with npm or Cargo:

```sh
npm install -g @elmyx-labs/elmee          # prebuilt platform binary
cargo install --locked elmee              # from crates.io (Rust 1.89+)
```

Or directly from git:

```sh
cargo install --git https://github.com/elmyx-labs/elmee --locked elmee
```

`ELMEE_INSTALL_DIR` changes the installer destination and
`ELMEE_INSTALL_VERSION=v0.3.6` pins a release. Tagged releases also ship
checksummed tarballs for Linux (x86_64 and aarch64, glibc and static musl) and
macOS (Intel and Apple Silicon) with SPDX SBOMs and build provenance
attestations.

elmee runs on Unix. File locks and process groups are what it is built on, and
Windows is not supported.

## Use it

Pick a model — a local or OpenAI-compatible endpoint, or a ChatGPT subscription — or
just run `elmee` with LM Studio running and pick from what it has loaded:

```sh
elmee -m ollama/qwen3-coder:latest
elmee login codex && elmee -m codex/gpt-5.6-terra
```

Without a prompt you get the terminal interface; with one, a single run that
prints the answer and exits; with `--json`, a JSONL stream for scripts; with
`--watch`, a headless listener that stays alive and reacts to external events:

```sh
elmee "explain what this repository does"
git diff | elmee --json --cwd /repo -
elmee --watch --json --name watcher --role triage
elmee notify --cwd /repo --to watcher --id ci-42 "tests failed on main"
```

`elmee --help` is the complete CLI reference. The [user guide](docs/usage.md)
covers sessions, rewinding a conversation and the files with it, the terminal
interface, goals, `--watch` and background agents;
[models and configuration](docs/models.md) covers providers, `models.json` and
local models.

## Build a custom harness on elmee

```python
from elmee import Elmee  # clients/python/elmee.py — one file, stdlib only

def list_incidents(_args):
    return [{"id": "INC-42", "service": "checkout", "status": "degraded"}]

tools = {"list_incidents": ("Return open incidents.", {"type": "object"}, list_incidents)}

with Elmee("-m", "ollama/qwen3-coder", tools=tools) as agent:
    session = agent.session(
        "/path/to/project",
        system_prompt="You are an on-call triage harness. Use host tools first.",
    )
    for update in session.stream("check open incidents"):
        if update["sessionUpdate"] == "agent_message_chunk":
            print(update["content"]["text"], end="")
```

That is the whole harness: start one 3.7 MB process, inject a custom prompt,
serve your own functions as model tools over the same connection, and stream
results. Both [clients/python/elmee.py](clients/python/elmee.py) and
[clients/typescript/elmee.ts](clients/typescript/elmee.ts) are single-file,
zero-dependency SDKs supporting `options()`, `auth_status()`, `steer()`,
`cancel()`, `history()`, `rewind()`, `checkout()`, model/reasoning switching,
and reactive background updates (`agent.events()` / `onUpdate`). See
[`examples/harness.py`](examples/harness.py) for a complete runnable example.

Every message elmee sends is checked in its tests against the published ACP
schema, and every capability it declares is exercised there. The
[embedding guide](docs/embedding.md) documents the full surface;
[genie.el](https://github.com/bes-dev/genie.el) is a complete product built on
it, with not one line of agent loop of its own.

## Integrations

### Herdr Desktop

Run `elmee` without a prompt in a [Herdr Desktop](https://herdr.dev) terminal
pane. The interactive TUI appears in Herdr's agent list and reports whether
it is idle, working, or waiting for your input. Once a session has been asked
something, its terminal title is that first prompt, so Herdr lists the session
by what it is about. No configuration is required for any of this.

To show the elmee icon in the sidebar:

1. Save [`assets/elmee-icon.svg`](assets/elmee-icon.svg) as
   `~/.config/herdr-app/icons/elmee.svg`, creating the `icons` directory if needed.
2. Add the `elmee` entry below to `~/.config/herdr-app/programs.json`. Create
   the file if it does not exist; otherwise merge the entry into the existing
   `programs` object without replacing other entries.

   ```json
   {
     "programs": {
       "elmee": {
         "name": "elmee",
         "icon": "icons/elmee.svg",
         "tint": false,
         "run": ["elmee"]
       }
     }
   }
   ```

`run` puts elmee in Herdr's new-tab menu next to the other agents. Herdr applies
`programs.json` as soon as it is saved; no restart is needed.

Herdr mods that show an agent's last message read it from the terminal screen.
elmee marks the first line of each answer with `● ` at the very start of the
line, and continuation lines are indented without a mark. A mod can take the
last line matching `/^●[ \t]+(\S.*)$/u`. The match must stay anchored to the
line start: the model list draws the same `●` after a space or `▸`. Reasoning
(`✻`), your own prompts (`┃`) and tool calls use other marks, so no further
filtering is needed.

## What is in the box

- **Tools**: atomic `edit_batch` and `apply_patch` (each able to carry its own
  verification command), `exec` with background runs, live `wake_on` log
  triggers and `ELMEE_AGENT`/`ELMEE_CWD` env propagation, and `view_image`. The
  web is a browser's job, reached through its [skill](docs/usage.md#web-pages).
- **[MCP](docs/customization.md#mcp)** (`2026-07-28` down to `2024-11-05`) over
  full-duplex stdio, Streamable HTTP, and client-embedded ACP — including
  deferred async tasks (`io.modelcontextprotocol/tasks`) with push
  `subscriptions/listen` and background fallback into the agent inbox.
- **[Roles & Skills](docs/customization.md)**: `.elmee/roles/*.md` profiles
  (`tools`, `skills`, `prompt: replace`, `reasoning`, `max_steps`), plain
  `SKILL.md` files that double as slash commands, and `AGENTS.md` instructions.
- **[Hooks](docs/customization.md#hooks-and-verification)**: process hooks for
  `before_tool_call`, `after_tool_call`, `before_completion`,
  `before_compaction` (carry custom state verbatim past compaction), and
  `after_session`.
- **Sessions** as single append-only JSONL files, with
  [rewind and branches](docs/usage.md#sessions-rewind-and-branches): go back to
  before any prompt, files included.
- **Compaction in two stages** with optional auxiliary compact-model routing,
  so a long task survives a small window.
- **[Subagents & Project Mesh](docs/usage.md#goals-background-agents-and-project-peers)**:
  separate processes speaking ACP (another elmee or any ACP agent), plus
  `elmee notify` and `--watch` for event-driven external triggers.
- **[Goals](docs/usage.md#goals-background-agents-and-project-peers)** via
  `examples/goal`, a loop around the agent that stops when the project's own
  check passes, not when the agent says it is done.

## What bounds the agent

Nothing inside elmee. There is no permission prompt and no sandbox: a command
the model runs has the authority of the person who started elmee. That is a
decision — a boundary a harness draws around itself is one it can also get
wrong, and the ones that hold are outside the process: an account, a
container, a VM.

What you get instead is undo, and a place to attach a guard. The working tree
is checkpointed before a turn's first tool; a project's `before_tool_call` hook runs
before every tool call and can refuse it without asking anyone.
[SECURITY.md](SECURITY.md) says what this means for deployment — read it before
giving elmee anything you care about.

## How it is built

```text
apps/elmee          the product: which plugins, and how long the process lives
    |
plugins/*           capabilities and adapters, each replaceable
    |
core                the provider-neutral turn loop, and nothing else
```

Dependencies point downward only. A plugin declares typed roles — a service, a
handler, a middleware — into a registry that is resolved once and frozen;
what one plugin needs of another it is handed by the composition root.
`elmee --explain-plugins` prints the resolved graph.

The [architecture handbook](docs/README.md) is the design reference:
[philosophy](docs/philosophy.md), [layers and flows](docs/architecture.md),
the [composition contract](docs/composition.md), [core](docs/core.md), the
[component catalog](docs/components.md), [state and recovery](docs/runtime-and-state.md)
and a guide to [extending it](docs/extending.md).

## Documentation

| | |
| --- | --- |
| [User guide](docs/usage.md) | Running it: sessions, rewind, the terminal interface, JSONL, `--watch`, goals, subagents |
| [Models and configuration](docs/models.md) | Providers, `models.json`, model resolution, local models |
| [Customization](docs/customization.md) | Roles, skills and commands, MCP, hooks and compaction |
| [Embedding & Harness SDK](docs/embedding.md) | The Agent Client Protocol surface, one-file Python/TS SDKs, what is declared |
| [Architecture handbook](docs/README.md) | Why the code is shaped the way it is |
| [SECURITY.md](SECURITY.md) | What bounds a running agent, and how to report a vulnerability |
| [AGENTS.md](AGENTS.md) | Working on elmee itself — for people and for coding agents |

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --all-targets --locked -- --test-threads=1
```

[AGENTS.md](AGENTS.md) is the guide to the codebase: where things go, what must
stay true, and what was decided against. [CONTRIBUTING.md](CONTRIBUTING.md)
says how to send a change.

## License

Apache License 2.0 — see [LICENSE](LICENSE). Contributions are accepted under
the same terms, as its section 5 states.
