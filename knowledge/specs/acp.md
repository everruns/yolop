---
type: Product Specification
title: ACP, Agent Client Protocol support
description: Defines the acp, agent client protocol support contract for Yolop.
---

# ACP, Agent Client Protocol support

Status: v1 and v2 Preview agent adapters (stdio transport), served by the
Everruns Framework's `everruns::acp`, which yolop shares with every Framework
agent. Protocol work lands there; yolop supplies its sessions, commands and
settings. Keyed prompts use native durable admission receipts
(`IdempotencyKey`). Local-command receipt retention is bounded per live session; reaching the bound
rejects new keyed commands rather than forgetting earlier keys and rerunning retries.

## Why

Yolop is a terminal agent, but the same agent loop is useful *inside* an
editor. The [Agent Client Protocol](https://agentclientprotocol.com) (ACP) is
the open, editor-neutral protocol, created by Zed, that lets a code editor
(the **client**) drive an external coding agent (the **agent**) over stdio.
Implementing the agent side means yolop drops into Zed (and any other ACP
client) with no bespoke integration: the editor renders the conversation, tool
calls, plans, and diffs in its own UI while yolop does the work.

This is a promotion target for the same runtime that powers the TUI and
`--print` mode, one agent, three front ends (TUI, one-shot, ACP).

## What, scope of the layer

`yolop --acp` turns the process into an ACP agent speaking **newline-delimited
JSON-RPC 2.0** over stdin/stdout (one compact JSON object per line, no embedded
newlines). Tracing still goes to stderr as plain text without terminal color
escapes, so stdout stays a clean protocol channel and clients can retain
diagnostics without rendering ANSI control sequences.

ACP protocol versions: **1** and **2** (integers). The SDK protocol router
reads the first `initialize` and selects the implementation: a request for v2
or newer gets v2, everything else gets v1 unchanged. The tables below describe
v1; [Protocol v2](#protocol-v2) lists what differs.

### Lifecycle

| Method | Direction | Behaviour |
|--------|-----------|-----------|
| `initialize` | client → agent | Negotiates protocol version and advertises agent capabilities. Echoes the client's version when supported, else advertises v1. Detects the editor identity from `client_info.name` (Paseo sends `Paseo`), then `_meta` vendor keys, then `YOLOP_ACP_CLIENT`; stored per connection and rendered as the reserved `editor` context entry (`paseo/dev`, or `unknown`) in every later session. |
| `authenticate` | client → agent | Runs an advertised agent-handled login. Yolop currently advertises browser-based ChatGPT/Codex OAuth and OpenRouter PKCE login; other API-key providers continue to use inherited environment variables or local setup. |
| `session/new` | client → agent | Builds a fresh runtime rooted at the client-supplied `cwd`; returns the everruns session id as the ACP `sessionId`. CLI `--env-context KEY=VALUE` entries apply as session defaults; the detected `editor` entry wins on its reserved key. |
| `session/load` | client → agent | Rehydrates an existing Yolop session for the supplied `sessionId` and `cwd`, replays persisted conversation history as `session/update` notifications, and then returns success. |
| `session/prompt` | client → agent | Runs one turn, or executes a recognised `/command`; streams `session/update`s, and resolves a `stopReason`. |
| `session/cancel` | client → agent | Notification. Abandons the in-flight turn for that session and resolves the prompt with `stopReason: "cancelled"`. |
| `session/set_mode` | client → agent | Sets the approval level (session mode). See below. |
| `session/update` | agent → client | Notification. Streams the turn (see below), including `current_mode_update` when the level changes out of band. |

`loadSession` is advertised as `true`. `session/load` uses the same canonical-history
replay path as CLI `--session`: prior user and assistant messages are streamed
back to the editor before the response, and the loaded runtime then continues
appending to the same session folder.

### Per-session model selection

Yolop uses ACP's standard session configuration mechanism for model selection. `session/new` and `session/load` responses include `configOptions` containing:

- a `model` select option in the standard `model` category;
- a `reasoning_effort` select option in the standard `thought_level` category when the selected model supports reasoning levels.

The `model` option serves the user's model list (see
[`model-list.md`](./model-list.md)), not every model every credentialed provider
advertises: an editor's model menu holds the handful a user switches between.
The picker keeps explicit favorites, saved defaults and the session model
when credentials disappear. T3 can reject a missing ID before forwarding
even `/setup`. Mark disconnected choices as requiring sign-in and acknowledge
their exact `provider:model` value and effort locally. Show **Connect a provider**
or **Choose a model** while waiting for a selection. Opening setup must never
overwrite a retained model with the internal placeholder. No prompt
may start paid work on a different account solely because a credential went
missing. Explicit simulator launches keep their scripted behavior. Print
mode remains fail-fast.

When reopening a session without explicit provider or model flags, restore a
saved model override and its supported effort if the connected menu entry
still matches its dedicated driver and model. Shared OpenAI-compatible
driver identities cannot identify the intended endpoint on their own.
When a saved override has lost its credentials, allow its registered driver
identity without credentials only during resume validation and model sync.
This lets the first load return commands so Paseo can reapply its picker
before sending a prompt. Never replay a failed prompt automatically.

Clients change either option with `session/set_config_option`. Yolop checks the provider name, model syntax and reasoning effort locally,
updates only the live session and returns the complete `configOptions` list.
Paseo can reapply a saved selection before it shows any commands. ACP
startup and picker changes must never query a provider catalog. A gateway
can route a model it omits from discovery. Local commands remain usable
even when inference fails. Explicit search and setup can still use discovery. After authentication, a `/setup` command, or a conversational model tool changes provider connectivity or selection, Yolop also pushes ACP's standard `config_option_update` to every affected open session. A background watcher re-reads `settings.toml` every second, so an edit from another yolop process or by hand pushes fresh `config_option_update`s to each open session whose options changed. Invalid option IDs and unsupported values return ACP `InvalidParams`.
The watcher compares against the options actually sent to the client, so edits
immediately after a new/load response remain visible even before its first poll.
When the process was launched with `--profile`, that profile supplies the
initial model before any live ACP selection.

### Authentication

Both versions advertise `auth.status` and answer `auth/status` immediately
after initialization, even before a session exists. The local settings watcher
emits `auth/status_update` on a changed snapshot. Only built-in provider
labels and active flags are shared. Credentials are never sent or probed.
Configured credentials do not guarantee inference access. A missing credential
leaves session creation, history and local commands available.

Offer terminal login only for v1 `clientCapabilities.auth.terminal: true`
or v2 `capabilities.auth.terminal: {}`. Ordinary terminal execution support
does not imply interactive authentication. The editor appends `login` or
`login codex` to its launch command in a separate terminal. These methods
reject protocol login calls. Exit zero signals success. A new connection
or a new session on the same connection picks up the saved default unless
the launch pins a provider or model.

`initialize.authMethods` advertises `codex_browser` and `openrouter_browser`,
agent-handled methods that open a browser OAuth flow. Codex stores refreshable
ChatGPT credentials in Yolop settings; OpenRouter exchanges the PKCE code for a
user-controlled API key stored as `tokens.openrouter`. `authenticate` rejects
unknown method ids. A successful login refreshes open sessions' model options,
so clients can expose the newly connected provider's models without restarting
the ACP process. Key-based providers can use the terminal picker, local setup
page or environment. Yolop rejects `/setup token` over ACP without echoing or persisting
the supplied value. Plain `/setup` opens the local settings page regardless of
the active provider. Only explicit login commands can start authentication.
`/setup login` uses the advertised method for the active provider when available.
`/setup login <provider>` accepts the provider name (`codex`,
`openrouter`) for its browser method. `/setup login codex --device` runs the
Codex device-code sign-in and posts the verification URL and code into the
chat. It reaches the Codex client route when the default
browser sign-in uses the open-source route ([ChatGPT sign-in](chatgpt-sign-in.md)),
so the "access enforcement rejected" hint names it. It is a slash command, not
an advertised `authenticate` method, because `authenticate` has nowhere to show
a code. Codex authentication failures point to that command instead of generic
support copy, while other API-key failures explain ACP's secure-input boundary
and the environment/restart path. Invalid Codex credentials are cleared before
reauthentication.

### Local setup page (on by default)

In an editor, `/setup` and `/setup ui` post the private loopback link,
attempt a browser launch and return control to the conversation. A background
watcher handles completion. The separate protocol `authenticate` request for
`local_setup_page` waits for the user. With web setup disabled, show the
shell command `yolop setup ui` without starting a provider login.

The setup link ends in 33 random ASCII letters and digits so editor link
detectors include the full token. No usable connection opens onboarding.
Choose ChatGPT, OpenRouter, a key or a local server. Browser and device flows
keep results in memory until the matching form is confirmed. Cancellation,
expiry and a superseding login drop the pending result. A rejected form must
leave credentials, endpoint and selection intact. Saving does not test inference.

Returning users see the default and connected providers. Adding a provider
preserves the default unless explicitly changed. Favorite edits persist
immediately. Catalog search is explicit and provides an Add action per result.
The first provider save notifies clients immediately and returns the browser to
Settings. The CLI keeps serving until Done or timeout. Testing a model is a separate, potentially billable action.
The process remembers the most recent failed provider and model for recovery
guidance without saving raw errors or conversation contents.

`/provider`, `/login`, `/logout` and `/model` are local commands in both
protocol versions. A named logout clears only that provider. Protocol logout clears the
active default provider's stored credential. Environment credentials remain.

With `--simulate`, the server advertises no authentication methods, never
starts setup, and rejects provider and model commands so a rehearsal cannot
change stored credentials through ACP authentication or chat shortcuts.

The local setup page supports clients without terminal login and providers
that need a base URL or custom model. It is on by default.
Turn it off with `yolop --acp --no-acp-setup-page` for one run, or with
`acp_setup_page = false` (through `yolop config set`, see
`knowledge/specs/configuration.md`) for every launch. The setting is what matters
in practice: the editor owns the spawn arguments, so a flag means editing the
client's agent config. The listener binds only when the page is opened or
offered; with the page off, nothing binds a listener and the method is never
advertised.

- `initialize.authMethods` gains `local_setup_page`, "Open the yolop setup
  page". `authenticate` binds a loopback listener, opens the browser at
  `http://127.0.0.1:<port>/setup?t=<token>`, and resolves once the form is
  submitted, so the client's own authenticating state tracks the real flow.
- The form writes provider, API key, base URL, and model into the same settings
  the TUI overlay writes. First setup selects the provider. The credential
  goes over loopback into the settings store, never through the ACP transcript
  or the session log. An invalid submission leaves settings intact. The form says what is missing,
  judged by the same predicate that builds the ACP model list.
- Local setup and OAuth callbacks share the same self-contained browser
  layout and repository logo. Receiving a provider authorization code does
  not establish a saved connection. Return to setup to confirm the save.
- Trust boundary, matching the OAuth callback listeners in `src/auth/`: loopback
  bind only, an unguessable per-page token, a `Host` check so a hostile page
  cannot drive it by DNS rebinding, and teardown on Done or the
  ten-minute deadline.

With no usable provider, a new or resumed session offers setup in chat.
A message sent during setup remains an in-memory draft for the open session.
It bypasses model execution, including v2 native admission. Only the most
recent unsent message is retained. Closing the session discards it.
Saving a provider refreshes the picker and activates the model in sessions
waiting for setup. Existing working selections stay put. The user sends
the draft once with `/send`, or replaces it with a new message. A completed
or failed turn is never queued for resubmission.

The gate is runtime rather than a Cargo feature on purpose. The page adds no
dependencies, so a compile-time gate would buy nothing but would keep it out of
the release binaries, which is exactly the population whose feedback decides
whether it ships on. Remote clients are the standing limit, the same one the
OAuth flows have: if the editor is not on the machine running yolop, the browser
opens in the wrong place, and the environment/restart path remains the answer.

### Prompt content

`promptCapabilities` advertises `image: true` and `embeddedContext: true`
(`audio: false`). Inbound content blocks map to the model input as:

- **Text**: passed through.
- **Image**: forwarded as an image content part.
- **Resource** (embedded context), folded into the model's prompt text: text
  contents are inlined inside a `<resource uri="…">` block; binary contents are
  referenced by URI and MIME type rather than dumped as base64.
- **ResourceLink**: folded in as a one-line `[linked resource: name (uri)]`
  reference so the model knows it was attached.

Resource folding targets the *model* text only; the text used for slash-command
detection and the checkpoint label stays the pure user text, so a resource
attached to a `/command` never derails parsing. Audio is dropped (see
Non-goals).

### MCP servers

The `initialize` response advertises `mcpCapabilities.http: true`; the `stdio`
transport is mandatory for every agent and needs no flag. `sse` is not
advertised, the runtime has no SSE transport.

`session/new` and `session/load` honour the `mcpServers` list: each `http` or
`stdio` entry is translated into the runtime's scoped MCP config and merged over
the file-based `.mcp.json`/global config for that session, so a
client-configured server wins on a name collision (see `knowledge/specs/mcp.md`). Values
pass through literally, the client has already resolved its own placeholders.
An `sse` (or otherwise unsupported) transport is rejected with `InvalidParams`
rather than silently dropped, so a client that ignored the advertised
capabilities gets a clear error instead of a server that quietly went missing.

### Session modes

Yolop surfaces its approval level (`ApprovalMode`: `protective` / `normal` /
`off`, see `src/capabilities/approval.rs`) as ACP session modes, so an editor
can switch it from the same mode picker it uses for other agents, one
vocabulary across every front end instead of an ACP-only taxonomy.

- `session/new` and `session/load` responses carry a `modes` block listing the
  three levels (strictest first) with the current one selected.
- `session/set_mode` maps the mode id back to a level and persists it. It writes
  the selected profile when `--profile` is active and global settings otherwise,
  exactly like `/setup approval`. An unknown mode id is rejected with
  `InvalidParams`.
- When the level changes out of band (the `set_approval_mode` tool, `/setup
  approval`), yolop emits a `current_mode_update` after the turn so the picker
  stays in sync.
- The level is also a `mode`-category config option (`configId: "mode"`),
  settable with `session/set_config_option` and refreshed by
  `config_option_update`. ACP v1 tells clients that understand config options
  to prefer them over `modes`, and v2 removed modes, so this is the one surface
  that works for both.

The level drives only the soft-approval prompt block
(`src/capabilities/approval.rs`). There is no permission gate (see Permissions
below).

### Streaming a turn

While a turn runs, runtime events are translated into `session/update`
notifications. The mapping is a pure, per-turn state machine
(`everruns::acp::host::Translator`) so it is fully unit-testable:

| Runtime event | ACP update |
|---------------|-----------|
| assistant text delta | `agent_message_chunk` (incremental) |
| completed assistant message, when no deltas streamed | `agent_message_chunk` (whole text), covers providers that don't stream; provider-authentication failures use ACP `/setup` recovery copy |
| extended-thinking delta | `agent_thought_chunk` |
| provider-curated reasoning summary | `agent_thought_chunk` (displayable reasoning; segments separated by blank lines) |
| completed assistant commentary with tool calls, when no deltas streamed | `agent_message_chunk` before the tool activity |
| tool started | `tool_call` (`status: in_progress`, `rawInput`, semantic `kind`) |
| tool completed | `tool_call_update` (`status: completed`/`failed`, summary `content`, semantic failures include the full diagnostic as `rawOutput.message`) |
| `write_todos` tool | `plan` (entries with status) instead of a raw tool call |
| session title updated | `session_info_update` with the new title |

Yolop classifies runtime tools into ACP's semantic kinds (for example `read`,
`search`, `fetch`, `edit`, or `execute`). This gives clients a stable tool label
that is distinct from Yolop's narrated title.

