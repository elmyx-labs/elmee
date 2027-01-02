# Using elmee

Without a prompt, Elmee starts the interactive TUI. With a prompt it performs
one headless run; prompt `-` reads stdin.

```sh
elmee -m MODEL
elmee -m MODEL "fix the failing test"
git diff | elmee -m MODEL --json --cwd /repo -
elmee -m MODEL --watch --json --name watcher
```

With `--watch`, headless mode stays alive after any initial prompt and wakes
whenever an external `elmee notify`, a finished background `exec` run, a live
`exec` `wake_on` match, or a deferred MCP task delivers an event.

## Reasoning depth and request metrics

OpenAI Responses (including the Codex/ChatGPT subscription) and OpenAI-compatible
Chat Completions accept a reasoning-depth override:

```sh
elmee -m codex/gpt-5.6-sol --reasoning-effort high
```

Use `auto` to leave the parameter out and preserve the model's own default.
Without an explicit CLI or environment setting, an interactive run uses the
saved per-model reasoning choice when present; `--reasoning-effort auto`
explicitly overrides that saved choice. Supported levels are `none`, `minimal`,
`low`, `medium`, `high`, `xhigh`, and `max`; an endpoint may reject a level its
selected model does not support.
In the TUI this can be changed between turns with `/reasoning LEVEL`; ACP clients
receive the same choice as the standard `thought_level` session option.

Responses requests report cache-hit tokens, passive rate-limit headers, first
text/tool timing, headers, total duration, attempts and the effective service
tier in headless `model_end.metrics` records. Chat Completions reports
cache-hit tokens (`prompt_tokens_details.cached_tokens`) and passive rate-limit
headers when the endpoint returns them. ACP includes the same observations
(plus `cacheHitPct`) under `_meta.elmee` in usage updates and the completed
turn, and the TUI `/usage` panel displays cumulative cache hit percentage and
remaining quota when reported. Missing observations are omitted. Serialization/auth timings are local durations; the other timings are
elapsed since the request began. Credentials and request content are excluded.

Each conversation has its own routing/cache identity. Stored conversations keep
their identity across resume; paths are hashed before they reach the provider.
Responses may request several independent tools in one response; execution
retains hook authorization, ordering of effects and atomic patch behavior.

## More than one directory

`--add-dir DIR` can be repeated to name additional workspace directories.
ACP clients can supply the same list as `additionalDirectories`. The model is
told their absolute paths, directory instructions arrive when files there are
first touched, images can be attached from them, and rewind
checkpoints cover all configured roots. A checkpoint made with a
different root set is refused before restoring files. These directories do not
create a permission boundary; elmee retains the authority of its host process.

## Sessions, rewind and branches

Sessions persist under `~/.elmee/sessions` by default. Use `--continue` for the
newest session in the current project, `--session PATH` for an explicit file,
or `--no-session` for an ephemeral run.

`/clear` empties the active context but preserves transcript history. Queued
`/next` follow-ups return to the editor for explicit resubmission; they do not
automatically refill the cleared context. An existing draft is preserved too.
An already-running turn is not cancelled by this command. `/clear`,
`/rewind` and `/tree` record the branch they select as a line of the
transcript itself, so reopening without another message keeps that selection
and a session is one file to move or back up.

`/rewind` lists what was asked on the current
branch. Choosing a prompt goes back to just before it — the conversation, the
files as they were before that prompt's turn changed them, or both — and hands
the prompt back for editing. The working tree is recorded before a turn's
first tool, in a store outside the project, so a turn that only answered
recorded nothing and going back to it puts the files back to before the next
turn that wrote: what you changed yourself in between stays. A rewind records
the state it leaves first, so nothing it removes is gone. A one-shot run with
`--no-session` records nothing: it ends with no conversation to rewind. What
was rewound over stays in the session as a branch, and `/tree` lists the branches and continues on the one chosen.
Opening a session, switching branch and going back all redraw the conversation
as it then stands. This is not permanent deletion:
history and mesh peers' copies are separate records.

The ACP `session/delete` operation removes a closed session's transcript and
what is kept beside it (a torn tail, a token ledger). It requires
`session/close` first, and deleting a session that is not there is an error.
Listing errors are reported rather than silently treated as an empty session
directory.

Transcript paths must name regular files directly: file-level symlinks, pipes
and devices are rejected on open/read. This does not prohibit symlinked parent
directories or claim confinement against arbitrary ancestor replacement by
another process.

## PDF documents

PDF work uses the [PDF skill](../.agents/skills/pdf/SKILL.md) and ordinary shell
tools, not a bundled parser or a dedicated MCP server. Poppler supplies
`pdfinfo`, `pdftotext` and `pdftoppm`; Python libraries or OCR are optional
fallbacks for tasks that need them. The skill is discovered automatically
in this checkout. To use it in other projects, copy it from this checkout
into your user skills:

```sh
mkdir -p ~/.agents/skills/pdf
cp .agents/skills/pdf/SKILL.md ~/.agents/skills/pdf/SKILL.md
```

Install Poppler with `brew install poppler` on macOS or
`sudo apt-get install poppler-utils` on Debian/Ubuntu. The agent must ask
before installing dependencies. `view_image` sends rendered PNG, JPEG, GIF
or WebP files (up to 5 MiB each) to the current model; a command's output is
text only. After the model has viewed one image, a command that writes an
image inside the workspace and prints its path (a screenshot, a plot) has that
picture attached to its result, one per command. The skill distinguishes text extraction from visual review and
reports when image inspection is unavailable. Existing PDF MCP declarations
should be removed from your user/project configuration or the editor's server
list.

## Web pages

elmee has no web tools of its own. Reading and searching the web is one
tool's job, and that tool is a browser:
[browser-cmd](https://github.com/elmyx-labs/browser-cmd) installs its skill in
`~/.agents/skills`, where elmee finds it, and the model drives Chrome through
`exec` — reading pages as extracted text, searching, filling forms, and pages
drawn by JavaScript alike. A search API you would rather use comes in as an
MCP server.

## Process commands

```sh
elmee notify --cwd /repo --to reviewer --id build-42 "inspect the latest change"
gh api repos/owner/repo/issues/1 | elmee notify --stdin "triage this issue"
```

Commands started through `exec` inherit `ELMEE_AGENT`, `ELMEE_RUN_ID`, and
`ELMEE_CWD`, so background scripts and hooks can wake the agent directly with
`elmee notify --to "$ELMEE_AGENT" --cwd "$ELMEE_CWD" ...`. For long-running
daemons or watchers that do not exit, `exec`'s `wake_on` parameter watches live
output for `|`-separated case-insensitive substrings and wakes the agent once
on the first matching line without polling.

## TUI

The inline TUI keeps finished output in normal terminal scrollback: it draws
as a document in the main screen, never the alternate one, so the terminal's
own scrolling, searching and selecting keep working. A prompt stands against a
bar in the accent colour and a reply hangs from a dot, so a page of them reads
as a conversation. Replies are Markdown drawn as a terminal can: headings,
lists at any depth, quotes, rules, whole tables with their columns lined up,
highlighted code without its fence lines, links with their address beside
them; lines wrap between
words. A tool call is one row — what was done and how it went — and a run of
them stands together as one block. An edit names its file, a link a terminal
can open, with the lines it added and removed and the first of its diff
beneath; a command that failed shows its exit status and the end of what it
printed; a question shows what was answered.
The status line says what the agent is waiting on — the model, or a tool by
name — and each frame is one synchronized update, so nothing tears. It also
says how full the context is and of what room: `40% of 160k ctx` is 40% of
the 160k tokens kept before older work is summarized. `/usage` names the
model's window and whether its endpoint stated it or elmee is assuming one,
and the `/model` list shows the window of every model that has said.

`Enter` sends, `Shift+Enter`, `Ctrl+J` or `Alt+Enter` adds a line, `Ctrl+R` searches prompt
history (case-insensitively), `Ctrl+G` opens the draft in `$VISUAL`/`$EDITOR`, `Ctrl+Z` undoes
edits, `Ctrl+V` (or `/paste`) saves a PNG image from the clipboard into `.elmee/media/` and
attaches it as `@path`, and `Alt+←/→`, `Alt+Backspace`, `Alt+D`, and `Ctrl+P/N` navigate and edit
by word or history. `Ctrl+O` opens tool output (and folded long reasoning blocks) in a scrollable panel
(`←`/`→` steps across entries, `/` searches with `n`/`N` jumping between matches, `g`/`G` jumps to
top/bottom, `y` copies the panel), running `exec` commands stream their live output tail beneath
the spinner, `/diff` opens the git working-tree diff
in the same colorized panel, and `@` completion ranks project files case-insensitively with
basename-first and fuzzy matching. If no model
is configured when the terminal starts and a `discoverOnStart` provider (such as
LM Studio) answers with models, a startup picker opens before the first prompt. `Ctrl+O`
opens the latest tool output; scroll with `↑/↓` or `PgUp/PgDn` and close with
`Esc` or `Ctrl+O`. `Ctrl+D` quits when the draft is empty.

`Esc` closes a picker, report, search, or question. At the prompt, `Esc`
twice stops the active turn without clearing the draft. `Ctrl+Delete`
clears the entire draft without stopping the turn. `Ctrl+C` twice quits elmee,
whether or not a turn is running. The second press must follow within two seconds without another
key or paste. Stopping a turn ends the command it was waiting on; only a
command that had already outlived its wait carries on as a background run
(`/runs`). Use `/rewind` to return to an earlier prompt. The pickers (`/model`,
`/resume`, `/rewind`, `/tree`) narrow as you type.
The window title names the session by the first thing asked of it, behind a mark
for whether the agent is thinking (`✻`) or ready (`●`); before the first prompt it
reads `elmee — ready`. A turn longer than
`ELMEE_TUI_NOTIFY_SECS` (15 by default, 0 for never) rings the bell and sends
the terminal's notification when it ends; `ELMEE_TUI_TITLE=off` leaves the
title alone. Colours are roles in `~/.elmee/theme.json` or the project's
`.elmee/theme.json`: `accent` (the prompt, selections, whatever is working),
`muted`, `border`, `warning`, `success`, `error`, `keyword`, `agent` and
`user_bg`, the background behind what you said (`"reset"` for none).

When elmee's interactive terminal UI runs in a [Herdr](https://herdr.dev)
Core terminal (`HC_TERMINAL_ID` is set), it sends Herdr Core OSC 7501 reports
for idle, working and waiting-for-input states, then clears the report on exit.
Other terminals are unaffected.

Herdr gets an agent's icon from its local program catalog, not from the state
report. See [Herdr Desktop setup](../README.md#herdr-desktop) to add the
optional sidebar icon.

Type `/` for the live command menu. `Enter` on the start of a name runs the
highlighted command — or completes it and waits, when it takes an argument —
and `Tab` only completes. Reports that only read (`/usage`, `/agents`,
`/runs`, `/help`) answer at once even while a turn is running; a command that
needs the agent says it is busy instead of acting later. Important commands include `/model`,
`/compact`, `/agents`, `/runs`, `/resume`, `/rewind`,
`/tree`, `/mcp` and `/help`. `! command` runs a command
as the human in the current terminal and does not send its output to the model.

## Headless JSONL

`--json` emits a versioned JSONL stream ending in exactly one terminal record:
`result`, `error`, or resumable `paused`. Records include streamed text,
model/tool lifecycle, token use and duration. This is
the stable surface for scripts and orchestrators — a log, not a protocol:
nothing is read back. A one-shot prompt of `/name arguments` expands the prompt
template of that name, as it does in the other frontends.

One-shot runs do not offer `ask_user`, since this frontend cannot read an
answer. TUI and ACP sessions retain interactive questions.

SIGINT exits 130, SIGTERM 143, ordinary failures 1, and resumable provider
quota exhaustion 75. A run stopped by a signal still ends in one terminal
record: an `error` whose `signal` is `SIGINT` or `SIGTERM`, carrying the
tokens, duration and session path of a `result` up to that moment,
so a supervisor that stops a run at its deadline keeps its totals.

## Goals, background agents and project peers

A goal is a loop around elmee, not a mode inside it.
`examples/goal CHECK OBJECTIVE...` runs the objective, then, while `CHECK`
fails, continues the same session with the check's output, for at most
`ELMEE_GOAL_TURNS` passes (25). The check decides when the work is done, not
the agent's own account of it:

```sh
examples/goal 'cargo test --quiet' "make the parser accept trailing commas"
```

The coding host can spawn background agents. Each is a process driven over the
Agent Client Protocol — the same one an editor drives elmee with — so a
subagent is by default another elmee with its own session, and can be any
other program that speaks the protocol on stdio once the project names it:

```json
{ "agents": { "claude": { "command": "claude-code-acp" } } }
```

Declared in `.elmee/agents.json` or `~/.elmee/agents.json`, and named with
`spawn_agent`'s `agent` field, it is delegated to, watched and reported on
exactly like another elmee; a permission it asks for is granted, because
nothing inside elmee asks anyone. Independent Elmee processes in one working
directory can also register names and exchange durable messages through the
local mesh, each under the name it was started with:

```sh
elmee --name implementer
elmee --name reviewer
```

Presence uses process-held file locks and delivery uses atomic inbox files
under `~/.elmee/projects/<project-hash>/mesh-v2`, or an explicit shared
`ELMEE_MESH_ROOT`; no daemon or shared database is required. A project is the
repository: an agent in a worktree, or in a subdirectory, is in the same mesh as
one at the root, which is what an orchestrator that gives every agent its own
worktree needs. Records are written 0600 under 0700 directories: a mesh belongs
to the user who owns it, and any process running as that user is a peer.

A peer's request becomes its own turn, so its answer settles that request and
nothing else; the agent never polls for work. Replies carry the request they
answer, so an answer cannot itself be answered. A turn cancelled before it
answers reports its request as cancelled. An ACP client is told the session's
mailbox in the `session/new` and `session/load` results, under
`_meta.elmee.mesh` (`root`, `name`, `incarnation`); a build without the
`agents` feature holds no mailbox and sends none.

A fresh start does not execute the previous session's pending messages: they
are retained as cancelled. A dispatch interrupted without a saved result is recorded as failed
with an unknown-execution warning, never retried automatically; a result that
was saved is recovered with its original ID.

The `mesh-v2` directory keeps this format apart from older builds that cannot
tell a request from a result; run one build across a project's agents.
