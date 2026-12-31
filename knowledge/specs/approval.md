---
type: Policy
title: `approval`, soft approval
description: Defines when Yolop requests confirmation before consequential actions.
---

# `approval`, soft approval

Status: v2 implemented.

Soft approval is Yolop's only approval layer, in the TUI and in ACP alike.
Nothing blocks a tool call behind a prompt: no tool-permission gate, no
memory gate, no session grants, and ACP never sends
`session/request_permission` for a tool. Shell commands are not contained
either (see [shell execution](./sandboxing.md)).

Decision (owner, 2026-12-15): Yolop is "anti-approve". Hard gates interrupt
safe work and train reflexive yes; consent belongs in the conversation, with a
`record_approval` entry for each grant. Earlier gates (memory writes, the ACP
tool gate built on upstream `tool_approval`, the shell escalation prompt) are
removed, and sessions that retained their capability ids resume without them.

Decision (owner, 2026-12-30): Everruns' `permissions` capability stays out too.
It lets an agent ask for something it may not do yet and pauses the turn on a
card (once, for this chat, always, or no). Yolop registers no such gate and
offers no `request_permission` tool; naming `permissions` in `settings.toml` is
skipped with a log warning. The engine refuses a tool that declares a
permission when nothing decides it, so the `yolop` capability decides: the call
runs, and the tool's description tells the model to ask in chat first. That
covers MCP tools a server marks `anthropic/requiresUserInteraction`.

## Why

A coding agent runs tools that touch the real host: it writes files, deletes
things, commits, pushes, installs packages. Users want a say before the
risky ones, but a hard, per-call yes/no gate is miserable. It interrupts safe
work, can't be reasoned about, and trains users to reflexively approve.

Soft approval takes the opposite tack. It is **prompt-engineering, not a
permission gate**: yolop is told, in its system prompt, to batch safe work and
to pause for spoken consent only at the genuinely critical moments. The model
decides what is critical; the user approves in plain language ("yes",
"approved"); the granted approval is logged for audit. There is no separate
approval UI to wire up, consent lives in the conversation.

## What

### Levels

A single central setting, `approval_mode`, picks how cautious yolop is:

| Level        | yolop pauses before…                                            |
|--------------|-----------------------------------------------------------------|
| `protective` | any state-changing action (writes, commits, pushes, installs, non-read-only `bash`) |
| `normal`     | only clearly destructive/irreversible or outward-facing actions (default) |
| `off`        | nothing, yolop acts autonomously, no soft-approval prompt at all |

The level is **central configuration**: it lives in `settings.toml`
(`approval_mode = "protective"`) next to the other yolop settings, so it is
cross-session and global, not per-project. `normal` is the default and is
omitted from the file to keep it sparse.

### System-prompt injection

The `approval` capability reads the level **live each turn** and
contributes a `<soft_approval>` block to the system prompt:

- `off` contributes nothing.
- `normal` / `protective` inject the threshold for that level plus the
  operating rules: plan first and **batch** the safe steps without pausing
  (read-only inspection never needs approval); stop before a critical action,
  briefly justify it (the "proof") and ask one short question; treat an
  affirmative chat reply as the approval; record it; then proceed. A single
  approval covers the action described, not unrelated later ones, and a
  user-granted category exemption ("you don't need to ask for commits") is
  honored without re-asking.

### The pause is a tool call

Prose alone cannot express a pause. A model that ends its turn on
"Squash-merging." has stopped, but the loop, the transcript, and the user all
see the same thing they would see if it had finished: text, then nothing. The
user is left to guess that yolop is waiting on them, and the usual guess is
that the turn broke.

So pausing means calling `request_approval` with the action and the question,
and ending the turn there. The call is the pause. It gives the host a fact to
render (`PendingApprovalStore`, read when a turn ends, surfaced as an explicit
waiting line) and the audit log a record of what was *asked*, not only of what
was granted. `record_approval` clears the pause, as does the user's next
message: either way they have answered.

The prompt names the failure directly, because it is the one models actually
make: never announce a critical action and then stop without the call. Ask, or
act; never narrate and halt.

### Workflows carry their own grant

