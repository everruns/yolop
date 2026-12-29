---
type: Architecture Specification
title: Engine-owned execution
description: Defines native Engine execution and local authority ownership.
---

# Engine-owned execution

Yolop is the primary coding-agent demonstration of Everruns. Framework adoption
preserves all product features while replacing application-owned execution
plumbing with public framework primitives.

Yolop executes registered Everruns `Engine` sessions on `SqliteHosting`.
Foreground TUI, inline, print, ACP, automatic inputs and linked subagents use
this authority. Runtime construction supplies Agent, Harness, HostServices and
a reopenable Environment. It does not construct or drive a Core runtime.

The Everruns family moves as one aligned set with no vendored copy.
`Cargo.toml` owns the version; [maintenance](maintenance.md) owns the policy.

## Ownership

| Owner | Responsibility |
| --- | --- |
| Framework Agent and Harness | Trusted instructions, capabilities, model and tool policy |
| Engine and Session | Admission, steering, execution, targeted cancellation and outcomes |
| SQLite hosting | Bindings, canonical events, receipts, runnable work, tasks, schedules and epoch fencing |
| Environment and workspace head | Stable workspace identity and access through Yolop's filesystem |
| Yolop | Frontends, credentials, approvals, coding capabilities, coordination and workspace checkpoints |

Frontends hold a native `Session` for execution, typed admission observation,
cancellation, capability activation, commands and context inspection. Native
`Turn` outcomes, including hook failures, reach every frontend unchanged except
for product-facing provider error detail. There is no global run registry or
Core runtime facade.

The application host in [engine.rs](../../src/runtime/engine.rs) owns model
selection policy, checkpoint hooks, supervisor lifetime and the presentation
cache. It contains no Core runtime handle or writable conversation store.
Command descriptors are translated only at the UI and capability boundaries
where Yolop composes native commands with local skill commands. Scoped MCP
configuration is supplied by its host capability and resolved again for each
model context.
Tool-less completion review uses the Framework's explicit completion request.
HostServices preserves capability hooks, provider recovery, MCP auth and request
metadata. Dynamic capability registration is distinct from session activation.

The Environment retains the logical workspace head across reconstruction and
exposes Yolop's repointable filesystem, scoped skills and private artifacts.
Linked children share that workspace and have separate conversation authority.
Workspace metadata is durable before foreground admission, so recovery does not
rely on the resuming process's working directory. Workspace policy is explicit.
Model-facing logical paths and frontend physical
display paths remain separate filesystem contracts.

## Local authority and process lifetime

Successful idle-presence probes release their temporary lease before returning,
including when a child inherits the descriptor. Listing a session must not delay
its next execution owner. The boundary is implemented in
[session_labels.rs](../../src/runtime/session_labels.rs).

Every session owns `sessions/<session-id>/engine.sqlite`, including
linked subagents and separately hosted coordination threads. Commands, events,
receipts, epochs, tasks, schedules and sealed secrets route by session identity.
Each parent's database retains only its child registry, never child journals.
There is no global execution database or global SQLite recovery scan.

`engine.key` remains the stable private encryption key at the sessions root.
Losing it refuses startup rather than replacing keys for existing authorities.
Concurrent first opens serialize key creation. Back up the key and the session directories together. Credentials stay in host stores.

The former `.engine/<session-id>/` layout and shared `engine.sqlite` are read-only transfer sources. Directory snapshots include committed WAL state and child registrations. Ordered source selection prefers the previous owned database over the shared source. Opening a
session first acquires the complete source family's exclusive leases, including
ancestors and siblings when a worker opens first. It then copies each member's
complete canonical state into a private temporary database and publishes it
atomically. This preserves late child reports written before handoff. Live execution epochs
refuse transfer. Failed transfers never replace a destination and retry from
the original source. Completed transfers do not reopen the source. Do not
resume a transferred session with an older Yolop binary.

A retained native supervisor discovers runnable work independently of frontend
requests. The hosting adapter delegates consistency ports to SqliteHosting and
claims only the retained build and linked-session group belonging to this
process's workspace. Coordination threads belong to their separate hosts.
Unknown builds and unavailable capabilities fail visibly, without fallback.
The root binding retains its behavior descriptor and compatibility build ID;
a descendant resolves that descriptor through its parent bindings.
For older sessions, registration, queries, status and activation use the same
capability upgrades in memory. Yolop normalizes empty configuration, resolves
legacy names including memory and subagents, and removes retired approval
gates only when the saved harness list matches the retained descriptor.
Only the session explicitly reopened can retry a suspension for unavailable
configuration, after the engine verifies the upgraded binding. Opening a
parent does not retry suspended children, or vice versa. Reopen each affected
thread separately. The authority checks the original binding and keeps it
intact. Other harness and environment differences still
block resume. Suspensions for uncertain effects require reconciliation.

Canonical events stay in `engine.sqlite`; no continuous `events.jsonl` export
is written. Search and offline replay stream the full raw journal from a
read-only snapshot. Resume bootstraps its transcript from active canonical
history. Frontend event observation is lossy and catches up with bounded
authority reads. Product budget diagnostics live separately in
`host-events.jsonl` without canonical sequence numbers and are filtered against
active turn lineage after rewind.

Frontend streams correlate inputs with proven Engine turn assignments. Cancel
waits for the selected run or admission's cancellation outcome before the next
request proceeds. Dropping an explicit foreground waiter cancels that run;
automatically admitted work is executed by the supervisor. UI wake channels
observe accepted work rather than authorizing it. Startup and lifecycle reads
recover pending admission notifications missed by a lossy observer.

Only turnless canonical input events announce admissions to frontends. Internal
inputs already attached to a turn, including completion-check continuations,
remain part of that execution and must not enqueue another admission waiter.

## Sessions saved before the authority

Yolop no longer imports sessions saved before the SQLite authority
(`events.jsonl` with no `engine.sqlite`). Resuming one fails with a message
naming the older format and leaves its files untouched; search, history and
ACP listings skip it. Yolop is pre-1.0, so the import path (source reader,
compaction-attempt import, coordination database import and
`sessions migration-check`) was removed rather than carried.

Conversation rewind uses authority-owned history selection and compaction
lineage. Yolop owns Git snapshots, preview validation and the durable restore
intent coordinating the two stores. See [checkpointing](checkpointing.md).

## Upstream contracts and limits

The required host services, session controls, import, completion requests and
history lineage contracts are available on the pinned main. The earlier facade
session-overlay fix, EVE-1299, is historical and is not a cutover dependency.

The pinned framework includes both native service corrections:

- [EVE-1309](https://linear.app/everruns/issue/EVE-1309): schedule delivery retains
  a stable occurrence admission identity across delivery and acknowledgement
  retries.
- [EVE-1310](https://linear.app/everruns/issue/EVE-1310): native child waits report
  the actual terminal turn outcome and settle foreground subagent tasks. Yolop
  delegates this behavior directly to the framework.

Background completion admission uses a stable ID derived from session, task,
attempt and terminal state. Engine can steer a fast completion into an active
turn. Frontends then show its notice without starting another turn. See
[background execution](background.md) for notification and restart semantics.
