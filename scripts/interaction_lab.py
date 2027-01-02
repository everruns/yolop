#!/usr/bin/env python3
"""Black-box journeys driven by terminal frames, CLI output and ACP messages."""

import argparse
import base64
import json
import os
import queue
import random
import shutil
import socket
import subprocess
import tempfile
import threading
import time
from contextlib import contextmanager
from pathlib import Path

from gallery import JOURNEYS

TIMEOUT = 35


@contextmanager
def sandbox(binary, scenario, seed):
    with tempfile.TemporaryDirectory(prefix="journey-") as folder:
        home = Path(folder)
        cwd = home / "sample"
        cwd.mkdir()
        (cwd / "auth.py").write_text(
            "def expired(seconds):\n    return seconds >= 3600\n"
        )
        env = {
            "HOME": folder,
            "XDG_CONFIG_HOME": str(home / "config"),
            "XDG_DATA_HOME": str(home / "data"),
            "YOLOP_GLOBAL_SKILLS_DIR": str(home / "skills"),
            "PATH": os.environ["PATH"],
            "LANG": "C.UTF-8",
            "TERM": "xterm-256color",
            "SHELL": "/bin/sh",
        }
        command = [
            str(binary),
            "--simulate",
            scenario,
            "--simulation-delay-ms",
            "0",
            "--simulation-seed",
            str(seed),
            "--session-dir",
            str(home / "sessions"),
        ]
        yield command, env, cwd


class Terminal:
    def __init__(self, command, env, cwd, trace):
        self.trace = trace
        self.env = env
        self.socket = str(cwd.parent / "tmux.sock")
        self.run("new-session", "-d", "-x", "90", "-y", "24", "-c", str(cwd), *command)

    def run(self, *args):
        return subprocess.check_output(
            ["tmux", "-S", self.socket, "-f", "/dev/null", *args],
            env=self.env,
            text=True,
            timeout=5,
            stderr=subprocess.PIPE,
        )

    def key(self, *keys):
        self.trace.append({"keys": keys})
        self.run("send-keys", *keys)

    def resize(self, width, height):
        self.trace.append({"size": [width, height]})
        self.run("resize-window", "-x", str(width), "-y", str(height))

    def see(self, *needles, absent=()):
        end = time.monotonic() + TIMEOUT
        while True:
            frame = self.run("capture-pane", "-p").rstrip()
            if all(n in frame for n in needles) and not any(n in frame for n in absent):
                self.trace.append({"frame": frame})
                return frame
            if time.monotonic() > end:
                self.trace.append({"frame": frame})
                raise AssertionError(f"expected {needles}, absent {absent}")
            time.sleep(0.06)

    def wait_exit(self):
        end = time.monotonic() + TIMEOUT
        while time.monotonic() < end:
            try:
                self.run("has-session")
            except subprocess.CalledProcessError:
                return
            time.sleep(0.1)
        raise AssertionError("session did not exit")

    def close(self):
        subprocess.run(
            ["tmux", "-S", self.socket, "kill-server"],
            env=self.env,
            stderr=subprocess.DEVNULL,
            timeout=5,
            check=False,
        )