`progress_checkpoint` is a `think` activity. Its state outcomes complete normally
with a visible reason instead of appearing as failed shell commands. Actual tool
errors expose the same diagnostic in display content and `rawOutput.message`,
so clients do not have to substitute a generic failure label.

To avoid duplicating streamed text, a completed assistant message is only
emitted as a chunk when no deltas streamed for it during the turn.

When a provider stream stalls or fails to decode its transport body, the ACP
prompt loop submits one fresh continuation against the durable session
transcript after the shared driver's recovery ends. Body failures can occur
after SSE metadata has already passed the driver's safe reconnect boundary.
The continuation retains completed tool results and tells the model not to
repeat settled work. Stalls and body failures share one attempt per client
prompt, so persistent interruptions terminate instead of entering a recovery
loop. Authentication, quota, JSON and SSE parser errors remain terminal.

After `session/new`, yolop sends `available_commands_update` with
capability-sourced slash commands such as `/setup` and user-invocable skill
commands. ACP clients run commands by sending their literal text in
`session/prompt` (for example, `/setup status`). `!<command>` and
`!shell <command>` are accepted shortcuts for `/shell <command>`. System
commands execute through `Session::run_command` and stream a command-shaped
`tool_call` / `tool_call_update` pair with structured `rawInput`, `rawOutput`,
and text `content`; skill commands are forwarded as prompt text so the model
can activate the skill.

