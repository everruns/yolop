---
type: Product Specification
title: Shell execution
description: Defines the local shell trust boundary: commands run uncontained on the host.
---

# Shell execution

Status: implemented. The native shell sandbox was removed on 2026-12-15.

## Boundary

Every Yolop shell entry point (the model-facing `bash` tool, background shell
jobs, `/shell` and the TUI `!shell` shortcut) starts an ordinary shell on the
host through `exec/shell.rs`: `bash -e -o pipefail -lc` on Unix,
`powershell.exe -NoProfile -NonInteractive -Command` on Windows. The command
runs with the user's account permissions, network and environment. The active
workspace (including a switched worktree) is resolved before each spawn and
becomes the working directory; it is not a write boundary.

Yolop does not claim containment anywhere: not in the prompt, the TUI, the
docs, or the environment context. Isolation is the user's job and is done
outside Yolop: a container, VM, dedicated OS user, or scoped credentials.
Remote execution environments such as Daytona ([connectors](connectors.md))
are a separate concern: they run work that cannot or should not run locally.

## What remains on the shell path

- **Process-control guard.** A command that can signal Yolop's own PID
  (`command_can_signal_yolop` in `exec/shell_policy.rs`) is refused before it
  runs.
- **Soft approval and the destructive classifier.** See
  [approval](approval.md). They ask; they do not contain.
- **Bounded execution.** Timeouts, output caps, cancellation and process-group
  cleanup.
- **Attached control endpoint.** `yolop <subcommand>` from inside a shell talks
  to the owning host over a private local endpoint
  ([yolop](yolop.md)). It no longer distinguishes read-only from mutating
  routes, since there is no sandbox for a mutation to cross.

The hard approval gate (`hard_approval.rs`) remains for durable memory
changes, including the coordinator relay for headless threads
([session coordination](session-coordination.md)).

## Why the sandbox was removed

The sandbox offered `read-only` and `workspace-write` modes behind
`--sandbox`, `sandbox_mode` and a hard `approval_policy`: Seatbelt on macOS,
Landlock plus seccomp through a re-executed worker on Linux, and an MXC
AppContainer on Windows. It was off by default (`danger-full-access`), so
almost no session used it, and it cost about 2.5k lines, three platform
dependencies, a Windows CI leg and macOS executable-location rules for the
control endpoint. Comparable minimal agents (Pi, Vercel fx) ship no local
shell sandbox and point users at containers. `everruns-core` carries a port as
`host::containment` (feature `native-containment`) should a host want it.
The owner decided on 2026-12-15 to drop it rather than move to core.

Old `sandbox` and `approval_policy` keys in settings files are ignored.

## Validation

- `bash_follows_active_worktree_per_command` and the integration test
  `shell_commands_run_on_the_host_without_containment` cover the spawn path.
- `startup_prints_no_sandbox_warning_and_ignores_the_removed_setting` covers
  old settings files.
- The TUI `/permissions` view states that shell commands are uncontained
  (`workbench_permissions_reports_an_uncontained_host_shell`).