A workflow the user invoked by name is the user asking for the actions that
workflow exists to perform, so its instructions may pre-authorize them; the
model honors that the same way it honors a spoken category exemption, and
notes it once with `record_approval`. [`/ship`](../../.agents/skills/ship/SKILL.md)
does this for pushing, opening the PR, and the squash-merge: soft approval
otherwise stops in front of all three as outward-facing, and a ship run ends
on "Squash-merging." waiting for a second yes that adds nothing. The gate that
protects that merge is green CI and a clean comment sweep, not a confirmation.
A grant reaches only the path its workflow covers; anything destructive or
outside it still needs the question.

Reading the level live means `/setup approval` and `set_approval_mode` take
effect on the very next turn without a restart.

### Audit

Approvals are auditable through the existing per-session event log. The
`record_approval` tool is called right after the user consents; because every
tool call already persists a `tool.completed` event to the session's
`engine.sqlite` journal, the approval lands in that durable, owner-only authority. It
records a specific `action` description plus optional detail when provided, and
uses a conservative fallback instead of failing if a model emits an empty audit
call after spoken consent. No separate audit store is introduced.

### Configuration surfaces

The paranoia level can be changed three ways, all writing the same setting:

- **Status bar**: the current level is always shown in the session status
  line (`approval <level>`), so it is visible at a glance.
- **`/setup approval <protective|normal|off>`**: the explicit command form,
  alongside the other `/setup` knobs; bare `/setup approval` reports the
  current level.
- **Natural language**: because users address yolop directly ("be more
  careful", "stop asking me", "yolo mode"), the `set_approval_mode` tool lets
  the model switch the level in response.

## Upstream ownership

This layer started here and was generalized into `soft_approval` in
`everruns-core::builtins`, which now owns the three levels, the `<soft_approval>`
block, the three tools, and the pause store. Yolop registers that capability
rather than keeping a copy, so there is one implementation of the design
instead of two drifting ones. `src/capabilities/approval.rs` is what remains
on this side: the adapter that makes a server-shaped capability fit a
single-user terminal host.

Three seams carry the difference:

- **The level.** Upstream resolves it as a host or session override, then
  capability config, then `normal`. Yolop's level is central configuration in
  `settings.toml`, not per-agent config, so `SettingsApprovalModes` implements
  the upstream `ApprovalModeStore` over `ConfigService` and `SettingsStore`:
  reads go through the config service on every call, so `/setup approval`,
  `set_approval_mode`, and `yolop config set approval_mode` all take effect on the
  next turn, and writes land in settings.toml so the level outlives the
  session. Because the answer is central, the store always answers `Some` and
  capability config never gets a say.
- **The pause.** Upstream's `PendingApprovalStore` is keyed by session, since a
  server holds many at once. The TUI holds one, so it reads and resolves the
  store with its own session's id. What it renders, action plus question, is
  unchanged.
- **The audit trail.** Upstream's tools stamp the turn and input message a
  consent was spoken in, and leave naming the approver to the host, which is
  the only party holding an authenticated record of who spoke. Yolop is
  single-user and local, so the owner of the local session journal is the
  approver and nothing further is needed; the extra fields ride along harmless.

The prompt text is now upstream's, which is the generalized wording rather
than yolop's git-flavored original: the thresholds and the operating rules are
the same, the examples are no longer shell and git specific.

What yolop keeps on its own side either way: the status-bar level, the
`/setup approval` command, and the `/ship` pre-authorization, which are host
surfaces rather than capability behavior.

## Non-goals

- **Not a hard sandbox.** Soft approval cannot *prevent* a tool call; it asks
  the model to. User hooks and the process-control guard (which refuses a
  command that visibly signals the Yolop process) can stop known operations;
  nothing contains arbitrary shell execution (see
  [shell execution](./sandboxing.md)).
- **No hard gates and no approval UI.** Consent is spoken in chat; there is
  deliberately no modal, button, or editor permission request.

## Git history changes

Force-push and Git history rewriting require explicit human approval for the
specific action in every approval mode, including off. A request to ship covers
the normal push and merge flow, not rewriting published history. An agent's
`record_approval` entry records a human grant and cannot create one. This is a
system-prompt requirement; arbitrary shell execution is not made safe by a
command-text filter. Repository and user prohibitions may narrow the grant.