ACP v1 command input only standardises an unstructured `input.hint`. yolop also
adds compatible extension metadata under `_meta["yolop.dev/command"]` so richer
clients can render command argument suggestions (for example `/setup ui`,
`/setup status`, or `/setup help`). Standard clients ignore
this metadata and still see the command name, description, and hint. After a
system command runs, yolop re-emits `available_commands_update` so clients can
refresh any state-sensitive command UI.

### Host-specific tool surface

ACP keeps model-facing tools when their native protocol counterpart is an
output or UI projection. `write_session_title` therefore remains available and
drives `session_info_update`; `write_todos` similarly drives `plan`. Filesystem
and shell tools also remain model-facing because ACP does not replace the
runtime's execution path.

Secret-entry tools are different. The connector `connect` tool is omitted in
ACP because its arguments carry credentials through the transcript. Connector
discovery and disconnection remain available. MCP mutations are CLI-only: there are no mutation model
tools, so servers are added, removed, enabled, or disabled with `yolop mcp ...` (files on disk). In the
terminal only, `/mcp ...` via run_command reaches the same path (live session, which reloads by default
and accepts `--no-reload` to defer); ACP has no `/mcp` command, so the agent uses `command: help` to list
the live set instead of assuming it exists.
Secrets belong in environment placeholders such as `${MCP_TOKEN}`; literals at the CLI are the operator's
explicit choice. Browser OAuth remains available through `yolop mcp login` and, in the terminal only, `/mcp login`.

