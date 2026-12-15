---
type: Product Specification
title: Durable memory on everruns agent_memory
description: Defines how Yolop's durable memory runs on everruns agent_memory, its two stores, the one-time import and the approval gate.
---

# Durable memory on everruns `agent_memory`

Status: implemented.

## Why

Yolop needs durable facts that outlive a session, "prefer terse answers",
"always run `cargo fmt` before committing", so the model honors them without
being reminded. Yolop used to own this with its own `memory` capability and a
structured `MEMORY.md`. Everruns now ships memory v2 (`agent_memory`): folders
of typed entry files with `remember`, `recall`, `forget`, `resolve` and
`accept`, and a memory card. Yolop prefers reuse over a parallel
implementation, so it runs on the upstream capability and keeps only what is
host-specific.

## Stores

Every session mounts two directories into its filesystem with
`AgentBuilder::memory`:

| Mount | Directory | Holds |
|---|---|---|
| `/memory/user` | `memory/` beside `settings.toml` (`~/.config/yolop/memory/` on Linux) | personal, cross-project memory |
| `/memory/agent` | `<repository>/.yolop/memory/` | memory about this repository |

The repository store resolves through the main checkout for linked worktrees,
so every session worktree of one repository shares it. Both directories are
created owner-only. Other upstream stores (`org`, `team`, `parent`, named)
are not mounted, so the capability skips them.

The file format, tools, ranking and card are upstream's; see the everruns
`agent_memory` capability. The card is a conversation context update, not
system prompt text, so the cached prompt prefix does not change when memory
does.

## One-time import

The earlier files are imported on the first start after the upgrade:
`MEMORY.md` into the user store and `<repository>/.yolop/memories.json` into the
agent store. Each `## ` memory becomes one `note` entry whose subject is the
old title and whose statement is the old body, dated by the old timestamps. A
flat legacy file still imports as one "Imported notes" entry. Existing entry
files are never overwritten, so a retried import is harmless. The old file is
then renamed to `*.imported` and left for the user.

## Approval

Upstream memory writes without asking. Yolop keeps its earlier rule: every
memory mutation asks the person first, through the `yolop_memory_approval`
guardrail. It gates the mutating memory tools and any other tool call that
names a path under `/memory` (file writes, edits, moves, deletes), since the
stores are ordinary files in the session filesystem. Reads and `recall` do not
prompt. The approval uses the hard approval gate's isolated memory scope, so
approving memory never authorizes commands. Hosts without a prompt surface
fail closed. Sessions retained before the gate existed get it added when they
resume.

## Non-goals

- Not a secret store: tokens stay in `settings.toml`.
- Not project guidance: repository rules stay in `AGENTS.md`.
- No yolop-side inspection or tuning knobs; the earlier `disclosed_titles`,
  `recall_limit`, `soft_cap` and `report_only_inspection` settings are gone.
