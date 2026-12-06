---
type: Product Specification
title: Session coordination
description: Defines coordinator threads hosted as separate Yolop processes, and messaging between sessions.
---

# Session coordination

Status: implemented on the everruns `coordination` capability. Yolop hosts each
thread as its own headless process and carries messages between sessions
through a durable local inbox.

## Ownership

The coordination model is everruns', not Yolop's: threads, assignments, the
coordinator and worker tools, wake text, and the rule that settles a thread
turn all come from everruns' `threads` and `coordinator` capabilities
(`everruns_capabilities::capabilities::threads`, which replaced `coordination`
in everruns#5654), the ones Platform Chat runs. A session coordinates when started with
`--coordinator` (TUI, ACP, or `--print`), when its profile enables
`threads` or `coordinator` (the retired `coordination` still counts), or when it is resumed and already has threads, so a
coordinator never needs the flag again. Coordinator mode is not a profile: it
layers on whatever settings and profile are active, models included. A thread gets
its parent tools (`report_progress`, `finish`, `ask_parent`, `hand_back`) from
the host while it has an open assignment, and is never a coordinator. Yolop must not grow a parallel dispatch protocol; a
missing seam is an upstream change.

Yolop owns three things:

- where a thread runs (a headless `yolop --serve` process per thread);
- the transport between processes (presence leases and the inbox);
- `yolop sessions live` and `yolop sessions send`, the generic messaging
  surface any session or shell can use.

Implementation: `src/capabilities/session_coordination.rs`, routing in
`WakeRunner` (`src/runtime/background_wake.rs`), the serve loop in
`src/main.rs`.

## Threads out of process

Upstream starts and drives a thread only through the session's sub-agent
delegate (`create_session_with_options`, `send_message`, `get_messages`,
`get_session_status`). Yolop's `WakeRunner` is that delegate. For a session
that is a thread, it routes `send_message` to the thread's inbox, reads
messages from the thread's session log, and reports status from presence.

A session becomes a thread the first time its coordinator messages it: the
coordinator has an `assignment` task linking the child. The relationship is
recorded in a coordinator-owned thread file, because the local session store keeps
`parent_session_id` in memory only. The thread host sets its own
`parent_session_id` from that record, which is what makes upstream inject the
worker tools.

A thread is launched with the coordinator's executable (`/proc/<pid>/exe` on
Linux), workspace, and an allowlist of inherited flags (profile, provider,
model, reasoning effort, config, data and session directories, environment
context), in its own process group.

In a Git repository a thread session resolves the default `auto` worktree mode
to `always`, because threads run side by side on one repository; an explicit
`off` is honored. The thread's environment context names its coordinator and,
with a worktree, its path and branch, and tells it to name the branch in
`finish` so the coordinator can review and bring it in.

## Messages and wakes

Every cross-process message is an inbox file in the target's folder, acknowledged only when the turn
it woke finishes:

- a brief or relay for a thread (raw text);
- an assignment update for its coordinator, produced by a
  `TaskTransitionObserver` on the coordinator's task registry using upstream's
  `wake_text_for`, framed as automatic and not a request from the person;
- a plain message from `yolop sessions send`, framed with its sender and how
  to answer.

A host delivers one message per idle moment as a wake with host-only delivery
metadata, so user and editor input cannot forge it. A host acknowledges only
deliveries it made. A message claimed by a host that dies first is offered to
the next incarnation of that session. A failed turn on a plain message is
retried after a growing backoff, three attempts in all. A failed thread turn is
not retried: it fails the assignment through `settle_thread_turn`, and the
coordinator decides.

The coordinator's own process never wakes itself through the inbox for its
own transitions.

## Settling thread turns

Only turns an inbox delivery started are settled, with upstream's
`settle_thread_turn`. A turn the person starts in an opened thread is theirs.
A turn that ends while the thread's own background work is pending is not
"ended without completing"; the completion wake continues it. Without that
exception, a thread waiting on a long build bounced its coordinator.

## Supervision and restarts

Every host heartbeats a presence lease (two seconds, fifteen-second lease) and
marks itself offline on drop. A coordinator's host supervises its threads:

- a thread with pending messages and no live host is started, at most once
  per thirty-second backoff;
- a thread with no live host whose latest assignment is still running and not
  waiting on input is restarted with a note to check what survived.

Before restarting anything, supervision stops the commands a dead headless
host left running. Each `--serve` host records the process group of every bash
command it starts, with the leader's start time, in a per-process ledger under
`<sessions>/.thread-procs/`, and forgets it when the command ends. A ledger
whose host process is gone (pid absent or start time different) has each
group whose leader still matches its recorded start time killed, then is
deleted. Start times guard against signalling a reused pid. Interactive hosts
keep no ledger: a crashed TUI's processes are the person's to manage, while a
thread is restarted automatically and its leftovers would race the successor.
A command that returned normally keeps its entry, since it may have started a
service with `&`. Once its leader has exited, such a group is still stopped on
Linux when no process holds the group id as its pid and a member is in the
group, in the leader's terminal session, and started no earlier than the
leader; the kernel does not reissue a pid that names a live group. Each new
entry prunes the ones with nothing left to stop.