Checkpoint commands and `manage_checkpoint` expose workspace restore only.
V2 clients that negotiate session rewind can separately request conversation
restore at an announced cursor.

### Editor presentation and history

Both versions expose `session/list` with the same workspace filter and saved
session order. Tool calls keep their narrated title and carry their machine
name. File locations use absolute workspace paths. Search matches and web
sources are bounded. Shell exit codes stay separate from the output preview.
V1 compares pre-tool and post-tool text for up to 32 paths per edit, omitting
symlinks, files over 1 MiB, binary files and unchanged files. The old and new
text budget is 2 MiB per call. Loading history never compares against today's
files. V2 retains its patch format.

The context gauge uses the latest non-auxiliary generation's input including
cache reads and writes, or a reported post-compaction size. Unknown model
limits suppress the gauge. The session-local `progress` selector suppresses
minute reminders for running tools in quiet mode. Clients that negotiate
notices, compaction, Markdown plans or subagents receive their native updates.
V2 supports these by default. `/editor-plan` displays supplied Markdown under
the design plan ID. It leaves the task checklist alone. Editor instructions
suggest Mermaid, comparison tables, verification summaries and ordinary chat
questions where forms are unavailable. An explicit system prompt override
wins. Paseo coordination uses the host's existing configured MCP tools.