class Editor:
    def __init__(self, command, env, cwd, trace):
        self.trace = trace
        self.proc = subprocess.Popen(
            command + ["--acp"],
            cwd=cwd,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        self.inbox = queue.Queue()
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.proc.stdout:
            self.inbox.put(line)
        self.inbox.put(None)

    def send(self, method, params, request=None):
        event = {"jsonrpc": "2.0", "method": method, "params": params}
        if request is not None:
            event["id"] = request
        self.trace.append({"send": event})
        print(json.dumps(event), file=self.proc.stdin, flush=True)

    def until(self, predicate):
        end = time.monotonic() + TIMEOUT
        while time.monotonic() < end:
            try:
                line = self.inbox.get(timeout=max(0.01, end - time.monotonic()))
            except queue.Empty:
                break
            if not line:
                raise AssertionError("ACP exited")
            event = json.loads(line)
            self.trace.append({"received": event})
            if predicate(event):
                return event
        raise AssertionError("ACP timeout")

    def response(self, request):
        return self.until(lambda e: e.get("id") == request and "method" not in e)

    def connect(self, cwd, version, resume=None, *, allow_auth=False):
        client = (
            {"info": {"name": "lab", "version": "1"}, "capabilities": {}}
            if version == 2
            else {"clientCapabilities": {}}
        )
        self.send("initialize", dict(protocolVersion=version, **client), 0)
        init = self.response(0)["result"]
        assert init["protocolVersion"] == version and (allow_auth or not init.get("authMethods"))
        params = {"cwd": str(cwd), "mcpServers": []}
        if resume is None:
            self.send("session/new", params, 1)
            result = self.response(1)["result"]
            self.session = result["sessionId"]
            return result
        self.session = resume
        params["sessionId"] = resume
        if version == 2:
            params["replayFrom"] = {"type": "start"}
        self.send("session/load" if version == 1 else "session/resume", params, 1)
        response = self.response(1)
        assert "result" in response, response
        return response["result"]

    def prompt(self, text, request, **kwargs):
        self.send(
            "session/prompt",
            dict(
                sessionId=self.session,
                prompt=[{"type": "text", "text": text}],
                **kwargs,
            ),
            request,
        )

    def close(self):
        self.proc.stdin.close()
        try:
            self.proc.wait(timeout=4)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()


@contextmanager
def setup_provider(t):
    # Open the same form as a human, then verify the actual model request.
    import re
    import urllib.parse
    import urllib.request
    from provider_smoke import Fixture
    from http.server import ThreadingHTTPServer

    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.requests = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            t.see("Set Up Yolop", absent=("Offline demo mode", "llmsim"))
            t.key("w")
            frame = t.see("Open local setup:")
            url = re.search(r"http://127\.0\.0\.1:\d+/setup\?t=[\w-]+", frame)
            assert url, frame
            data = urllib.parse.urlencode(dict(
                operation="save", provider="custom", model="fixture",
                base_url=f"http://127.0.0.1:{server.server_port}/v1",
            )).encode()
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            with opener.open(url[0], data, timeout=TIMEOUT) as response:
                assert response.status == 200
            t.see("custom/fixture", "Enter to send")
            assert not server.requests
            yield server.requests
        finally:
            server.shutdown()


def logout_unreachable(binary, flags, trace, seed):
    # Reserve a non-listening loopback port so no real service sees a request.
    with sandbox(Path(binary), "conversation", seed) as (_, env, cwd), socket.socket() as port:
        port.bind(("127.0.0.1", 0))
        config = cwd.parent / "config"
        env["YOLOP_CONFIG_DIR"] = str(config)
        config.mkdir(exist_ok=True)
        settings = config / "settings.toml"
        endpoint = f"http://127.0.0.1:{port.getsockname()[1]}/v1"
        settings.write_text(
            'default_provider = "custom"\n[tokens]\ncustom = "fixture-only"\n'
            f'[base_urls]\ncustom = "{endpoint}"\n[default_models]\ncustom = "stuck"\n'
        )
        t = Terminal([binary, *flags], env, cwd, trace)
        try:
            t.resize(110, 32)
            t.see("Enter to send", "custom")
            t.key("Hello", "Enter")
            t.see("turn failed", "Enter to send")
            t.key("/logout custom", "Enter")
            t.see("logged out of custom")
            saved = settings.read_text()
            assert all(item not in saved for item in (endpoint, "fixture-only", "default_provider"))
            t.key("/provider", "Enter")
            with setup_provider(t) as requests:
                t.key("Hello again", "Enter")
                t.see("Connected to the fixture.", "Enter to send")
                assert "Hello again" in str(requests)
                t.key("C-d")
                t.wait_exit()
                t = Terminal([binary, *flags], env, cwd, trace)
                t.see("Enter to send", "fixture")
                t.key("After restart", "Enter")
                t.see("Connected to the fixture.", "Enter to send")
                assert "After restart" in str(requests)
        finally:
            t.close()


def first_setup(binary, flags, trace, seed):
    # A provider flag skips onboarding. Start completely unconfigured, then
    # check the saved menu from another process, independent of the TUI echo.
    with sandbox(Path(binary), "conversation", seed) as (_, env, cwd):
        def menu():
            return subprocess.check_output(
                [binary, "config", "models", "list"], env=env, cwd=cwd,
                text=True, timeout=TIMEOUT,
            )

        t = Terminal([binary, *flags], env, cwd, trace)
        try:
            t.resize(110, 32)
            t.see("How do you want to connect?", "ChatGPT", "OpenRouter", "Use an API key", "Use a local server")
            t.key("1")
            t.see("Sign in with browser", "Sign in with device code")
            t.key("Escape")
            t.see("How do you want to connect?")
            t.key("2")
            t.see("Sign in with browser", "Paste API key")
            t.key("Escape")
            t.see("How do you want to connect?")
            t.key("3")
            t.see("Choose the service", "Anthropic")
            t.key("Escape")
            t.see("How do you want to connect?")
            t.key("4")
            t.see("Custom OpenAI-Compatible Endpoint")
            t.key("Escape")
            t.see("How do you want to connect?")
            t.key("Escape")
            t.see("Enter to send", absent=("Set Up Yolop",))
            t.key("Keep this draft", "Enter")
            with setup_provider(t) as requests:
                t.see("Keep this draft", "Enter to send")
                t.key("Enter")
                t.see("Connected to the fixture.", "Enter to send")
                assert "Keep this draft" in str(requests)
                t.key("/setup", "Enter")
                t.see("Model settings", "Favorite models", "Add provider", "Custom endpoint")
                t.key("1")
                t.see("Disconnect", "Choose model")
                t.key("3")
                t.see("Keep this connection")
                t.key("Escape")
                t.see("Choose model")
                t.key("Escape")
                t.see("Favorite models")
                t.key("Escape")
                t.see("Enter to send", absent=("Favorite models",))
                entry = "openrouter/vendor/demo:free"
                t.key("/model add " + entry, "Enter")
                t.see("added " + entry)
                assert entry in menu()
                t.key("/model remove " + entry, "Enter")
                t.see("removed " + entry)
                assert entry not in menu()
        finally:
            t.close()


def terminal_case(command, env, cwd, trace, case, host, seed):
    steps = cwd.parent / "steps"
    steps.mkdir()
    # A stalled stream must be entered before cancellation. Holding the first
    # call at a permit would leave that same stall for the follow-up.
    if case != "stall":
        command += ["--simulation-steps", str(steps)]
    flags = {
        "inline": ["--inline"],
        "expanded": ["--no-compact-work"],
        "light": ["--theme", "light"],
        "fullscreen": [],
    }[host]
    if case == "recover":
        logout_unreachable(command[0], flags, trace, seed)
    if case == "first":
        first_setup(command[0], flags, trace, seed)
        # Scripted sessions skip setup. Exercise explicit offline selection in
        # a separate fresh profile so it cannot prime the conversation test.
        with sandbox(Path(command[0]), "conversation", seed) as (_, home_env, work):
            t = Terminal([command[0], "--provider", "llmsim", *flags], home_env, work, trace)
            try:
                t.see("Enter to send")
                t.key("Hello", "Enter")
                frame = t.see("offline mode", "Enter to send")
                assert "Ctrl+O details" not in frame and "/attention" not in frame
            finally:
                t.close()
    command += flags
    t = Terminal(command, env, cwd, trace)
    try:
        t.see("Enter to send")
        t.key("Check expiry", "Enter")
        t.see("Check expiry")
        if case in ("cancel", "stall", "question", "inspect", "queue", "steer"):
            frame = t.see("Enter to steer")
            assert "Esc twice" in frame, "no visible cancel action"
            t.key("draft alpha")
            t.see("> draft alpha")
            if case == "question":
                (steps / "1").touch()
                t.see("Which checks should run?")
                t.key("Enter")
                (steps / "run").touch()
                t.see(
                    "simulated question has settled", "> draft alpha", "Enter to send"
                )
                t.key(" beta")
                t.see("> draft alpha beta")
                return
            if case == "inspect":
                t.key("C-p")
                t.see("Actions")
                t.key("/context", "Enter")
                t.see("Context and usage")
                (steps / "run").touch()
                t.key("Escape")
                t.see("> draft alpha", absent=["Context and usage"])
            if case in ("cancel", "queue", "steer"):
                (steps / "1").touch()
                t.see("checking expiration")
            if case in ("cancel", "stall"):
                rng = random.Random(seed)
                for _ in range(3):
                    t.resize(rng.randint(44, 79), rng.randint(14, 23))
                    t.key("Escape")
                    t.see("Esc again", "> draft alpha")
                    t.key("x")
                    t.see("> draft alphax", absent=["Esc again"])
                    t.key("BSpace")
                    t.see("> draft alpha")
                t.resize(90, 24)
                t.key("Escape")
                t.see("Esc again")
                t.key("Escape")
                t.see("Enter to send", "> draft alpha", absent=["Esc again"])
                (steps / "run").touch()
                t.key("Enter")
                t.see(
                    "Enter to send",
                    "Simulation continued"
                    if case == "stall"
                    else "Fixture review complete",
                )
                return
            if case in ("queue", "steer"):
                t.key("Enter")
                t.see("1 pending")
                if case == "queue":
                    t.key("second correction", "Enter")
                    t.see("2 pending")
                (steps / "run").touch()
                frame = t.see("Fixture review complete", "Enter to send")
                assert frame.count("Steering received") == (
                    2 if case == "queue" else 1
                ), frame
                assert frame.count("draft alpha") == 1
                if case == "queue":
                    assert frame.index("draft alpha") < frame.index("second correction")
                return
        (steps / "run").touch()
        if case in ("first", "resume"):
            first = t.see("The sample session expires", "Enter to send")
            assert "Ctrl+O details" not in first and "/attention" not in first, (
                "empty details or unread notice for a visible answer"
            )
            if case == "resume":
                t.key("C-d")
                t.wait_exit()
                (session,) = (cwd.parent / "sessions").glob("session_*")
                t = Terminal(command + ["--session", session.name], env, cwd, trace)
                restored = t.see("The sample session expires", "Enter to send")
                assert restored.count("The sample session expires") == 1, (
                    "duplicated answer on resume"
                )
            t.key("At the boundary?", "Enter")
            frame = t.see("At the boundary?", "Enter to send")
            if case == "first":
                assert frame.count("At exactly one hour") == 1
            else:
                # A new simulator starts at script turn one after restart.
                assert frame.count("The sample session expires") == 2
        elif case == "tools":
            t.see("Parallel fixture review complete", "Enter to send")
            if host != "expanded":
                t.key("C-o")
                # The inline panel can span multiple writes. Wait for its
                # footer before counting output rows in the captured frame.
                ready = "Esc close" if host == "inline" else "Enter to send"
                frame = t.see("unit checks", "integration checks", ready)
                assert frame.count("stdout:") == 2, (
                    "command labels alone are not output"
                )
                t.key("C-o")
                t.see("Enter to send", absent=["unit checks", "integration checks"])
        elif case == "recover":
            t.see("Simulated", "Enter to send", absent=["administrator", "sign-in"])
            t.key("Try again", "Enter")
            t.see("simulated provider is available again", "Enter to send")
        elif case == "inspect":
            t.see("Fixture review complete", "Enter to send", "> draft alpha")
        elif case == "background":
            t.see("Inspect background work", "Enter to send")
            t.key("/tasks", "Enter")
            t.see("Task inspector")
            t.key("Escape")
            t.see("Enter to send", absent=["Task inspector"])
            t.key("Next", "Enter")
            t.see("Simulation continued", "Enter to send")
    finally:
        t.close()


def editor_case(command, env, cwd, trace, case, version):
    a = Editor(command, env, cwd, trace)
    try:
        a.connect(cwd, version)

        def turn(request, prompt, stop="end_turn"):
            start = len(trace)
            a.prompt(prompt, request)
            if stop == "cancelled":
                a.until(lambda e: update(e).get("status") == "in_progress")
                if version == 1:
                    a.until(
                        lambda e: any(
                            "checking expiration"
                            in part.get("content", {}).get("text", "")
                            for part in update(e).get("content", [])
                            if isinstance(part, dict)
                        )
                    )
                a.send("session/cancel", {"sessionId": a.session})
            if version == 2:
                end = a.until(lambda e: update(e).get("state") == "idle")
                assert update(end)["stopReason"] == stop, update(end)
            else:
                result = a.response(request)["result"]
                assert result["stopReason"] == (
                    "end_turn" if stop == "error" else stop
                ), result
            received = [e["received"] for e in trace[start:] if "received" in e]
            updates = [update(e) for e in received]
            if version == 2:
                (receipt,) = [
                    e["result"]["messageId"] for e in received if e.get("id") == request
                ]
                assert [
                    u["messageId"]
                    for u in updates
                    if u.get("sessionUpdate") == "user_message"
                ] == [receipt]
                assert [
                    u["state"]
                    for u in updates
                    if u.get("sessionUpdate") == "state_update"
                ] == ["running", "idle"]
            if case in ("tools", "inspect"):
                starts = [
                    u["toolCallId"] for u in updates if u.get("status") == "in_progress"
                ]
                ends = [
                    u["toolCallId"] for u in updates if u.get("status") == "completed"
                ]
                assert len(set(starts)) == len(starts) == (
                    2 if case == "tools" else 1
                ) and sorted(starts) == sorted(ends)
                if case == "tools":
                    commands = {
                        u["toolCallId"]: u["rawInput"]["command"]
                        for u in updates
                        if u.get("status") == "in_progress"
                    }
                    terminals = {
                        u["terminalId"]: base64.b64decode(u["output"]["data"]).decode()
                        for u in updates
                        if u.get("sessionUpdate") == "terminal_update" and "output" in u
                    }
                    for u in updates:
                        if u.get("status") == "completed":
                            command = commands[u["toolCallId"]]
                            expected = (
                                "unit checks"
                                if "unit checks" in command
                                else "integration checks"
                            )
                            if version == 2:
                                terminal = u["content"][0]["terminalId"]
                                assert terminal == u["toolCallId"]
                                output = terminals[terminal]
                                assert expected not in str(u["content"])
                            else:
                                output = u["content"][0]["content"]["text"]
                            assert output.splitlines().count(expected) == 1, (
                                command,
                                output,
                            )
            return "".join(
                u["content"]["text"]
                for u in updates
                if u.get("sessionUpdate") == "agent_message_chunk"
            )

        def update(event):
            return event.get("params", {}).get("update", {})

        if case == "queue":
            # Duplicate delivery on a busy connection must give both callers the
            # same durable receipt and create just one echo.
            a.prompt("Check expiry", 2)
            a.until(lambda e: update(e).get("status") == "in_progress")
            for request in (3, 4):
                a.prompt("Also test renewal", request, idempotencyKey="held")
            a.until(lambda e: e.get("id") == 4)
            a.until(lambda e: update(e).get("state") == "idle")
            received = [e["received"] for e in trace if "received" in e]
            ids = [e["result"]["messageId"] for e in received if e.get("id") in (3, 4)]
            assert len(ids) == 2 and len(set(ids)) == 1, ids
            echoes = [
                update(e)["messageId"]
                for e in received
                if update(e).get("sessionUpdate") == "user_message"
            ]
            assert echoes.count(ids[0]) == 1, echoes
            return
        text = turn(
            2,
            "Check expiry",
            {"cancel": "cancelled", "recover": "error"}.get(case, "end_turn"),
        )
        if case == "first":
            assert text.count("The sample session expires") == 1
            assert "At exactly one hour" in turn(3, "At the boundary?")
        elif case == "resume":
            assert text.count("The sample session expires") == 1
            session = a.session
            a.close()
            start = len(trace)
            a = Editor(command, env, cwd, trace)
            a.connect(cwd, version, session)
            updates = [update(e["received"]) for e in trace[start:] if "received" in e]
            history = "".join(
                u["content"]["text"]
                for u in updates
                if u.get("sessionUpdate")
                in ("user_message_chunk", "agent_message_chunk")
            )
            assert (
                history.count("Check expiry")
                == history.count("The sample session expires")
                == 1
            ), history
            if version == 2:
                kinds = [u.get("sessionUpdate") for u in updates]
                assert kinds.index("replay_complete") < kinds.index("state_update")
            assert "The sample session expires" in turn(3, "Check again")
        elif case == "inspect":
            assert text.count("Fixture review complete") == 1
        elif case == "recover":
            assert (
                text.count("Simulated") == 1
                and "credentials" not in text
                and "turn error:" not in text
            ), text
            assert "available again" in turn(3, "Try again")
        elif case == "cancel":
            assert "Fixture review complete" in turn(3, "Continue")
        elif case == "question":
            assert "simulated question has settled" in text
        elif case == "tools":
            assert text.count("Parallel fixture review complete") == 1
        elif case == "background":
            assert "Inspect background work" in text
            assert "Simulation continued" in turn(3, "Next")
    finally:
        a.close()


def cli_case(command, env, cwd, trace, case):
    def run(prompt, stdin=""):
        result = subprocess.run(
            [*command, "-p", prompt, "--trajectory-out", "trace.json"],
            cwd=cwd,
            env=env,
            text=True,
            input=stdin,
            capture_output=True,
            timeout=TIMEOUT,
            check=False,
        )
        trace.append(
            {
                "cli": {
                    "prompt": prompt,
                    "stdin": stdin,
                    "exit": result.returncode,
                    "stdout": result.stdout,
                    "stderr": result.stderr,
                }
            }
        )
        return result

    if case == "first":
        piped = run("-", "Review the boundary\nInclude expiry")
        assert piped.returncode == 0 and piped.stdout.startswith(
            "The sample session expires"
        )
        assert "Review the boundary" in (cwd / "trace.json").read_text()
        empty = run("-", "   \n")
        assert empty.returncode and not empty.stdout and "empty" in empty.stderr
    elif case == "recover":
        failed = run("Review expiry")
        assert failed.returncode and not failed.stdout and "Simulated" in failed.stderr
        assert "credentials" not in failed.stderr and "/provider" not in failed.stderr
    elif case == "tools":
        result = run("Check both")
        assert (
            result.returncode == 0
            and result.stdout.strip() == "Parallel fixture review complete."
        )
        assert not result.stderr


def main():
    if not __debug__:
        raise RuntimeError("Journey assertions require Python without -O")
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary", type=Path, default=Path("target/debug/yolop"))
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--seed", type=int, default=1)
    p.add_argument(
        "--hosts",
        nargs="+",
        choices=["fullscreen", "inline", "expanded", "light", "acp1", "acp2", "cli"],
        default=["fullscreen", "inline", "expanded", "light", "acp1", "acp2", "cli"],
    )
    p.add_argument("--cases", nargs="+", choices=JOURNEYS, default=list(JOURNEYS))
    args = p.parse_args()
    if (
        not args.binary.is_file()
        or not shutil.which("tmux")
        and any(h in ("inline", "fullscreen", "expanded", "light") for h in args.hosts)
    ):
        p.error("Build Yolop first and install tmux for terminal runs")
    args.out.mkdir(exist_ok=True, parents=True, mode=0o700)
    failed = 0
    for host in args.hosts:
        for case in args.cases:
            if host == "cli" and case not in ("first", "recover", "tools"):
                continue
            if host.startswith("acp") and (
                case in ("steer", "stall") or (case == "queue" and host == "acp1")
            ):
                print(host, case, "outside this adapter's coverage")
                continue
            trace = []
            result = {"host": host, "case": case, "seed": args.seed, "trace": trace}
            try:
                with sandbox(
                    args.binary.resolve(), JOURNEYS[case][0], args.seed
                ) as fixture:
                    if host == "cli":
                        cli_case(*fixture, trace, case)
                    elif host.startswith("acp"):
                        editor_case(*fixture, trace, case, int(host[-1]))
                    else:
                        terminal_case(*fixture, trace, case, host, args.seed)
            except (
                AssertionError,
                OSError,
                ValueError,
                KeyError,
                IndexError,
                subprocess.SubprocessError,
            ) as exc:
                result["failure"] = repr(exc)
                failed += 1
            print(host, case, result.get("failure", "pass"), flush=True)
            (args.out / f"{host}-{case}-{args.seed}.json").write_text(
                json.dumps(result, indent=2)
            )
    return int(failed > 0)


if __name__ == "__main__":
    raise SystemExit(main())
