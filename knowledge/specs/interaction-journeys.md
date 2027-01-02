---
type: Product Specification
title: Interaction journeys
description: Defines observable outcomes for terminal and editor sessions across user input, asynchronous work and recovery.
---

# Interaction journeys

Evaluate each surface on its own terms. For a pipeline, check the exact
stdout, stderr and exit code independently. For a terminal, read the screen
before sending the next key. For Paseo Desktop, expand a running command,
check its output, stop it, and send another prompt in the same thread.

A journey passes when the user can tell what happened, what remains active
and what the next input will do. The simulated model has fixed answers.
A sentence such as "I applied the correction" is never evidence of delivery.
Check input receipts, tool events and restored state independently.

Exercise first-run and logout without a preselected simulator. A clean
terminal must accept a provider selection, persist menu edits and complete
the first turn. When a saved endpoint stops responding, logout and a new
selection must work in that thread and after restart. Verify settings from
outside the running process.

Pull-request CI runs the full `python3 scripts/provider_smoke.py` suite,
including conversational favorite edits checked from a new process.
`first-cli` submits the real setup form, verifies delivery after restart,
logs out and checks persisted state. Terminal first-run and recovery journeys
also run on pull requests in fullscreen, light and inline modes.

The scheduled workflow runs `python3 scripts/setup_web_smoke.py` with
Playwright and Chromium. Use `--chromium /path/to/chromium` for an installed
browser and `--out /tmp/setup` for screenshots. Exercise onboarding and settings
at desktop and phone widths, reject truncated links, check that
stored keys never appear in the page, edit the model menu, log out and
connect a loopback endpoint. Capture the authorization URL locally and
exercise OpenRouter denial and ChatGPT cancellation. No live credentials
are needed. Terminal journeys visit all four connection paths, then open
provider management and back out of a disconnect confirmation.

Run `python3 scripts/provider_smoke.py first-acp` to exercise both ACP
versions from empty settings and with a disconnected favorite. Apply T3's
picker membership check, restore the model and effort, and open both
`/setup` and `/setup ui` without contacting the provider. Reopen a saved
session twice after removing the favorite and credential in `restart-acp`.

From empty settings, send a message before setup, connect the
loopback provider and verify automatic selection. No completion request
may reach the endpoint before `/send`, and repeating the command must
not send the same message twice. In terminal journeys, use the web form
and verify a reply from the local fixture after setup and after recovery.

Run `python3 scripts/provider_smoke.py restart-acp` after building. Start on
Codex, remove its credential between processes, and switch to an OpenRouter
menu entry either before restart or after loading the same thread. Also
start on OpenRouter, override the session with Codex, and remove Codex
access. The first load must succeed before the picker is reapplied.
Omit the selected model from the fixture catalog. Reapply the selection and
run `/model` with zero catalog or inference requests before the first prompt. Check the
commands, replay, model ID, incoming request and fresh reply in both ACP
versions. A failed turn can still return `end_turn`. In Paseo Desktop,
confirm the slash menu opens without Retry and the first message reaches the
selected endpoint. Distinguish a client reapplying its picker from Yolop
restoring the saved selection without a client request.

Run `python3 scripts/provider_smoke.py catalog` for fullscreen, light,
inline, expanded work, CLI and both ACP versions. Pull-request CI runs this
and `restart-acp` against the debug binary. Verify local model controls
and terminal effort selection before and after a simulated HTTP 403, with no
provider traffic from the controls. Require a fresh reply on the next prompt
and check every request for the saved OpenRouter id, even when discovery
would omit it.

Run `python3 scripts/chatgpt_smoke.py` after a debug build to exercise
[ChatGPT sign-in](chatgpt-sign-in.md) request formats from the CLI, fullscreen,
light, inline and ACP v1 and v2. A strict loopback server checks the actual
tool list before returning a deliberate 400. Reopen model controls, then
require a tool call, its matching output containing a fresh file challenge
and a unique streamed answer visible to the user. ACP covers both an existing
login and a grant arriving while the session is open. After logout, resume
the same conversation and verify that the next draft stays local.
A simulated successful
response alone cannot pass. The suite runs on pull requests and nightly.

### Live Anthropic check

Run `gh workflow run interaction.yml --ref BRANCH -f live_anthropic=true`
on a reviewed branch to exercise the real Anthropic API. The manual job
uses Claude Haiku 4.5 with a new random file in each of CLI, fullscreen,
light, inline and both ACP versions. Require the answer to contain the
prefixed file value. ACP must also report a completed tool call with the
file in its input. Missing credentials and missing answers fail the run.
Six prompts can trigger additional tool continuations and evaluation calls.
The job consumes API credit and has no dollar cap. Scheduled jobs stay offline.

## Design references

