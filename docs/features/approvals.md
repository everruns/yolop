# Approvals

Yolop approves in conversation only. Nothing is blocked behind a permission
prompt, in the terminal or in an editor over ACP: yolop is prompted to batch
safe work, pause before critical actions, ask one short approval question,
record the approval, and then continue. There is no approval modal, button, or
editor permission request.

Shell commands are not contained. They run on the host with your OS account
permissions; see [Shell isolation](./sandboxing/sandboxing.md) for how to run
Yolop inside a container or VM when you need a boundary.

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

Some MCP servers mark a tool as needing a person's confirmation on every call.
Yolop tells the model to ask you in chat before it calls such a tool, but does
not block the call. Use a hook if the tool must be blocked.