Direct delegated tasks with child session links announce the child before
streaming its retained history. Clients can cancel active children through the
parent's task registry. Child updates never create a promptable root session.
Clients without subagent support keep the existing tool and wake messages.

The SDK's experimental `session/fork` seeds a fresh session from an open,
idle conversation through the native history API. It copies user and assistant
text and images up to the requested cursor or current end. The native limit is
4096 messages and 4 MiB. Tool execution, credentials, approval state, request
receipts and running tasks are not cloned. Files stay in the requested workspace.
V2 emits cursors before checkpointed inputs. V1 emits them on negotiated
history replay where the client has the native user message IDs.
V2 `session/rewind` requires a negotiated, previously announced cursor, stops
foreground work, and uses conversation-only restore. Older active tasks
block restore. Later tasks are cancelled before restore. The client receives
`session_rewound` before the response.

### Stop reasons

`session/prompt` resolves with:

- `end_turn`, the tracked user ask reached achieved, blocked, failed,
  waiting-on-background, or the bounded continuation budget. In-progress turns
  are continued and streamed before the original prompt resolves. Recoverable
  failure text is streamed as an `agent_message_chunk`.
- `cancelled`, a `session/cancel` arrived, or the turn task was dropped.

The runtime does not expose token-limit or refusal outcomes distinctly, so
`max_tokens`, `max_turn_requests`, and `refusal` are not currently produced.