- [Codex chat widget](https://github.com/openai/codex/blob/main/codex-rs/tui/src/chatwidget.rs)
  tracks pending steering separately. Distinguish local echo from durable
  acceptance and verify the eventual provider input.
- [OpenCode prompt](https://github.com/anomalyco/opencode/blob/dev/packages/tui/src/component/prompt/index.tsx)
  arms interruption for the current run. A late second Escape must never
  cancel a successor. Show the scope before the destructive gesture.
- [Claude Code change history](https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md)
  records draft and queue issues around reload, interruption and attachments.
  Exercise transitions with a nonempty draft and distinguish unsent work from
  durable history. These references inform the tests, without assuming that
  another product's keyboard shortcuts or execution rules apply here.

## Contract

Use the [gallery](../../scripts/gallery.py) names below. Feed each prompt while
the named condition is observable. Repeat with completion immediately before
and after the user action. A failure includes duplicated output, ambiguous
delivery, wrong input target, silent data loss or a busy state after settlement.

| Journey | Terminal action and observable outcome | ACP observation |
| --- | --- | --- |
| first | Send a question on launch. One user entry and one streamed answer settle. Send a follow-up without setup. | Initialize, create, prompt twice. v1 completes each request. v2 echoes the receipt ID once and reaches idle. |
| tools | Start two checks. Expand details with Ctrl+O in compact mode. Each start has one outcome. Inline scrollback publishes settled output once. | Correlate starts and completions by ID even when tools finish out of order. |
| steer | While the tool runs, send a correction with Enter. It is visible immediately. The tool continues and the next safe boundary sees the correction once. | v1 leaves input UX to the client. A busy v2 prompt may wait for the next turn. Acknowledge only committed input. |
| queue | Submit First and Second during work. Preserve order. If work ends during admission, observe the receipt instead of resubmitting. | Retry a held v2 prompt with its key. Check one insertion and matching IDs. |
| cancel | During a tool press Escape twice. The first offers cancellation, the second targets this foreground run. Send another prompt after settlement. | Cancel foreground only. v2 reports cancelled idle and rejects held prompts. Listed background work continues. |
| question | Begin a draft before a question arrives. Answer or dismiss the question. Its keystrokes never reach the draft. Return to the original input and cursor. | Form clients get one request and resolution. Clients without forms must settle without an invisible wait. |
| inspect | Type a draft, open Ctrl+P and choose /context. Let a tool finish. Escape returns to the intact draft. | Keep the tool lifecycle valid while an editor inspects local state. No transcript replacement or forced focus. |
| recover | Trigger a provider failure. Explain the cause and a valid action. Retry without duplicate work. Do not supply credentials to a simulation. | Visible recovery text and a settled request. The next prompt can proceed. |
| resume | Quit after the first answer. Reopen the same session. Prior turns appear once, with no stale activity. Send a new message. | Load v1 or resume v2 from start. v2 replay completes before current state. Compare durable IDs and outcomes. |
| background | Start a detached check. Inspect /tasks and type while it runs. Observe its outcome separately from foreground work. | Distinguish foreground idle from task completion. Close tears down remaining work. |

[Steering](steering.md), [terminal workflows](terminal-workflows.md) and
[ACP](acp.md) own the precise host differences. The editor owns its draft and
keyboard. Verify those in the actual editor when client behavior is at issue.

## Evidence

The binary test `simulation_coding_journey_agrees_across_terminals_and_acp`
exercises both PTYs and both protocol versions. The real terminal sequences
`simulation_inspect_steer_cancel_then_continue` and
`simulation_question_returns_to_the_original_draft` also check where the next
keypress goes. When cancelling during a tool, distinguish a pending correction
from one already assigned. A pending correction can start the next turn
before an idle frame is painted. Release that response, verify its outcome,
then require a distinct answer to the next prompt. Run them together with
`cargo test --features yolop-yep/schema --test integration simulation_`.

For synchronous components, wrap the production view and its input state
in a Tuika `TestSession`. See `restored_paste_stays_collapsed_across_resize_and_edit`
for a replay that checks both visible text and the expanded submission.
Keep PTY coverage for async routing, timing and terminal ownership.

The targeted suites cover deeper invariants. Run these filters against the yolop binary tests.

| Interaction | Terminal filter | Editor filter |
| --- | --- | --- |
| first and tools | `compact_work` | `v2_prompt_answers`, `v2_bash_runs` |
| steer and queue | `busy_composer` | `v2_queued_retries` |
| cancel | `cancelling_an_assigned` | `v2_cancel_discards` |
| question | `queued_question` | `a_decision_is_asked`, `without_form_support` |
| inspect | `workflow_palette` | `v2_file_edits` |
| recover | `workflow_failed_turn` | `provider_authentication_failure` |
| resume | `resume_replays_prior` | `v2_list_and_resume` |
| background | `proactive_wake` | `spawn_background_completion` |

These checks cover parts of each journey. Keep recorded observations of
unexercised transitions separate from automated results. An editor wire test
cannot establish that a person can discover an action in the editor.

## Rehearsal

Run [interaction_lab.py](../../scripts/interaction_lab.py) against a built
binary. The nightly workflow rotates seeds and retains synthetic traces on
failure. The terminal observer reads tmux frames. The ACP observer checks
wire messages, including v2 receipt identity across duplicate submissions.
The resume check requires one copy of each restored answer. Keep shortcuts
out of gallery `--challenge` prompts so discovery can be observed separately.
See [simulation](../../docs/simulation.md) for commands and client checks.
