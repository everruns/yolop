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

For a quick offline check, run `yolop --provider llmsim`. It opens the
composer without asking for credentials and replies with a fixed greeting.
The terminal `first` journey also launches without a provider in a fresh
profile. It connects a local test provider through the setup page, adds and removes a model, checks the
saved menu from another process and sends the first prompt. The explicit
offline launch and scripted conversation each use separate profiles.
The terminal `recover` journey starts with an unreachable local endpoint.
It checks that logout clears the saved token, endpoint and default, switches
to the local test provider, and sends another prompt after restarting Yolop.

## Try a shell pipeline

Use `-p -` to read the entire prompt from a pipe or redirected text file.
An empty prompt without images stops before a model turn. For a successful
command, stdout carries the answer. Check the exit status before using it.

```sh
printf 'Review the expiry check.\nInclude the boundary case.\n' | yolop --simulate conversation -p -
yolop --simulate provider-failure -p 'Review expiry' > answer.txt
```

The second command intentionally fails. The diagnostic goes to stderr and
`answer.txt` stays empty. Rerun with `--simulate conversation` for success.
The failure scenario restarts at its first step in each new CLI process.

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

## Try a task without hints

Run `python3 scripts/gallery.py cancel --challenge` or list the goals with
`python3 scripts/gallery.py --challenge --list`. The goal appears before the
terminal opens. Try the same task in fullscreen and with `--inline`. For a
comparison, supply a second build using `--binary` and keep the seed, terminal
size and delay fixed. Reverse the order on a second pass.

Before each action, predict what will happen. Record the first unexpected
screen, whether you needed help, whether any text disappeared or appeared
twice, and whether you could continue in the same session. Repeat a confusing
step at a narrow width. Use the same goals in another client to compare how it
communicates busy, stopped and ready states. Keep those observations separate
from scripted checks. A script that knows the shortcut cannot test discovery.

## Repeat the checks

With Python 3.10+ and tmux installed, run from the repository root.

```sh
python3 scripts/interaction_lab.py --seed 1 --out /tmp/yolop-traces
python3 scripts/interaction_lab.py --hosts inline acp2 --cases cancel recover --out /tmp/retry
```

Each supported case starts a fresh process and saves JSON with actual terminal
frames and keystrokes, ACP requests and updates, or CLI streams and exit codes.
The `light` host selects the light theme. The `inline` host uses native scrollback.
CLI covers `first`, `tools` and `recover`. The seed varies resize
sequences and parallel tool order. Inspect the last frame before a failure.
The program exits nonzero on a failed check. A case outside an adapter's
coverage is reported separately. Traces include local paths and session IDs.

Compare two builds by running the same cases with the same seed in separate
output folders. Open the resulting file locally. Scroll each column to the
same action and compare the frames, prompt text and matching tool IDs.
The report contains the same local data as the traces.

```sh
python3 scripts/review_journeys.py /tmp/before /tmp/after > review.html
```

## Check an actual client

Run `python3 scripts/provider_smoke.py` to exercise provider setup and saved
model menus without an account. A loopback model chooses between two fixed
shell commands in response to add and remove requests. The CLI, fullscreen,
light, inline and ACP v1 each run both requests. A separate process reads
the resulting menu. This tests delivery and persistence. It cannot measure
how a live model interprets different wording.

The ACP check opens the setup link from an empty profile, edits the menu,
connects the loopback provider and explicitly selects its model in the open
thread. It waits for an answer from that provider before logging out. Saving
the form alone can leave an existing thread on its previous model.

For Paseo, put the Paseo CLI on PATH (tested with `@getpaseo/cli@0.22.4`)
and run `python3 scripts/paseo_smoke.py` on Linux. It registers Yolop under a
temporary home, adds simulation arguments, and starts a private daemon on a
Unix socket with relay disabled. It checks the resulting timeline for recovery,
single and parallel checks, cancellation and continuation. A completed ACP v1
request can still contain a provider error. Read the reply before judging success.

### Paseo Desktop

Use a separate test account or VM with a fresh Paseo profile. Before starting
Paseo, create the fixture configuration there. The command refuses to replace
an existing file. The generated providers point to your local binary.

```sh
mkdir -p ~/.paseo
python3 scripts/paseo_smoke.py --desktop-config ~/.paseo/config.json
```

Open a scratch folder in Paseo Desktop. Start a new thread for each provider.

| Provider | What to check |
| --- | --- |
| `parallel-tools` | Ask for checks. Expand both commands under the summary. Find unit and integration output under the matching commands, even if the second one finished first. |
| `long-running-tool` | Ask for checks. Expand the command and find `checking expiration` in the output. Use Stop while it is running. Send a follow-up in the same thread and check that it finishes. |
| `provider-failure` | Ask for a review. Try again in the same thread without changing settings. |
| `coding-task` | Check that the shell result and the answer agree. |

Run the Stop check twice. First wait for the thread to go idle. Then try
sending immediately after Stop, while cancellation is still in progress.
Paseo Desktop 0.22.4 can report “Active turn changed before steering could
be delivered” in the second case. If the draft is still in the composer,
wait for idle and send it once. Check for one reply and no duplicate prompt.

### Other editors

To check Zed in a disposable user profile, run `target/debug/yolop into zed`
under that profile. Set the generated agent's `args` to
`["--acp", "--simulate", "conversation"]` before starting Zed. Open a scratch
folder, start a Yolop thread in the agent panel, ask about expiry and then ask
about the boundary. Look for two distinct replies in one thread.

For Neovim, set `CC` and `PLENARY` to absolute checkout directories for
CodeCompanion.nvim and plenary.nvim. The smoke test reads the chat buffer.

```sh
root=$PWD
scratch=$(mktemp -d)
(cd "$scratch" && env -i HOME="$scratch" PATH="$PATH" LANG=C.UTF-8 \
  YOLOP_BIN="$root/target/debug/yolop" nvim --headless -u NONE -i NONE \
  --cmd "set rtp+=$CC,$PLENARY" -l "$root/scripts/editor_smoke.lua")
```