### Permissions

Yolop never sends `session/request_permission`. Approval is soft only, as in
the TUI: the level shapes the `<soft_approval>` prompt block, the agent asks
in conversation when it should, and grants are recorded with
`record_approval` (see [approval](./approval.md)). Decision (owner,
2026-12-15): Yolop is "anti-approve", so the earlier hard gate built on the
upstream `tool_approval` capability is removed. A non-blocking pre-tool
observer remains so v2 can snapshot the files an edit touches and report a
diff.

## Protocol v2

ACP v2 is in Preview. It is what Zed's Delta requires of external agents, and the
reason yolop speaks it before it is stable. It lives in the Framework
(`acp-v2` feature) as a translation layer over the v1 session core:
the same runtime, turn loop, approvals, and slash commands, with v2 handlers
mapping requests onto the shared helpers and a `Link` translating each v1
`session/update` the core emits. A second turn loop would drift.

| Area | v2 behaviour |
|------|-------------|
| `initialize` | Returns `protocolVersion: 2`, `info`, and `capabilities.session` (prompt `image` and `embeddedContext`; MCP `stdio` and `http`; `delete`; `systemPrompt` with `override`). Auth methods carry `methodId` and `type: "agent"`. The client's `info.name` feeds editor detection. |
| `auth/login`, `auth/logout` | Login runs the same browser flows as v1 `authenticate`. Like v1 `logout`, logout clears the active default credential and preserves other providers. |
| `session/new` | Returns the session id, `configOptions` (model, reasoning effort, `mode`) and `availableCommands`. No `modes`. An optional `systemPrompt` (text only) is appended to yolop's prompt as "Client instructions", or replaces it in `override` mode; profile instructions, tools, approvals and workspace context stay either way. |
| `session/list` | Saved sessions with a recorded absolute workspace, newest first, filtered by `cwd` when given. No paging. |
| `session/resume` | Rehydrates like v1 `session/load`. `replayFrom: {type: "start"}` replays history first; any other cursor is `-32602`. Replay ends with `replay_complete`, followed by a current-state `state_update` before the response, which carries `configOptions` and `availableCommands`. `systemPrompt` applies as on `session/new`; yolop does not store it, so a client resends it. |
| `session/close` | Cancels running work, waits for its final updates, then forgets the session. Later requests for it get `-32002`. |
| `session/delete` | Closes the session if it is active, then removes its saved directory, so it leaves `session/list` and cannot be resumed. An unknown id is `-32002`. |
| `session/prompt` | Validates and holds busy-session input in receive order. Answers `{messageId}` only after native admission commits, without waiting for completion. The user echo and replay share that native ID. `idempotencyKey` uses Everruns' session-scoped first-insertion receipt; concurrent held retries share one insertion. Local commands retain live-only receipts on the connection. An error response means nothing was inserted. |
| `session/cancel` | Cancels foreground work, which ends in `idle` with `stopReason: cancelled` before another turn. Held prompts and their retries receive `-32800`. Listed background work continues; close stops it too. |
| `session/set_config_option` | `{configId, type: "id", value}` for `model`, `reasoning_effort`, and `mode`; returns every option. |

Session state is reported with `state_update`: `running` when foreground work
starts (a client prompt or a background wake turn), `requires_action` while a
form elicitation waits on the person, and `idle` with the
stop reason and the foreground work's token `usage` before the next held prompt
is inserted. Failed work ends with `stopReason: error` and a JSON-RPC error object. Background wake turns therefore show up in the client as work the
agent started on its own, which v1 could not express.

State updates list announced running children as subagents and other background
work in `background` as tool calls with id `task_<id>`: each is
announced with a `tool_call_update` (name `background_task`) when first
listed, and settled with its status and summary when it ends. A task that ends
while the session is idle triggers a fresh `idle` with the shorter list.

Update translation:

- Message and thought chunks carry a `messageId`. A message stays open until
  any other kind of update, so text before and after a tool call is two
  messages, in order.
- `tool_call` and `tool_call_update` both become the `tool_call_update` upsert.
- `plan` becomes `plan_update` with one items plan, id `todos`.
- Commands and their input gain `type` discriminators; config options use
  `configId`.
