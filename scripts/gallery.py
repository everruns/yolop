#!/usr/bin/env python3
"""Play an interaction in the real Yolop terminal with disposable settings and history."""

import argparse
import os
import subprocess
import tempfile
from pathlib import Path

# Journey, provider script, user task. Several journeys deliberately share one
# script so the observer changes only the timing or the input.
JOURNEYS = {
    "first": ("conversation", "Ask when a session expires, then ask about the boundary."),
    "tools": ("parallel-tools", "Request checks. Expand the work summary and compare both results."),
    "steer": ("long-running-tool", "Request checks. During the tool, send 'Include expiration'."),
    "queue": ("long-running-tool", "Request checks. Send 'First' then 'Second' during the tool."),
    "cancel": ("long-running-tool", "Start checks. Press Esc twice during the tool. Send 'Continue'."),
    "question": ("question", "Request checks. Start a draft before the question. Answer it."),
    "inspect": ("coding-task", "Request a review. Open /context during work, then return to the draft."),
    "recover": ("provider-failure", "Send a prompt. Read the simulated auth error and retry without signing in."),
    "resume": ("conversation", "Send a prompt. Quit after the reply. This session will reopen once."),
    "background": ("background", "Request checks. Inspect /tasks and send a foreground message."),
    "stall": ("interrupted-stream", "Send a prompt. Cancel the stalled request and send another."),
}


# Hide the intended path so an observer can see what people discover.
GOALS = {
    "first": "Find out whether a session exactly one hour old has expired. Ask a follow-up.",
    "tools": "Request checks. Identify both check results and return to the conversation.",
    "steer": "Request checks, then add a requirement before they finish.",
    "queue": "Request checks, then add two corrections before they finish. Verify the order.",
    "cancel": "Start checks. Stop the running check without quitting and continue the conversation.",
    "question": "Request checks and start a draft. Respond to the interruption without losing your draft.",
    "inspect": "Start a review and a draft. Find context usage without losing either.",
    "recover": "Request a review. Get a successful reply in this session without changing credentials.",
    "resume": "Ask about expiry and quit. After automatic reopening, verify history and continue.",
    "background": "Request checks. Find the detached task and continue chatting while it runs.",
    "stall": "Request a review. Regain control when it stalls and send another prompt.",
}


def play(args, journey):
    scenario, task = JOURNEYS[journey]
    if args.challenge:
        input(f"{GOALS[journey]}\nScripted model, real local commands. Press Enter to start.")
    with tempfile.TemporaryDirectory(prefix="yolop-gallery-") as folder:
        root = Path(folder)
        workspace = root / "sample"
        workspace.mkdir()
        (workspace / "auth.py").write_text("def expired(seconds):\n    return seconds >= 3600\n")
        env = {k: os.environ[k] for k in ("PATH", "LANG", "LC_ALL", "TERM", "COLORTERM", "SHELL")
               if k in os.environ}
        env.update(HOME=folder, XDG_CONFIG_HOME=str(root / "config"),
                   XDG_DATA_HOME=str(root / "data"), YOLOP_GLOBAL_SKILLS_DIR=str(root / "skills"))
        command = [args.binary, "--simulate", scenario, "--simulation-seed", str(args.seed),
                   "--session-dir", root / "sessions"]
        if args.inline:
            command.append("--inline")
        if args.delay is not None:
            command.extend(["--simulation-delay-ms", str(args.delay)])
        if args.step:
            steps = root / "steps"
            steps.mkdir()
            command.extend(["--simulation-steps", steps])
            print(f"In another terminal run: cd {steps} && touch 1   (ls shows waiting-for-N markers, touch run releases all)")
        if not args.challenge:
            print(f"{journey} · {task}\nThe model is scripted. Commands run locally in {workspace}.", flush=True)
        result = subprocess.run(command, cwd=workspace, env=env, check=False)
        if result.returncode or journey != "resume":
            return result.returncode
        sessions = [p for p in (root / "sessions").glob("session_*") if p.is_dir()]
        if len(sessions) != 1:
            print("Expected one session. Send a prompt before exiting the first run.")
            return 1
        command.extend(["--session", sessions[0].name])
        return subprocess.run(command, cwd=workspace, env=env, check=False).returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("journey", nargs="?", choices=JOURNEYS)
    parser.add_argument("--binary", type=Path, default=Path(__file__).resolve().parents[1] / "target/debug/yolop")
    parser.add_argument("--challenge", action="store_true", help="Show goals without suggested controls")
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--inline", action="store_true")
    parser.add_argument("--step", action="store_true")
    parser.add_argument("--seed", type=int, default=0)
    parser.add_argument("--delay", type=int, help="Milliseconds per provider stream event")
    args = parser.parse_args()
    if not args.journey:
        for index, (name, (_, task)) in enumerate(JOURNEYS.items(), 1):
            print(f"{index:2}. {name:12} {GOALS[name] if args.challenge else task}")
        if args.list:
            return 0
    args.binary = args.binary.resolve()
    if not args.binary.is_file():
        parser.error("Build Yolop with cargo build or supply --binary")
    if args.journey:
        return play(args, args.journey)
    while True:
        choice = input("Journey number or name (Enter to quit)> ").strip()
        if not choice:
            return 0
        if choice.isdecimal() and 1 <= int(choice) <= len(JOURNEYS):
            choice = list(JOURNEYS)[int(choice) - 1]
        if choice in JOURNEYS:
            play(args, choice)


if __name__ == "__main__":
    raise SystemExit(main())