A headless host exits after ten idle minutes unless background work is
pending. A coordinator that restarts keeps its threads, assignments, and
missed updates. Each coordinator keeps its own state in its own session
folder (a registry of the child sessions it owns, their approvals, a lease
and an inbox like any session); each child session carries a backlink to its
coordinator. A sender only creates files in the target's folder and delivery
claims are atomic renames, so coordinators never contend on a shared
database lock and never scan each other's state. Sending to a session that
was never onboarded is rejected instead of conjuring a session shell. A
legacy `everruns-local` database (and the interim `coordination/` files) are
imported once into this layout. This first import requires all older source
hosts to stop; exclusive source leases prevent copying an inbox while an old
host can still write it. An owned source refuses import without publishing the
completion marker. Use the updated binary for every host after handoff.
The original database remains at its existing
path for legacy session cutover and to preserve SQLite WAL ownership for older
open handles. New hosts use only the per-session coordination files. On Unix, directories and records
are owner-only from first publication, including a child's initial inbox before
its workspace metadata exists. Publishers sync records before acknowledging
durable transport writes; on Unix they also sync directory entries.

## Escalations from headless threads

A headless thread has no prompt surface, so its sandbox escalations are put to
its coordinator. The thread's gate files the request under the
coordinator's `approvals/` folder and waits; the coordinator's host, on each supervision pass, asks the person
through its own approval prompt, labelled with the thread, and writes the
answer back. The thread's gate applies the answer, so approving "for this
session" approves the thread's session, never the coordinator's. A coordinator
with no prompt surface (ACP, `--print`) denies, as it does for its own
commands. Only requests from a live host are asked. With no coordinator
running, a request waits up to thirty minutes, then is denied; a person opening
the thread denies it at once, so the hand-over is not stuck behind it.

Approval requests preserve the complete command, reason and scope. The shared
hard-approval contract rejects command or reason text above 32 KiB before
prompting or persisting it. Authorization text is never truncated. Relay
records carry a digest of the complete request, and the originating host
accepts decisions only for that same digest. Old records
without this integrity evidence are denied, including previously recorded
approvals. An old host cannot obtain an approval through a new coordinator.

## Opening a thread

Only one process may write a session log. A person opening a session held by a
headless host (`yolop --session <id>`) sets a release request on the host's
presence lease. The host stops taking deliveries, finishes its current turn, and
exits; the opener waits for the lease to end (up to two minutes) and holds off
the coordinator's restart of that thread meanwhile. An interactive host never
yields.

In the TUI, `Enter` on a thread row of the board does the same from the
coordinator: the process re-executes itself with the thread's session id and
`YOLOP_RETURN_SESSION` naming the coordinator, and quitting the thread
re-executes back into it. A hand-over that times out returns to the
coordinator too.

## Board and decisions

The TUI activity rail turns a coordinator's assignment tasks into a `THREADS`
section, one row per thread (its latest assignment) in the board's words, with
checklist progress. Assignment rows never descend into the thread's session,
which lives in another process. A thread's `ask_decision` puts its assignment
in needs-input; the coordinator then asks the person with `ask_user`, which
the TUI shows as a question and ACP as a form elicitation where the editor
supports it (see [ACP](acp.md)).

## Isolation

Upstream scopes every coordinator tool by parent session, so several
coordinators can run against one sessions directory without seeing or steering
each other's threads. Supervision only touches threads recorded under the
supervising coordinator.

## Safety constraints

- Coordination never widens authority: a thread has the coordinator's profile,
  sandbox, and approval policy.
- A headless thread's sandbox escalations are asked by its coordinator's host
  and denied where that host cannot ask; other headless hosts deny them, as in
  `--print`.
- Message text is bounded (32 KiB) before storage or prompt construction.
- Everything is local to one user-owned directory; there is no network
  listener.
- Background `proactive_wake` controls background-task convenience only;
  coordination wakes always wake an idle target.

## Known gaps

- Outside Linux, a dead host's command group whose leader already exited is
  left running, since its members cannot be verified there.
- A process that left its command's group (`setsid`, a daemon that
  double-forks) is not stopped.

## Verification bar

Tests cover thread recognition from an assignment, supervision restarts with
and without pending work, the restart note, inbox acknowledgement and
redelivery, plain-message retry, settling only this host's deliveries, the
"ended without completing" and failed-turn outcomes, the background-work
exception, the coordinator not waking itself, yield-on-open, the
`sessions live` and `sessions send` CLI, stopping a dead host's command groups
(and never a live host's or a reused pid's), background work that outlived its
command (and never members outside the leader's session), a thread's
escalation asked and answered by its coordinator (denied without a prompt
surface, on opening the thread, and never asked for a dead host), legacy
records failing closed, the one-time legacy database import, a thread's
own worktree, the `THREADS` board and opening a thread from it, and a decision
answered through an ACP form end to end.