- `current_mode_update` has no v2 form; the `mode` option carries the level.
- A guardrail replacement of the agent's text revises the message with a
  whole `agent_message` under the same id. In a `replayFrom: start` replay,
  each chunked message opens with an empty whole-message update.

Tool activity v1 had no update for:

- **Terminals.** Each `bash` call is an agent-owned terminal with the tool
  call's id: `terminal_update` with the command and workspace `cwd` when it
  starts, `terminal_output_chunk` for streamed output (base64), and a final
  `terminal_update` with the full output and `exitStatus`. The tool call's
  content leads with the terminal reference.
- **Diffs.** `write_file`, `edit_file`, `delete_file` and `apply_patch` end
  with a `diff` content item: per-file `operation` and `fileType`, plus a
  `git_patch` with absolute, Git-quoted paths and no `a`/`b` prefixes. Decision: the diff compares file snapshots, not tool
  arguments. The approval hook's observer runs before every tool call, so the
  link reads each named file before the tool and again on completion; a
  failed or no-op edit reports nothing, only files inside the workspace are
  read, and files over 1 MiB or not UTF-8 are
  listed as `binary` without a patch.
- **Other streamed output** (a tool other than `bash` that streams) arrives as
  `tool_call_content_chunk`.

- **Cancelling one command.** A `bash` call and its terminal advertise
  `capabilities.cancel`. `tool_call/cancel` or `terminal/cancel` kills the
  command's process group; the model reads that the user cancelled it, with
  the output so far, and the turn goes on. The call ends `cancelled`, the
  terminal with `exitStatus.signal` `SIGKILL`, and both drop their controls.
  An unknown, finished or non-shell call gets `-32602`. Yolop uses the
  engine's shared cancellation registry for inline and detached bash. Bash
  retains its own cancellation race to return bounded partial output; the
  engine's generic cancellation path drops a tool future without those buffers.

**Additional folders.** `session/new` and `session/resume` take
`additionalDirectories`, existing absolute directories (else `-32602`). They
are workspace beside `cwd`: file tools and search reach them by absolute path
(policy sees `/workspace/roots/<n>`), shell commands can use them, and the
environment context names them. A resume's list is the session's complete list, so a live session
opened with another environment is rebuilt. The same replacement rule applies
to `mcpServers`, `cwd`, and `systemPrompt`; omitted client MCP servers clear
the earlier client set. Close joins the old wake poller before reopening its
SQLite authority. `session/list` does not report them.

Not implemented, and not advertised: replay cursors other than `start` (the
spec defines no other).

## Architecture

```
src/editor/acp/
  mod.rs        # production RuntimeFactory, run_stdio entry, e2e tests
  host.rs       # AcpHost: build, save, list and delete sessions, sign-in
  session.rs    # AcpSession: turns, settings, background wake turns
  commands.rs   # slash commands and /setup sign-in
  words.rs      # text of a turn: recovery hints, hidden apologies
  modes.rs      # approval levels as session modes
  setup_page.rs # loopback provider form (see above)
```

Decision: yolop has no protocol code and no direct dependency on the ACP SDK,
which it reaches through `everruns::acp::agent_client_protocol`. A test keeps
the SDK out of `Cargo.toml`. Transport, dispatch, the turn loop, queueing,
event translation and all of v2 are upstream.

`serve` is generic over the byte streams and a `RuntimeFactory`, so the binary
wires it to real stdin/stdout with a provider-backed factory while tests drive
it over `tokio::io::duplex` pipes with a scripted llmsim runtime.

## Testing

Wire types, translation and the v2 layer are tested in the Framework. Here, all
offline (no API key):

1. **Yolop's own parts** (`host.rs`, `commands.rs`, `words.rs`): sign-in,
   command parsing, recovery text and checkpoint outcomes.
2. **End-to-end** (`mod.rs`), a real `serve` loop over duplex pipes driven by
   an in-memory ACP client: the full `initialize` → `session/new` →
   `session/prompt` handshake, `session/load` history replay across an ACP
   server restart, unknown-method and unknown-session errors, scripted tool
   calls (asserting `tool_call`/`tool_call_update`), `write_todos` → `plan`,
   and command advertisement/execution.

The binary itself is smoke-tested over real OS pipes in
`tests/integration.rs` (`acp_stdio_handshake_smoke`), and a real-provider test
(`acp_openai_handshake_smoke`, which skips itself when no API key is present)
documents the live path.

