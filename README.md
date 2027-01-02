# yolop

[![Release](https://img.shields.io/github/v/release/everruns/yolop)](https://github.com/everruns/yolop/releases)
[![CI](https://github.com/everruns/yolop/actions/workflows/ci.yml/badge.svg)](https://github.com/everruns/yolop/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Crates.io](https://img.shields.io/crates/v/yolop.svg)](https://crates.io/crates/yolop)
[![Repo: Agent Friendly](https://img.shields.io/badge/agent-friendly-9cf.svg)](AGENTS.md)

Yolop is a terminal coding agent that plans the fix, runs the commands, and shows every step. Point it at your repo, describe the outcome, watch it work.

```bash
yolop
# > add retry with backoff to the sync client, then run the tests for it
```

![yolop upgrading a pizza-rocket CLI, adding cheesy JSON output, and running its tests](docs/demo.gif)

## Origin of the name

`yolop` comes from the Ukrainian `Йолоп`: a dummy, fool, or not-too-bright person. The name was meant to sound clever and funny in Ukrainian while also describing the agent's starting point: Yolop avoids approval pop-ups entirely. Work runs automatically, and [soft approval](#trust-and-guardrails) covers the critical moments: the agent asks in the conversation and records your yes.

## Contents

- [Origin of the name](#origin-of-the-name)
- [Why yolop](#why-yolop)
- [Install](#install)
- [Quickstart](#quickstart)
- [How you work with it](#how-you-work-with-it)
- [Trust and guardrails](#trust-and-guardrails)
- [Providers and models](#providers-and-models)
- [Context superpowers](#context-superpowers)
- [MCP servers](#mcp-servers)
- [Extensions](#extensions)
- [Skills, memory, and hooks](#skills-memory-and-hooks)
- [Reference](#reference)
- [How can I support this project?](#how-can-i-support-this-project)
- [Contributing, evals, releases, license](#contributing-evals-releases-license)

## Why yolop

- **Friday afternoon tasks, done.** Point it at the flaky test, the dependency bump, the "add JSON output" issue. Come back to a green suite and a diff you can actually read.
- **It already knows the repo.** Structural map, symbol search, workspace-wide renames. "Move auth refresh into its own module" just happens, references included.
- **Talk it into shape.** Providers, MCP servers, editor wiring, how careful to be. Ask in plain words or run one guided command; config files only when you want them.
- **It works where you work.** Full screen TUI when you want the show, `yolop -p` for pipes and CI, Paseo or Zed over ACP when you live in the editor.
- **It keeps its place.** Every run is a resumable session with checkpoints. Rewind the bad idea, redo the good one, pick the goal back up Monday.

## Install

Prerequisites: a Rust toolchain for source builds, `git`, and optionally the `gh` CLI for GitHub workflows.

```bash
# macOS
brew install everruns/tap/yolop

# Any platform with Cargo
cargo install yolop --locked

# From source
git clone https://github.com/everruns/yolop.git
cd yolop
cargo build --release
./target/release/yolop --help
```

Prefer a prebuilt binary? Grab one from [releases](https://github.com/everruns/yolop/releases).

Linux prebuilt binaries require glibc 2.39 or newer. Build from source on older
systems to link against their installed libc.
The 0.23.2 Linux download accidentally requires glibc 2.43; source installs of
that version are unaffected.

## Quickstart

```bash
yolop
# > /setup    connect or manage providers
# > /model    pick a model any time
```

Then give it a real task:

```bash
yolop
# > explain how checkout retries work in this repo
# > add a failing test for expired-token retry, implement it, run cargo test
```

Three more ways to run it:

```bash
# One shot, print the answer and exit
yolop -p "summarize what this repo does"

# Non-interactive, deterministic output for pipes and scripts
yolop -p "list every TODO in src/" | head -n 20

# Keep working in a named session, reopen it later by reusing the name
yolop --session checkout-fix -p "reproduce the flaky checkout test"
yolop --session checkout-fix
```

Expected result: yolop explores the repo, proposes a plan for anything risky, edits files, runs the relevant tests, and leaves a diff plus a transcript you can rewind.

## How you work with it

### In your editor, over ACP

The main way most people use yolop: right inside the editor, over the Agent Client Protocol. [Paseo](https://paseo.sh/) is the most used client.

![yolop running inside Paseo over ACP, working through a dark mode task](docs/paseo-acp.png)

Wiring is one command:

```bash
yolop into paseo   # wire up Paseo
yolop into zed     # wire up Zed
yolop into buzz    # wire up Buzz Desktop
yolop --acp        # speak ACP over stdio, for any other ACP client
```

`yolop --acp` speaks ACP v1 and v2 Preview, picking whichever the client asks for, so clients that only accept v2 agents, such as Zed's Delta, can run it too. V2 prompt retries reuse the original native message identity, including after reconnecting, and history replay preserves those identities.

Both versions can list saved sessions and show changes to workspace files.
Where the client supports it, you can inspect a delegated agent's conversation
and cancel that agent separately. Set **Progress** to **Quiet** to suppress
periodic reminders about running tools. Use `/editor-plan <Markdown>` to show
a design alongside the task checklist. Clients without a plan view get the
text in chat.

A fork starts an independent conversation with the visible text and images
from an open session. It shares the working directory you select. In ACP v2, rewinding
to a checkpoint in the editor changes conversation history and leaves files
alone. Use the workspace checkpoint commands to restore files separately.

### Interactive TUI

The flagship: a full screen chat with a scrolling transcript, syntax highlighted code, a multiline composer, and a live status bar showing model, worktree, and what the agent is doing.

Type a task and watch it read, edit, and run commands. Ask side questions with `/btw` without touching history, recover unfinished work through bounded automatic continuation, and track long work in the `Ctrl+B` activity rail.

While the agent works, type a correction and press `Enter`. It receives the
message after its current tool calls finish and adjusts within the same turn.
Press `Esc` twice to cancel the active turn.

| Key | Action |
| --- | ------ |
| `Ctrl+C` | Clear the draft; press twice to quit |
| `Esc`, `Esc` | Cancel the active turn |
| `Ctrl+D` | Quit |
| `Ctrl+R` | Search history (`↑` / `↓` recall, persisted across sessions) |
| `Ctrl+B` | Activity rail for agents, background commands, and monitors |
| `Ctrl+V` | Paste image |
| `Ctrl+O` | Expand or collapse retained work details |

The composer takes `!<command>` for direct shell runs, `@` for file path completion, and slash commands: `/setup`, `/model`, `/effort`, `/shell`, `/background`, `/tools`, `/mcp`, `/cwd`, `/status`, `/clear`, plus `/rewind`, `/undo`, `/checkpoint`, `/coordinator`, and `/extensions`. Plans run through `write_todos`, with loop detection stopping repeated failing calls.

Prefer a compact layout? `yolop --inline` runs the TUI inline instead of the alternate screen, handy in short terminals and tmux panes.

Press `Ctrl+P` for searchable actions, `Ctrl+X F` to find transcript text, or `Ctrl+X D` to
review changes. `/checks` inspects validation evidence, `/tasks` follows background
logs, `/files` finds attachments, and `/attention` collects unread outcomes.
`/permissions` shows the approval level and access. `/btw` asks a side question while
work continues. `/timeline` previews rewind and redo, `/sessions` finds earlier
work, `/attachments` inspects draft context, and `/recover` offers failure
recovery. `Ctrl+G` opens your external prompt editor. See
[Terminal workflows](docs/features/terminal-workflows.md).

Try [offline interaction simulations](docs/simulation.md) with `yolop --simulate coding-task` to practice steering, cancellation and recovery without a provider key.

### Print mode for scripts and CI

`-p` (`--print`) answers once and exits. It is the mode for scripts and CI.

```bash
yolop -p "what does the sync client retry on?" --provider openai
echo "summarize this diff" | yolop -p "$(cat)"
yolop -p "list public functions in src/sync.rs"
```

Piping a prompt through stdin works: the piped text becomes the prompt when no positional prompt is given.

### Sessions, checkpoints, and undo

Every run records a session in the data dir: full event transcript plus file checkpoints before every turn.

```bash
yolop --session stripe-work   # create it, or reopen it later by reusing the name
```

Inside the TUI:

- `/undo` previews the restore and asks for a confirm token, then rolls files and history back one checkpoint.
- `/rewind` lists checkpoints to restore; the undone work stays available for `/redo` with a fresh token.
- Send another message to resume work after a continuation limit.

A coordinator session can hand work to threads that run as their own Yolop processes, and any session can message another with `yolop sessions send`: see [docs/session-coordination.md](docs/session-coordination.md).

Sessions run on the Everruns Engine with a local SQLite authority. Sessions saved by a Yolop that predates it (an `events.jsonl` without `engine.sqlite`) are no longer imported: they do not appear in search or history and cannot be resumed. Every session, including a child, has its own database at `sessions/<session-id>/engine.sqlite`. Back up the session directories and the private root `engine.key` together. History, search and resume read SQLite directly; no `events.jsonl` copy is maintained. Background artifacts live under `<session-id>/background/`.

## Trust and guardrails

The paradigm here is relaxed security, stated plainly: yolop trusts the agent with your machine so work flows without pop-ups. Shell commands run with your account's full host access; Yolop does not contain them, so run it in a container or VM when you want isolation. What stands between that trust and regret is soft approval: anything destructive, irreversible, or outward facing pauses for a yes in the conversation. Nothing is blocked behind a permission prompt, in the terminal or in an editor.

| Control | What it does |
| ------- | ------------ |
| Soft approval | A spoken-consent layer, not a hard gate: `protective` pauses before any state change, `normal` only before destructive or outward facing steps, `off` runs fully autonomous. You approve in plain language. |

Set the level with `/setup approval <protective|normal|off>`, or just tell yolop to be more or less careful. Details: [docs/features/sandboxing/sandboxing.md](docs/features/sandboxing/sandboxing.md) (shell isolation) and [docs/features/approvals.md](docs/features/approvals.md).

Transparent authorship: commits yolop creates keep your git identity with a `Co-Authored-By: yolop` trailer, and PRs made through `gh` get a `Produced by yolop` footer. Disable with `/setup attribution off`.

## Providers and models

Start with **`/setup`**. In a terminal it opens the native picker. In an
ACP editor it opens local settings and prints a private link in chat. You
can keep using the editor while the page is open.

- **First use**. Choose ChatGPT, OpenRouter, an API key or a local server.
  Finish sign-in and choose a model. Keep API keys out of chat.
- **Already connected**. Choose a provider to change models, replace a key,
  sign in again or disconnect. ChatGPT also offers a device code when
  supported. Open **Favorite models** to edit the menu.
- **Need the browser from a terminal?** Use `/setup ui` or press `w` in the
  picker. From a shell, run `yolop setup ui`. The link works on the machine
  running Yolop. If the editor disables local setup, use the shell command.
- **Need a shortcut?** `/setup status` shows the current settings.
  `/setup help` lists advanced commands. `/provider` opens the full terminal
  provider list. Press `c` to configure the highlighted service.

The browser saves the first connection as the default. When adding another
provider, check **Use for new sessions** only if you want to change the
default. Saving returns you to **Settings**. Your first connection is ready
immediately. Choose **Done** to stop the local page, or let it expire after
ten minutes. Saving credentials does not send a test message.

**Favorite models** controls the order of the model picker. Choose **Add
model**, select a provider, then search and pick a result. If a catalog is
unavailable, use **Add exact ID** with the provider’s own model ID.

**Agent** sets approval guidance, Git worktree isolation and automatic
continuation limits for new sessions. With an active profile these changes
apply to that profile. **App** controls the terminal theme, background wake,
attribution, editor setup and the OpenAI service tier across profiles.
Each section has its own reset. Use `yolop config` for advanced settings.

Run `yolop login` to pick a provider in a terminal, or `yolop login anthropic`
to enter a key without displaying it. Use `yolop login codex` for device
sign-in. ACP editors that support terminal authentication can launch these
flows from their sign-in menu. Keep API keys out of chat.

In Paseo or another ACP editor, choose **Connect a provider** in the chat
to set up your first model. If you already typed a message, Yolop keeps it
in the open session. Check the selected model, then type `/send` to send
that message. A new message replaces the draft. Closing the session discards
it. If a provider becomes unavailable, choose another model in the picker.

These commands work in the terminal and ACP editor chat even when the
current model cannot answer.

| Command | Effect |
|---|---|
| `/provider openrouter` | Choose OpenRouter. The terminal opens its model or credential picker. |
| `/login codex` | Sign in again. For device sign-in use `/login codex --device`. |
| `/logout codex` | Forget the saved login. Unset any reported environment variable and restart Yolop to remove inherited credentials. |
| `/model` | Open the terminal picker or list the menu in an editor. |
| `/model search nemotron --provider openrouter` | Look up provider model IDs. |
| `/model add openrouter/vendor/model` | Add a catalog ID to the menu. Replace `vendor/model` with the real ID. |
| `/model move openrouter/vendor/model 1` | Put the entry first. |
| `/model remove openrouter/vendor/model` | Remove a menu entry. |
| `/model test` | Send one potentially **billable** ping to the current model. Append a reference to test another model. |

In the picker use `a` to browse, then `a` on a catalog entry to add it.
Use `r` to refresh the catalog. In the menu use `d` to remove an entry and
`J` or `K` to reorder. Catalog checks do not send a chat request.
The web form saves defaults for new sessions. Use the model picker to
switch an open session.

Fourteen backends, one switch. Set a key once with `/setup`, override per run with flags.

| Provider | Default model | Key |
| -------- | ------------- | --- |
| `openai` | `gpt-6.2-sol` | `OPENAI_API_KEY` |
| `codex` | `gpt-6.2-sol` | ChatGPT login (browser or device flow), or `CODEX_API_KEY` / `CODEX_ACCESS_TOKEN` |
| `anthropic` | `claude-opus-5-5` | `ANTHROPIC_API_KEY` |
| `meta` | `muse-spark-1.3` | `MODEL_API_KEY` |
| `openrouter` | `openai/gpt-6.2-sol` | browser login, or `OPENROUTER_API_KEY` |
| `google` | `gemini-3.8-flash` | `GEMINI_API_KEY` or `GOOGLE_API_KEY` |
| `mistral` | `mistral-large-4` | `MISTRAL_API_KEY` |
| `fireworks` | `accounts/fireworks/models/llama-v3p1-70b` | `FIREWORKS_API_KEY` |
| `vercel` | `anthropic/claude-opus-5-5` | `AI_GATEWAY_API_KEY` |
| `cloudflare` | `@cf/meta/llama-3.3-70b-instruct-fp8-fast` | `CLOUDFLARE_API_TOKEN` plus `CLOUDFLARE_ACCOUNT_ID` |
| `mai` | `mai-1-preview` | `AZURE_AI_API_KEY` plus `AZURE_AI_ENDPOINT` |
| `ollama` | `llama3.2` | none; `OLLAMA_BASE_URL` / `OLLAMA_API_KEY` for remote servers |
| `local` | Qwen3-30B-A3B, Q4 (`~19 GB`); inference disabled | none; downloads require `local-inference` |
| `custom` | provider default | `CUSTOM_BASE_URL` plus optional `CUSTOM_API_KEY` |

```bash
yolop --provider anthropic -p "fix the failing test"
yolop --provider ollama -p "explain this file"
yolop --provider local -p "refactor the parser without network access"
```

Pick per run with `--provider` and `-m`, persist choices with `/setup` or `yolop config model set`, and switch mid-session with `/model` and `/effort`. GPT-6.2 Sol is the default (`-m gpt-6.2-sol`), with GPT-6.2 Astra available for more demanding work (`-m gpt-6.2-astra`); for OpenAI's faster or cheaper service tiers set `yolop config set speed fast` (or `flex`, `ultrafast`, `default`), or `YOLOP_SPEED` for one run. A tier the model does not offer is skipped.

<details>
<summary>Codex, OpenRouter, custom endpoints, and local inference</summary>

Search a provider's catalog and test a model before adding it to your menu:

```bash
yolop config models search nemotron --provider openrouter
yolop config models test openrouter/nvidia/nemotron-3-ultra-550b-a55b:free
yolop config models add openrouter nvidia/nemotron-3-ultra-550b-a55b:free
```

Search prints provider and model arguments for `config models add`, a name, and
context length when advertised. Broad results are bounded and report the total
so you can narrow the query. The test sends one small prompt without tools,
reports `ok` and latency, and exits nonzero on provider failure. It may incur a
provider charge. Neither command edits the model menu. `-m` accepts a menu label,
a unique listed model id, or `provider/model`. A qualified reference selects that
provider, including gateway ids such as `openrouter/openai/gpt-6.2-sol`.
Invalid explicit selections fail without substituting another model.

**Codex.** `--provider codex` uses your ChatGPT plan via a browser or device login (`/setup` walks through it). Pin a model with `yolop config model set codex <id>`, tune reasoning with `/effort`. The Codex route signs in with the Codex CLI's public OAuth client; to use a different client there, set `yolop config set chatgpt_client_id <id>` or `YOLOP_CHATGPT_CLIENT_ID` and log in again. An existing login keeps refreshing with the client that issued it. A browser sign-in uses OpenAI's open-source Sign in with ChatGPT by default, which needs no borrowed client: yolop registers a client for your account on the first sign-in and runs turns on the public Responses API, still billed to your ChatGPT plan. It is a preview route, so a few request options (output token cap, temperature, `speed`) do not apply there. To use the Codex route instead, run `yolop config set chatgpt_sign_in codex` (or set `YOLOP_CHATGPT_SIGN_IN=codex`) and sign in again. A device login uses the Codex route unless `open-source` is set explicitly.

**OpenRouter.** Sign in from the browser or set `OPENROUTER_API_KEY`. The default model is `openai/gpt-6.2-sol`; any `provider/model` id works with `-m`.

**Cloudflare Workers AI.** Needs the `CLOUDFLARE_API_TOKEN` plus the account ID it is scoped to. Setup collects the account ID alongside the key, or export `CLOUDFLARE_ACCOUNT_ID`.

**Microsoft MAI.** Needs the `AZURE_AI_API_KEY` plus the Azure AI Foundry endpoint of the deployment. Setup collects the endpoint alongside the key, or set `AZURE_AI_ENDPOINT` (or `base_urls.mai` in settings).

**Custom.** Point any OpenAI compatible endpoint at yolop via `CUSTOM_BASE_URL` (plus `CUSTOM_API_KEY` when needed), or store it in a profile. The model comes from your profile pick, falling back to the provider default.

**Local (temporarily disabled for security).** If you previously saved `local`
as the default, the terminal and ACP start in offline mode. Use `/provider`
to choose a working provider.

The current engine has unfixed security advisories, so inference remains disabled. Listing and removing installed weights work in every build. Weight downloads require the `local-inference` feature, for example `cargo install yolop --locked --features local-inference`. The default Homebrew build omits weight downloads. Enabling this feature leaves inference disabled.

</details>

## Context superpowers

Yolop earns its keep on large repos (full inventory: [Tools and capabilities](docs/features/tools.md)):

- **Repo map.** A compact structural index of the codebase, refreshed as files change, so the agent finds the right module before reading. Guide: [docs/features/repo-map/repo-map.md](docs/features/repo-map/repo-map.md).
- **LSP aware edits.** Rename a symbol and references follow across files instead of leaving stale call sites.
- **Planned work.** `write_todos` keeps multi-step tasks on track, independent steps run in parallel, and loop detection stops repeated failing calls.
- **Subagents and background work.** Delegate a research branch or park a long test run in the background while you keep chatting. See [docs/features/subagents/subagents.md](docs/features/subagents/subagents.md).
- **Show me.** Focused guides load into context only when needed, keeping routine turns lean: [docs/features/show-me/show-me.md](docs/features/show-me/show-me.md).
- **Conversation control plane.** Broad configuration and administration go through `yolop <route>` commands instead of model tool schemas, so shell descendants connect back to the live session: [Conversation Control Plane](docs/features/conversation-control-plane/conversation-control-plane.md).
- **OKF knowledge.** Durable project memory lives in an explicit bundle, validated by `python3 scripts/validate_okf.py knowledge --check-links`: [docs/features/okf/okf.md](docs/features/okf/okf.md).

## MCP servers

The fastest way is to ask: "install the GitHub MCP server" and yolop wires it up and shows the new tools. `/mcp` manages live connections in-session; `yolop mcp` does it from the terminal (`list`, `show`, `test`, `login`, `add`, `remove`, `enable`, `disable`, each per scope). Configuration refreshes after tool execution, so servers installed mid-session do not require a restart. For OAuth servers, `yolop mcp login <name>` opens browser sign-in; `yolop mcp test <name>` verifies the connection and lists its tools.

Use `yolop --mcp-readiness-ms 250` to start a turn without waiting for every
cold MCP server. The default remains blocking discovery. Pending servers
continue bounded discovery in the background and contribute tools on later
turns. `/mcp` distinguishes pending discovery, ready, authentication required,
and failed discovery. The flag accepts 0 through 60000 milliseconds and is
not available with `--acp`. After signing in through a separate terminal with
`yolop mcp login`, run `/mcp reload` in the existing session.
This budget applies to turn preparation; explicit context inspection and
`/tools` retain their normal full-discovery behavior.

The manual path for remote HTTP servers is `.mcp.json` at the repo root. Local
stdio servers must be added to user-owned global configuration with
`yolop mcp add <name> --scope global --type stdio ...`, because
repository-controlled commands are not executed. `/mcp`, `/mcp reload` and
`yolop mcp list` explain when a workspace stdio entry was not loaded.

For a workspace HTTP server:

```jsonc
// .mcp.json
{
  "mcpServers": {
    "searxng": {
      "type": "http",
      "url": "http://localhost:8888/mcp"
    }
  }
}
```

For OAuth servers supporting Client ID Metadata Documents, a distributor can
set `YOLOP_MCP_CLIENT_METADATA_URL` to its published HTTPS metadata document.
Login automatically uses that URL as a public client ID when the authorization
server advertises support, and otherwise uses dynamic registration. Without
the variable, login keeps using dynamic registration.

The document must contain its exact URL as `client_id`, a `client_name`,
`redirect_uris` containing `http://127.0.0.1/callback`, and
`token_endpoint_auth_method: "none"`, and `application_type: "native"`. The authorization server must support
native loopback redirect port matching (RFC 8252), since Yolop binds an available
port for each login. Include `authorization_code` and `refresh_token` in
`grant_types`, and `code` in `response_types`. Publish the document before
setting the variable; Yolop has no built-in hosted document.

```bash
YOLOP_MCP_CLIENT_METADATA_URL=https://client.example/yolop.json yolop mcp login my-server
```



## Extensions

Extensions add custom tools over the YEP protocol. Install from crates.io, git, or a local path, enable them through settings capabilities or live with `/extensions`, and write your own against the `yolop-yep` SDK. The host gives per call progress, cancellation, and structured schema validation. Extensions run with your user privileges, so install only what you trust.

Full protocol and SDK guide: [docs/extensions.md](docs/extensions.md).

## Skills, memory, and hooks

- **Skills** are reusable workflows you invoke by name. Ship them in `.agents/skills/` (repo) or `~/.agents/skills` (global, shared across agents) and they load on demand. Manage packages with `yolop skills`; newly installed skills work immediately.
- **Memory** runs on Everruns memory: durable entries under `~/.config/yolop/memory/` (personal) and `<repo>/.yolop/memory/` (this repository), managed in natural language ("remember that I prefer terse answers") with `remember`, `recall`, `forget` and friends. An earlier `MEMORY.md` or `.yolop/memories.json` is imported once and renamed to `*.imported`.
- **Hooks** run your commands on agent lifecycle events (before a tool runs, after it finishes, on session stop). They live in `hooks.json` under the config dir: [docs/features/hooks.md](docs/features/hooks.md).

Opt into local skill or memory reports independently in `settings.toml`:

```toml
[[capabilities]]
ref = "skills"
report_only_inspection = true

[[capabilities]]
ref = "memory"
report_only_inspection = true
```

Skill catalogs and activations include reports tied to the raw `SKILL.md`.
Successful memory writes and selected recalls include reports tied to the note's
content, version and observed origin. Automatic disclosure checks only titles
already shown. Inspection never deletes notes, contacts external scanners or
replaces soft approval. It is heuristic, not guaranteed injection protection.

## Reference

### CLI essentials

Run `yolop --help` for the full list. These are the flags you will reach for daily.

| Flag | What it does |
| ---- | ------------ |
| `-p, --print <text>` | One shot: answer once and exit. Reads stdin when no prompt is given. |
| `--provider <name>` | Backend for this run. |
| `-m, --model <id>` | Model for this run (or `EVERRUNS_CLI_MODEL`). |
| `--reasoning-effort <level>` | Reasoning effort for this run. |
| `--profile <name>` | Named settings overlay: provider, model, MCP, and more. |
| `--session <name>` | Create a session, or reopen it later by reusing the name. |
| `-C, --cwd <dir>` | Run as if started in another directory. |
| `--inline` | Single-screen inline TUI instead of the alternate screen. |
| `--no-compact-work` | Retain ordinary transcript rows instead of compact work summaries. |
| `--acp` | Speak Agent Client Protocol over stdio. |
| `--image <path>` | Attach an image (multimodal models). Repeatable. |
| `--trajectory-out <file>` | Export the session as one ATIF v1.7 JSON document. |
| `--config-dir`, `--data-dir` | Override the settings home / session-plus-model home (or `YOLOP_CONFIG_DIR`, `YOLOP_DATA_DIR`). |
| Subcommands | `yolop into (paseo|zed|buzz)`, `yolop mcp ...`, `yolop weights ...`, `yolop version`. Full list: `yolop --help`. |

Environment: `EVERRUNS_CLI_MODEL` overrides the model; provider keys are `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `MODEL_API_KEY`, `OPENROUTER_API_KEY`, `GEMINI_API_KEY` or `GOOGLE_API_KEY`, and `CUSTOM_API_KEY`, with `CUSTOM_BASE_URL` and `OLLAMA_BASE_URL` pointing at endpoints. `RUST_LOG` controls log verbosity.

### Slash commands and keys

| Command | Purpose |
| ------- | ------- |
| `/setup` | Guided provider, key, approval, and attribution setup |
| `/model`, `/effort` | Switch model or reasoning effort |
| `/btw` | Side question without touching history |
| `/shell` | Run a shell command, with tab completion |
| `/background` | Manage background tasks |
| `/tools`, `/mcp` | List tools, manage MCP connections |
| `/status`, `/cwd` | Show session state, show the workspace root |
| `/rewind`, `/undo` | Restore a checkpoint, revert the last file change |
| `/checkpoint`, `/coordinator` | Milestones and multi agent handoffs |
| `/extensions` | List and enable extensions |
| `/clear`, `/help`, `/quit` | Clear the transcript, list commands, exit |

### Recipes

```bash
# Explain unfamiliar code before touching it
yolop -p "how does auth refresh work? cite the files"

# Fix a bug end to end, keep the session for follow-ups
yolop --session fix-422 -p "reproduce issue #422 with a failing test, then fix it"

# Reopen it later and rewind if an approach fails
yolop --session fix-422
# > /rewind

# Share a run for a bug report
yolop --trajectory-out /tmp/run.json -p "reproduce the flake"
```

## How can I support this project?

Yolop is a free, open-source hobby project. There are many ways to help:

- Use Yolop for real work and tell us what broke or surprised you on [Discord](https://everruns.com/discord/yolop) or by email ([mykhailo@everruns.com](mailto:mykhailo@everruns.com))
- Report bugs in [GitHub Issues](https://github.com/everruns/yolop/issues); `yolop --version`, the provider you used, and a `--trajectory-out` file help a lot
- Star the repository, it helps other people find it
- Write a blog post, an extension, or an MCP setup guide and share it
- Help with the docs by asking questions or sending PRs
- Contribute code (see [CONTRIBUTING.md](CONTRIBUTING.md), and say hi on [Discord](https://everruns.com/discord/yolop))
- Talk about Yolop around you

## Ecosystem

Yolop is part of [Everruns](https://everruns.com/projects/), a free, non-commercial
community ecosystem of open-source AI projects by
[Mykhailo Chalyi](https://chaliy.name) and contributors. Questions, ideas and
research discussion are welcome on [Discord](https://everruns.com/discord).

## Contributing, evals, releases, license

- Contributing guide: [CONTRIBUTING.md](CONTRIBUTING.md). Coding agent notes: [AGENTS.md](AGENTS.md). Security policy: [SECURITY.md](SECURITY.md). Code of conduct: [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
- Eval studies (SWE-bench Verified, harness A/Bs, LSP isolation): [evals/README.md](evals/README.md).
- Changelog: [CHANGELOG.md](CHANGELOG.md). Release process: ask for `/release`.
- License: MIT, see [LICENSE](LICENSE).


*Produced by [yolop](https://everruns.com/yolop)*

### Provider driver packages

Yolop uses the aligned Everruns provider-driver packages for API providers,
ChatGPT plan sign-in, and the legacy Codex backend. Browser/device interaction
and settings storage stay in Yolop. Personal plan grants retain their issuing
client through refresh and reconnect; failed revocation keeps the saved grant
until disconnect can be retried.
