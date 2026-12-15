# Approvals

Yolop has two approval layers. **Hard approval** is a prompt the TUI shows
before a guarded action runs; today that covers durable memory changes. **Soft
approval** is spoken consent in chat for actions that require judgement,
including destructive or outward-facing tools.

Shell commands are not contained. They run on the host with your OS account
permissions; see [Shell isolation](./sandboxing/sandboxing.md) for how to run
Yolop inside a container or VM when you need a boundary.

## Hard approval

The TUI renders a hard approval with the action and reason. Press `y` to
approve once, `a` to approve every later request in the same scope for the rest
of the session, or `n`/Escape to deny. Session approval is not persisted to
later yolop sessions. One-shot print and ACP sessions do not service this gate,
so those requests fail closed. ACP's separate general tool-permission gate
remains available to compatible editor clients.

Actions and reasons that need hard approval must each fit within 32 KiB of
UTF-8 text. Larger requests are denied, including after a session grant,
rather than shortened for review. Thread approvals preserve the full action and
reason; upgrading denies pending approvals from older hosts, which must submit
a fresh request.

Soft approval is guidance to the model, not a hard permission gate. yolop is
prompted to batch safe work, pause before critical actions, ask one short
approval question, record the approval, and then continue. There is no separate
approval modal or button.

## Soft approval levels

The `approval_mode` setting controls how cautious yolop should be:

| Level        | Behavior |
|--------------|----------|
| `protective` | Ask before any state-changing action, including writes, commits, pushes, installs, or non-read-only shell commands. |
| `normal`     | Ask only before destructive, irreversible, or outward-facing actions. This is the default. |
| `off`        | Do not ask. yolop runs fully autonomously. |

The current level is shown in the status bar as `approval <level>`.

## Changing the level

Use the explicit setup command:

```bash
/setup approval protective
/setup approval normal
/setup approval off
```

Bare `/setup approval` reports the current level.

You can also ask in ordinary language:

```text
be more careful
stop asking me
yolo mode
```

yolop writes the setting to `settings.toml`, so it persists across sessions.

## How consent works

When soft approval is active, yolop should keep reading, planning, and doing
safe local work without interruption. When it reaches a critical action, it
stops first and explains what it wants to do, why it matters, and what is at
risk.

Approve in plain language:

```text
yes
approved
go ahead
do it
```

One approval covers the action yolop described. It does not automatically cover
unrelated later actions unless you explicitly grant a category exemption, such
as "you don't need to ask for local commits."

## Audit trail

After you approve, yolop calls the internal `record_approval` tool with a short
description of the approved action. That tool call is written into the
session's durable `engine.sqlite` journal with the rest of the session events.

The audit entry is intended to answer what was approved and when. Do not put
secrets in an approval message; command details and approval text can be
recorded in the session log.

## Limits

Soft approval is not a hard gate. It asks the model to pause at the right time,
but it does not mechanically block a tool call. For deterministic enforcement,
use hooks. Soft approval is for judgement and workflow; hooks and the
environment Yolop runs in provide enforcement. See
[Shell isolation](./sandboxing/sandboxing.md).