### Real-life testing in Buzz Desktop

Register the current yolop executable as a custom Buzz ACP harness:

```bash
yolop into buzz
```

This writes `yolop.json` below Buzz's platform application-data
`custom_harnesses` directory and launches yolop with `--acp`. The generated
JSON follows Buzz's `CustomHarnessConfig` contract: `id`, `label`, `command`,
`args`, `env`, `installInstructionsUrl`, and `installHint`. The path and schema
are sourced from Buzz's loader and validator at commit
[`d8281b9`](https://github.com/block/buzz/blob/d8281b9c93395f15d55091b131bb2747a0a3da8a/desktop/src-tauri/src/managed_agents/custom_harnesses.rs#L11-L64).
Buzz's Tauri identifier is `xyz.block.buzz.app`, which determines the platform
application-data directory.

Re-running updates Yolop-owned fields while preserving user `env` values and
unknown extension fields. Pass `--force` to replace the whole document. Restart
Buzz Desktop after changing the harness so it is rediscovered.

### Paseo timeline checks

Run [paseo_smoke.py](../../scripts/paseo_smoke.py) with the Paseo CLI on PATH.
The desktop configuration export writes only to a new file.
Foreground bash can emit one cleaned preview of up to 512 bytes from the first
read unless output is silent. V1 shows this in the running tool card and
replaces it at completion. V2 associates it with the matching terminal and
prefers the captured result on completion. A replay skips the v1 preview. In v1, each
completed bash call includes a snapshot of stdout and stderr, bounded to
32 KiB per stream with an explicit truncation marker. V2 uses its own terminal
updates and avoids duplicating that snapshot in the call.

The CLI and a private daemon exercise the installed provider and the timeline
that feeds the app. Verify message text and tool outcomes independently of
request completion. A simulated authentication error offers a retry in the
same thread without sending the user through setup. ACP v1 ends that request
with `end_turn`. ACP v2 reports an idle state with an error.

### Real-life testing in an editor

Configure Zed to launch yolop as a custom agent:

```bash
yolop into zed
```

This writes the equivalent `agent_servers.yolop` entry to
`~/.config/zed/settings.json`:

```json
{
  "agent_servers": {
    "yolop": {
      "type": "custom",
      "command": "yolop",
      "args": ["--acp"],
      "env": {}
    }
  }
}
```

Then pick **yolop** in Zed's agent panel. Any ACP-compatible client works the
same way.

## Non-goals (for now)

- Client-provided filesystem (`fs/read_text_file`, `fs/write_text_file`):
  yolop's runtime reads and writes the host disk directly under the workspace
  root, so it does not route file ops back through the client.
- Terminals (`terminal/*`): deliberately unsupported. ACP terminals have the
  **client** execute the command in its own environment, which would bypass
  yolop's process-control guard and output caps and split execution (shell
  client-side, file edits agent-side). The gain over the status quo is a
  live-terminal widget rather than the command output yolop already streams as
  tool-call content, which does not justify the split. Revisit only behind an explicit opt-in that the user
  accepts the trade-off for.
- Audio prompt content (`audio: false`): low value for a coding agent, and the
  runtime's `ContentPart` has no audio variant, so there is no path to forward
  it to the model even if advertised. Embedded/linked **resource** context and
  image content are supported (see Prompt content); MCP-server pass-through too.
- Provider calls stop when their turn task is aborted. Active tools additionally
  receive the runtime's cooperative `ToolContext` cancellation token; Yolop
  awaits task teardown before returning ACP's `cancelled` stop reason so
  detached child work observes cancellation before the client continues.

## Structured questions

The shared runtime exposes `ask_user`. When the client advertised form
elicitation in `initialize` (`clientCapabilities.elicitation.form`), a batch is
asked as one `elicitation/create` form scoped to the session and tool call,
with one field per question: a single choice is a string with `oneOf`, a
multiple choice a titled array, an open choice gets an optional free-text
field beside it, and a text question is a required string. An answer that does
not match a listed option is reported as declined, never guessed at. Decline
and cancel map to the matching `ask_user` statuses. Without form support the
batch declines as before, and the agent can ask in ordinary conversation.
Coordination decisions reach an ACP person this way, since a coordinator asks
with `ask_user`. Secret
questions decline the whole batch without collecting input.
