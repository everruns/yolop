# Rehearse a terminal or editor interaction

From a source checkout, build once and select a task.

```sh
cargo build
python3 scripts/gallery.py
python3 scripts/gallery.py cancel
python3 scripts/gallery.py inspect --inline
```

The gallery starts the real terminal in a disposable workspace with its own
home, settings and session directory. The resume journey opens that same
session twice. Quit to discard the session. Use `--list` to see the tasks.

## Control the timing

Try `python3 scripts/gallery.py question --step`. Submit a prompt and type a
draft before releasing the first provider call. From a second terminal, enter
the printed directory and run `touch 1`. Answer the question, then `touch run`
to let the remaining calls proceed. Check the draft and where the next key
lands. Work quickly enough to avoid the normal provider timeout.

To run directly, launch Yolop in a scratch workspace.

```sh
yolop --simulate coding-task
yolop --simulate parallel-tools --simulation-seed 1 --simulation-delay-ms 0
yolop --simulate conversation -p "How long is the session?"
yolop --simulate coding-task --acp
```

For ACP use the last command as the editor's server command. Stdout carries
only protocol traffic. Simulation disables ACP login, logout and the setup page.
The editor selects the workspace and owns draft input.

| Script | What to try |
| --- | --- |
| conversation | Send two questions about the expiration boundary. |
| coding-task | Watch a short shell check and a final answer. |
| long-running-tool | Send a correction or cancel during a 20-second check. |
| parallel-tools | Inspect two tool calls. Odd seeds reverse request order. |
| question | Answer a choice prompt or dismiss it. |
| provider-failure | Observe the simulated authentication failure. Retry without entering credentials. |
| interrupted-stream | Cancel a provider stream stalled before its first chunk. |
| background | Inspect a detached shell check and its eventual completion. |

`--simulation-delay-ms` spaces stream events (35 ms by default).
`--simulation-steps DIR` waits for files named `1`, `2`, and so on, or
`run` for all subsequent calls. Use an empty writable directory per run.
Run `ls` there to see the current wait. For example, `waiting-for-3.abc123`
means `touch 3` releases the call. Cancellation removes the marker. Permits
count scripted provider attempts including retries per runtime. Completion
reviews and engine summaries skip permits and the simulation delay.
The clock, shell processes and client stay live. A seed controls request
ordering, never OS scheduling or tool completion order.

## What is real

The initial model is scripted llmsim. It does not interpret your instructions
or verify the claims in sample answers. The script starts over on runtime
creation, including when reopening saved history. The final fallback repeats
without issuing more tools. A repeatable result requires the same inputs,
including cancellations and provider retries.

Tool execution, user commands, settings and session storage are real.
The built-in commands print fixture data and sleep. Direct invocation uses
normal host configuration. Use an empty workspace and isolated configuration,
especially with extensions or editor integrations. Do not enter secrets.
Switching to a live model or invoking an external command can access real
services. This mode is a test fixture, not a sandbox.
