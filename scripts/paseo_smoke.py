#!/usr/bin/env python3
"""Check actual Paseo CLI timelines with disposable providers and a private daemon."""

import argparse
import json
import os
import signal
import subprocess
import time
from pathlib import Path

from interaction_lab import sandbox


def install(binary, env, cwd):
    # Use Yolop's real installer, then force each provider onto an offline fixture.
    subprocess.run([binary, "into", "paseo"], cwd=cwd, env=env, check=True, timeout=15)
    config = cwd.parent / ".paseo/config.json"
    settings = json.loads(config.read_text())
    providers = settings["agents"]["providers"]
    installed = providers.pop("yolop")
    for key in (
        "provider-failure",
        "coding-task",
        "parallel-tools",
        "long-running-tool",
    ):
        providers[key] = dict(
            installed,
            label=key,
            command=installed["command"]
            + ["--simulate", key, "--simulation-delay-ms", "5"],
        )
    config.write_text(json.dumps(settings, indent=2))
    return config


def exercise(binary, env, cwd):
    install(binary, env, cwd)
    endpoint = str(cwd.parent / "paseo.sock")
    env.update(PASEO_RELAY_ENABLED="false", PASEO_LISTEN=endpoint)

    def client(*args):
        return subprocess.check_output(
            ["paseo", "--host", endpoint, "--json", *args],
            env=env,
            cwd=cwd,
            timeout=45,
            text=True,
        )

    def start(scenario, *args):
        result = json.loads(
            client(
                "run",
                "--provider",
                scenario,
                "--title",
                scenario,
                *args,
                "Review session expiry",
            )
        )
        return result["agentId"]

    def timeline(agent):
        return json.loads(client("logs", agent))["items"]

    def messages(agent):
        return [i["text"] for i in timeline(agent) if i["type"] == "assistant_message"]

    daemon = subprocess.Popen(
        ["paseo", "daemon", "run"],
        env=env,
        cwd=cwd,
        stdout=subprocess.DEVNULL,
        start_new_session=True,
    )
    try:
        deadline = time.monotonic() + 30
        # The supervisor listens before the worker accepts RPCs.
        while True:
            if (
                Path(endpoint).is_socket()
                and subprocess.run(
                    ["paseo", "--host", endpoint, "ls"],
                    env=env,
                    cwd=cwd,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=10,
                    check=False,
                ).returncode
                == 0
            ):
                break
            if daemon.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError("Paseo did not open its private socket")
            time.sleep(0.1)
        agent = start("provider-failure")
        (first,) = messages(agent)
        assert (
            first.startswith("Simulated authentication failure")
            and "turn error" not in first
        ), first
        client("send", agent, "Try again")
        assert "available again" in messages(agent)[-1]
        print("Paseo recovery passed", flush=True)

        agent = start("coding-task")
        calls = [i for i in timeline(agent) if i["type"] == "tool_call"]
        assert [i["status"] for i in calls] == ["completed"], calls
        assert "Fixture review complete" in messages(agent)[-1]
        print("Paseo tool completion passed", flush=True)

        agent = start("parallel-tools")
        calls = [i for i in timeline(agent) if i["type"] == "tool_call"]
        assert [i["status"] for i in calls] == ["completed", "completed"], calls
        for call in calls:
            detail = call["detail"]
            expected = (
                "unit checks"
                if "unit checks" in detail["command"]
                else "integration checks"
            )
            assert expected in detail["output"].splitlines(), detail
        assert "Parallel fixture review complete" in messages(agent)[-1]
        print("Paseo parallel checks passed", flush=True)

        agent = start("long-running-tool", "--no-wait")
        deadline = time.monotonic() + 15
        while not any(
            i["type"] == "tool_call"
            and "checking expiration" in (i.get("detail", {}).get("output") or "")
            for i in timeline(agent)
        ):
            if time.monotonic() > deadline:
                raise AssertionError(
                    "Running command output never appeared in the timeline"
                )
            time.sleep(0.2)
        client("stop", agent)
        client("send", agent, "Continue")
        items = timeline(agent)
        assert [i["status"] for i in items if i["type"] == "tool_call"] == [
            "canceled"
        ], items
        assert "Fixture review complete" in messages(agent)[-1]
        print("Paseo cancellation and continuation passed")
    finally:
        if daemon.poll() is None:
            os.killpg(daemon.pid, signal.SIGTERM)
            try:
                daemon.wait(8)
            except subprocess.TimeoutExpired:
                os.killpg(daemon.pid, signal.SIGKILL)
                daemon.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default=Path("target/debug/yolop"), type=Path)
    parser.add_argument(
        "--desktop-config",
        type=Path,
        help="Write fixture providers to a new config file for a disposable Paseo Desktop profile",
    )
    args = parser.parse_args()
    if not __debug__:
        parser.error("Assertions require Python without -O")
    with sandbox(args.binary.resolve(), "conversation", 0) as (cmd, env, cwd):
        if args.desktop_config:
            config = install(cmd[0], env, cwd)
            with args.desktop_config.open("x") as target:
                target.write(config.read_text())
        else:
            exercise(cmd[0], env, cwd)
