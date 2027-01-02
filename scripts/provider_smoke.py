"""Exercise saved menu changes and ACP setup against a loopback model.

Run from the repository root after cargo build. Menu checks use two fixed
tool calls. The restart and catalog checks verify requests and streamed replies.
"""

import json
import os
import subprocess
import sys
import threading
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from interaction_lab import Editor, Terminal, sandbox

ADD = "Please add openrouter/vendor/demo:free to my model menu."
REMOVE = "Please remove openrouter/vendor/demo:free from my model menu."
COMMANDS = {
    ADD: "yolop config models add openrouter vendor/demo:free",
    REMOVE: "yolop config models rm openrouter/vendor/demo:free",
}


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, data, kind="application/json"):
        body = data.encode()
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.reply(
            json.dumps(
                {
                    "object": "list",
                    "data": [
                        {
                            "id": "fixture",
                            "object": "model",
                            "owned_by": "local",
                            "created": 1,
                        }
                    ],
                }
            )
        )

    def do_POST(self):
        size = int(self.headers.get("Content-Length", 0))
        if not 0 < size <= 8 * 1024 * 1024:
            self.send_error(413)
            return
        req = json.loads(self.rfile.read(size))
        if self.server.requests is not None:
            self.server.requests.append(req)
        history = req["messages"]
        last = next(
            (
                i
                for i in reversed(range(len(history)))
                if history[i]["role"] == "user"
                and any(q in str(history[i]["content"]) for q in COMMANDS)
            ),
            None,
        )
        message = {"role": "assistant"}
        reason = "stop"
        if req.get("response_format") or not req.get("tools"):
            message["content"] = json.dumps(
                {"state": "achieved", "reason": "Command finished."}
            )
        elif last is not None and any(m["role"] == "tool" for m in history[last + 1 :]):
            message["content"] = "Menu operation finished."
        else:
            prompt = str(history[last]["content"]) if last is not None else ""
            command = next((c for q, c in COMMANDS.items() if q in prompt), None)
            if command is None:
                message["content"] = "Connected to the fixture."
            else:
                reason = "tool_calls"
                message["tool_calls"] = [
                    {
                        "index": 0,
                        "id": "call_" + str(len(history)),
                        "type": "function",
                        "function": {
                            "name": "bash",
                            "arguments": json.dumps({"command": command}),
                        },
                    }
                ]
        base = {
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "fixture",
        }
        if not req.get("stream"):
            return self.reply(
                json.dumps(
                    dict(
                        base,
                        object="chat.completion",
                        choices=[
                            {"index": 0, "message": message, "finish_reason": reason}
                        ],
                    )
                )
            )

        def chunk(delta, finish):
            return (
                "data: "
                + json.dumps(
                    dict(
                        base,
                        choices=[{"index": 0, "delta": delta, "finish_reason": finish}],
                    )
                )
                + "\n\n"
            )

        self.reply(
            chunk(message, None) + chunk({}, reason) + "data: [DONE]\n\n",
            "text/event-stream",
        )


@contextmanager
def profile(handler=Fixture, requests=None):
    binary = Path("target/debug/yolop").resolve()
    with (
        ThreadingHTTPServer(("127.0.0.1", 0), handler) as server,
        sandbox(binary, "conversation", 1) as (_, env, cwd),
    ):
        server.requests = requests
        threading.Thread(target=server.serve_forever, daemon=True).start()
        env["PATH"] = str(binary.parent) + os.pathsep + env["PATH"]
        config = cwd.parent / "cfg"
        config.mkdir()
        env["YOLOP_CONFIG_DIR"] = str(config)
        path = config / "settings.toml"
        try:
            yield (
                [str(binary)],
                env,
                cwd,
                path,
                f"http://127.0.0.1:{server.server_port}/v1",
            )
        finally:
            server.shutdown()


def execute(host):
    trace = []
    requests = []

    class TrackedFixture(Fixture):
        def do_GET(self):
            requests.append({"GET": self.path})
            super().do_GET()

    with profile(TrackedFixture, requests) as (command, env, cwd, path, endpoint):
        path.write_text(
            f'default_provider = "custom"\n[base_urls]\ncustom = "{endpoint}"\n'
            '[default_models]\ncustom = "fixture"\n'
        )
        client = None
        try:
            if host == "acp":
                client = Editor(command, env, cwd, trace)
                client.send(
                    "initialize", {"protocolVersion": 1, "clientCapabilities": {}}, 0
                )
                client.response(0)
                client.send("session/new", {"cwd": str(cwd), "mcpServers": []}, 1)
                client.session = client.response(1)["result"]["sessionId"]
            elif host != "cli":
                flags = {
                    "fullscreen": [],
                    "inline": ["--inline"],
                    "light": ["--theme", "light"],
                }[host]
                client = Terminal(command + flags, env, cwd, trace)
                client.see("Enter to send", "fixture")
            assert not requests, requests
            for i, prompt in enumerate((ADD, REMOVE), 2):
                if host == "cli":
                    out = subprocess.run(
                        command + ["-p", prompt],
                        check=True,
                        env=env,
                        cwd=cwd,
                        timeout=40,
                        capture_output=True,
                        text=True,
                    )
                    assert (
                        out.returncode == 0 and "Menu operation finished." in out.stdout
                    ), out
                elif host == "acp":
                    client.prompt(prompt, i)
                    assert client.response(i)["result"]["stopReason"] == "end_turn"
                else:
                    client.key(prompt, "Enter")
                    client.see(prompt, "Menu operation finished.", "Enter to send")
                menu = subprocess.check_output(
                    command + ["config", "models", "list"],
                    env=env,
                    cwd=cwd,
                    timeout=10,
                    text=True,
                )
                assert ("openrouter/vendor/demo:free" in menu) == (prompt == ADD), menu
                print(host, prompt, "verified from a fresh process", flush=True)
        finally:
            if client:
                client.close()


MUSE = "meta/muse-spark-1.3-contributor"


class RouterFixture(Fixture):
    """Echo a different challenge on each turn so replay cannot count as a reply."""

    def do_GET(self):
        # The gateway can route Muse even though discovery omits it.
        self.server.requests.append({"GET": self.path})
        self.reply(json.dumps({"data": [{"id": "other/model", "name": "Other"}]}))

    def do_POST(self):
        size = int(self.headers.get("Content-Length", 0))
        if self.path != "/v1/responses" or not 0 < size <= 8 * 1024 * 1024:
            self.server.requests.append({"unexpected POST": self.path})
            self.send_error(400)
            return
        request = json.loads(self.rfile.read(size))
        self.server.requests.append(request)
        if request.get("model") != MUSE:
            self.send_error(400)
            return
        body = str(request.get("input"))
        if "denied challenge" in body and "second challenge" not in body:
            self.send_error(403, "denied")
            return
        text = "second receipt" if "second challenge" in body else "first receipt"
        if "in_progress" in str(request) and "achieved" in str(request):
            text = json.dumps({"state": "achieved", "reason": "Answered."})
        events = [
            {"type": "response.output_text.delta", "delta": text},
            {
                "type": "response.completed",
                "response": {
                    "id": "resp_test", "object": "response", "status": "completed",
                    "created_at": 0, "model": MUSE, "output": [],
                },
            },
        ]
        self.reply(
            "".join(f"data: {json.dumps(event)}\n\n" for event in events),
            "text/event-stream",
        )


def catalog_recovery(host):
    """The catalog omits a routable ID. A denied turn must leave controls usable."""
    print(f"{host} catalog recovery", flush=True)
    requests = []
    trace = []
    with profile(RouterFixture, requests) as (command, env, cwd, path, endpoint):
        env.update(OPENROUTER_BASE_URL=endpoint, OPENROUTER_API_KEY="fixture")
        path.write_text(
            'default_provider = "openrouter"\n'
            f'[default_models]\nopenrouter = "{MUSE}"\n'
            f'[[models]]\nprovider = "openrouter"\nmodel = "{MUSE}"\n'
        )
        client = None

        def interact(message, number):
            if host == "cli":
                if message == "/model":
                    args = ["config", "models", "list"]
                elif message == "/provider":
                    args = ["config", "model", "show"]
                else:
                    # Check both an explicit id and the saved default.
                    args = ["-p", message]
                    if message == "denied challenge":
                        args = [
                            "-m", f"openrouter/{MUSE}", "--reasoning-effort", "medium", *args
                        ]
                result = subprocess.run(
                    command + args, env=env, cwd=cwd, timeout=40,
                    capture_output=True, text=True,
                )
                assert (result.returncode != 0) == (message == "denied challenge"), result
                return result.stdout + result.stderr
            if host.startswith("acp"):
                start = len(trace)
                client.prompt(message, number)
                response = client.response(number)
                if message != "denied challenge":
                    assert "result" in response, response
                if host == "acp2" and "result" in response:
                    client.until(
                        lambda e: e.get("params", {}).get("update", {}).get("state") == "idle"
                    )
                return str([e["received"] for e in trace[start:] if "received" in e])
            client.key(message, "Enter")
            if message.startswith("/"):
                title = "Browse all models" if message == "/model" else "Set Up Yolop"
                frame = client.see(title)
                # Confirm the favorite, then open and dismiss provider setup.
                client.key("Enter" if message == "/model" else "Escape")
                client.see("Enter to send", absent=(title,))
                return frame
            expected = "403" if message == "denied challenge" else "second receipt"
            return client.see(expected, "Enter to send")

        def controls(number):
            before = len(requests)
            menu = interact("/model", number)
            assert MUSE in menu, menu
            setup = interact("/provider", number + 1)
            assert "openrouter" in setup.lower(), setup
            if host.startswith("acp"):
                import re
                import urllib.request

                # A connected provider must not turn /setup into an OAuth prompt.
                opened = interact("/setup", 100 + number)
                url = re.search(r"http://127\.0\.0\.1:\d+/setup\?t=[A-Za-z0-9]{33}", opened)
                assert url, opened
                assert "setup ui" in interact("/setup help", 110 + number)
                opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
                with opener.open(url[0], timeout=10) as response:
                    page = response.read().decode()
                assert "<h1>Settings</h1>" in page and "Manage OpenRouter" in page
                if number == 5:
                    assert "A turn failed with " + MUSE in page and "Inspect OpenRouter" in page
                with opener.open(url[0], b"operation=done", timeout=10) as response:
                    assert b"Setup closed" in response.read()
            if isinstance(client, Terminal):
                client.key("/effort medium", "Enter")
                client.see("Select Reasoning Effort")
                client.key("Enter")
                client.see(
                    "Enter to send", "effort medium", absent=("Select Reasoning Effort",)
                )
            assert len(requests) == before, requests[before:]

        def turn(message, number, expected):
            before = len(requests)
            result = interact(message, number)
            assert expected in result, result
            sent = requests[before:]
            assert sent and all(r.get("model") == MUSE for r in sent), sent
            assert message in str(sent[0]["input"]), sent

        try:
            if host.startswith("acp"):
                client = Editor(command, env, cwd, trace)
                client.connect(cwd, int(host[-1]), allow_auth=True)
            elif host != "cli":
                flags = {
                    "fullscreen": [], "light": ["--theme", "light"],
                    "inline": ["--inline"], "expanded": ["--no-compact-work"],
                }[host]
                client = Terminal(command + flags, env, cwd, trace)
                client.resize(125, 36)
                client.see("Enter to send")
            controls(2)
            assert not requests, requests
            turn("denied challenge", 4, "403")
            controls(5)
            turn("second challenge", 7, "second receipt")
        except Exception:
            if trace and "frame" in trace[-1]:
                print(trace[-1]["frame"])
            raise
        finally:
            if client:
                client.close()


def restart_acp(version, scenario):
    """Cold-load by ID after losing Codex and verify the first prompt."""
    print(f"ACP v{version} restart: {scenario}", flush=True)
    requests = []
    with profile(RouterFixture, requests) as (command, env, cwd, path, endpoint):
        path.write_text(
            'default_provider = "codex"\n'
            '[[models]]\nprovider = "codex"\nmodel = "gpt-5.4"\n'
            f'[[models]]\nprovider = "openrouter"\nmodel = "{MUSE}"\n'
        )
        env.update(OPENROUTER_API_KEY="fixture", OPENROUTER_BASE_URL=endpoint)

        def model(response):
            return next(
                opt["currentValue"]
                for opt in response["configOptions"]
                if opt["category"] == "model"
            )

        def update(event):
            return event.get("params", {}).get("update", {})

        def menu(event):
            return update(event).get("availableCommands")

        session = None
        # Paseo cannot reapply its picker until load succeeds. Codex may
        # be either the immutable agent default or a later session override.
        phases = {
            "saved-router": ("first", "second"),
            "codex-default": ("create", "first", "second"),
            "codex-override": ("create", "override", "first", "second"),
        }[scenario]
        for phase in phases:
            requests.clear()
            trace = []
            launch = env.copy()
            args = command.copy()
            if session is None or phase == "override":
                launch["CODEX_ACCESS_TOKEN"] = "fixture"
            if scenario == "codex-override" and phase == "create":
                args += ["--provider", "openrouter", "--model", MUSE]
            if phase == "override":
                args += ["--provider", "codex", "--model", "gpt-5.4"]
            a = Editor(args, launch, cwd, trace)
            try:
                result = a.connect(cwd, version, session, allow_auth=True)
                assert not requests, requests
                if session is None:
                    expected = "openrouter:" if scenario == "codex-override" else "codex:"
                    assert model(result).startswith(expected), model(result)
                    session = a.session
                    if phase == "create":
                        continue
                elif phase == "override":
                    assert model(result) == "codex:gpt-5.4", model(result)
                    continue
                else:
                    commands = result.get("availableCommands")
                    if version == 1:
                        seen = (menu(e["received"]) for e in trace if "received" in e)
                        commands = next(filter(None, seen), None) or menu(a.until(menu))
                    assert any(c.get("name") == "provider" for c in commands), commands
                    if phase == "second":
                        assert "first receipt" in str(trace), "missing history"
                if phase == "first" and scenario != "saved-router":
                    assert model(result) == "setup", "silently changed providers"
                    assert not requests
                if phase == "first":
                    params = dict(
                        sessionId=session, configId="model", value=f"openrouter:{MUSE}"
                    )
                    if version == 2:
                        params["type"] = "id"
                    a.send("session/set_config_option", params, 2)
                    selected = a.response(2)
                    assert "result" in selected, selected
                    result = selected["result"]
                assert model(result) == f"openrouter:{MUSE}", model(result)
                # Paseo restores the picker before exposing slash commands.
                # Neither restoring the picker nor listing models needs a catalog.
                if phase == "first":
                    params.update(configId="reasoning_effort", value="medium")
                    a.send("session/set_config_option", params, 7)
                    effort = a.response(7)
                    assert "result" in effort, effort
                start = len(trace)
                a.prompt("/model", 8)
                listed = a.response(8)["result"]
                if version == 2:
                    assert listed.get("messageId")
                    listed = update(a.until(lambda e: update(e).get("state") == "idle"))
                assert listed["stopReason"] == "end_turn"
                assert MUSE in str(trace[start:]), trace[start:]
                assert not requests, requests
                start = len(trace)
                a.prompt(f"{phase} challenge", 3)
                response = a.response(3)["result"]
                if version == 2:
                    assert response.get("messageId")
                    response = update(a.until(lambda e: update(e).get("state") == "idle"))
                assert response["stopReason"] == "end_turn", response
                assert requests and all(r.get("model") == MUSE for r in requests)
                assert f"{phase} challenge" in str(requests[0]["input"])
                replies = [
                    update(e["received"]) for e in trace[start:] if "received" in e
                ]
                assert f"{phase} receipt" in str(replies), replies
                assert "turn failed" not in str(replies), replies
                print(f"ACP v{version} {phase} turn verified on {MUSE}", flush=True)
            finally:
                a.close()

        # T3 validates its saved choice against the resumed menu before /setup.
        if scenario == "saved-router":
            path.write_text('default_provider = "codex"\n')
            requests.clear()
            launch = env.copy()
            del launch["OPENROUTER_API_KEY"]
            for _ in range(2):
                a = Editor(command, launch, cwd, [])
                try:
                    result = a.connect(cwd, version, session, allow_auth=True)
                    assert model(result) == "setup", result
                    assert_disconnected_muse(result)
                    assert not requests, requests
                finally:
                    a.close()

        # A saved hosted model must not defeat an explicit local launch.
        requests.clear()
        a = Editor(command + ["--provider", "llmsim"], env, cwd, [])
        try:
            result = a.connect(cwd, version, session, allow_auth=True)
            assert model(result).startswith("llmsim:"), model(result)
            assert not requests
        finally:
            a.close()


def assert_disconnected_muse(result):
    picker = next(o for o in result["configOptions"] if o["category"] == "model")
    assert any(
        choice["value"] == f"openrouter:{MUSE}" and "sign in" in choice["name"]
        for choice in picker["options"]
    ), picker


def native_auth(version):
    """Authenticate before session/new, as an editor with terminal auth would."""
    trace = []
    token = "hidden-fixture-key"
    with profile() as (command, env, cwd, path, _):
        client = Editor(command, env, cwd, trace)

        def request(method, params, number):
            client.send(method, params, number)
            return client.response(number)

        def update(state):
            event = client.until(lambda e: e.get("method") == "auth/status_update")
            assert event["params"]["state"] == state, event
            return event["params"]

        try:
            if version == 1:
                params = {"clientCapabilities": {"auth": {"terminal": True}}}
                caps, login, key = "agentCapabilities", "authenticate", "id"
            else:
                params = {"info": {"name": "lab", "version": "1"},
                          "capabilities": {"auth": {"terminal": {}}}}
                caps, login, key = "capabilities", "auth/login", "methodId"
            params["protocolVersion"] = version
            # Ordinary command terminals (as advertised by Paseo) do not imply
            # login terminals. Simulations must never offer to store credentials.
            for simulated in (False, True):
                args = ["--simulate", "conversation"] if simulated else []
                probe = Editor(command + args, env, cwd, [])
                try:
                    options = dict(params)
                    if not simulated:
                        if version == 1:
                            options["clientCapabilities"] = {"terminal": True}
                        else:
                            options["capabilities"] = {}
                    probe.send("initialize", options, 0)
                    advertised = probe.response(0)["result"].get("authMethods", [])
                    assert bool(advertised) != simulated
                    assert all(m.get("type") != "terminal" for m in advertised)
                    probe.send("auth/status", {}, 1)
                    expected = "not_required" if simulated else "unauthenticated"
                    assert probe.response(1)["result"]["state"] == expected
                finally:
                    probe.close()
            init = request("initialize", params, 0)["result"]
            assert "status" in init[caps]["auth"], init
            methods = {m[key]: m for m in init["authMethods"]}
            terminal = methods["terminal_login"]
            assert terminal["type"] == "terminal" and not terminal.get("env")
            assert "codex_browser" in methods and "local_setup_page" in methods
            assert request("auth/status", {}, 1)["result"]["state"] == "unauthenticated"
            assert request(login, {"methodId": "terminal_login"}, 2)["error"]["code"] == -32602
            assert not path.exists() or token not in path.read_text()

            # Preserve --acp and append exactly what the agent advertised.
            wrapper = ['sh', '-c', '"$@"; echo "exit=$?"; read done', 'login']
            for cancel in (True, False):
                terminal_ui = Terminal(
                    wrapper + command + ["--acp", *terminal["args"]], env, cwd, []
                )
                try:
                    terminal_ui.see("Connect a provider", absent=("llmsim",))
                    terminal_ui.key("anthropic", "Enter")
                    terminal_ui.see("Enter API key for anthropic")
                    terminal_ui.key(token, "C-c" if cancel else "Enter")
                    if cancel:
                        terminal_ui.see("exit=1", absent=(token,))
                        assert not path.exists() or token not in path.read_text()
                    else:
                        terminal_ui.see("exit=0", absent=(token,))
                finally:
                    terminal_ui.close()
            assert token in path.read_text()
            status = update("authenticated")
            assert any(a["label"] == "anthropic" and a["active"] for a in status["accounts"])
            assert request("auth/status", {}, 3)["result"] == status
            session = request("session/new", {"cwd": str(cwd), "mcpServers": []}, 4)["result"]
            model = next(o for o in session["configOptions"] if o["category"] == "model")
            assert model["currentValue"].startswith("anthropic:"), model
            subprocess.run(command + ["setup", "logout", "anthropic"], cwd=cwd, env=env,
                           check=True, timeout=10, capture_output=True)
            update("unauthenticated")
            # Reconnect from another terminal while the editor is stuck on a
            # provider that lost its credentials. No retry or new chat needed.
            path.write_text('default_provider = "codex"\n')
            waiting = request("session/new", {"cwd": str(cwd), "mcpServers": []}, 6)["result"]
            assert "Connect a provider" in str(waiting)
            path.write_text(
                'default_provider = "anthropic"\n[tokens]\n'
                f'anthropic = "{token}"\nopenrouter = "other-fixture-key"\n'
            )
            update("authenticated")
            client.until(lambda event: (
                event.get("params", {}).get("sessionId") == waiting["sessionId"]
                and "config_option_update" in str(event)
                and "anthropic:" in str(event)
            ))
            # Protocol logout targets the default and leaves unrelated keys alone.
            if version == 1:
                assert "logout" in init[caps]["auth"]
            logout = "logout" if version == 1 else "auth/logout"
            assert "result" in request(logout, {}, 5)
            assert token not in path.read_text() and "other-fixture-key" in path.read_text()
            assert token not in str(trace) and "other-fixture-key" not in str(trace)
            print(f"ACP v{version} terminal login, cancellation, status and logout passed.", flush=True)
        finally:
            client.close()


def disconnected_picker(version):
    """A client may require exact picker acknowledgement before sending /setup."""
    import re
    import urllib.request

    requests = []
    with profile(RouterFixture, requests) as (command, env, cwd, path, endpoint):
        env["OPENROUTER_BASE_URL"] = endpoint
        path.write_text(
            'default_provider = "codex"\n'
            f'[[models]]\nprovider = "openrouter"\nmodel = "{MUSE}"\n'
        )
        trace = []
        client = Editor(command, env, cwd, trace)
        model = f"openrouter:{MUSE}"

        def option(result, key):
            category = "model" if key == "model" else "thought_level"
            return next(o for o in result["configOptions"] if o["category"] == category)

        def select(key, value, number):
            params = dict(sessionId=client.session, configId=key, value=value)
            if version == 2:
                params["type"] = "id"
            client.send("session/set_config_option", params, number)
            result = client.response(number)["result"]
            assert option(result, key)["currentValue"] == value, result
            assert option(result, "model")["currentValue"] == model, result

        try:
            initial = client.connect(cwd, version, allow_auth=True)
            assert_disconnected_muse(initial)
            for number, command_text in [(2, "/setup"), (5, "/setup ui")]:
                select("model", model, number)
                select("reasoning_effort", "medium", number + 1)
                client.prompt(command_text, number + 2)
                if version == 2:
                    assert "result" in client.response(number + 2)
                link = client.until(lambda event: "Open local setup: " in str(event))
                url = re.search(r"http://127\.0\.0\.1:\d+/setup\?t=[\w-]+", str(link))[0]
                opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
                with opener.open(url, b"operation=done", timeout=10) as page:
                    assert b"Setup closed" in page.read()
                if version == 1:
                    assert "result" in client.response(number + 2)
                else:
                    client.until(lambda e: e.get("params", {}).get("update", {}).get("state") == "idle")
            start = len(trace)
            client.prompt("Hold this draft", 8)
            assert "result" in client.response(8)
            if version == 2:
                client.until(lambda e: e.get("params", {}).get("update", {}).get("state") == "idle")
            assert "/send" in str(trace[start:])
            assert not requests, requests
            print(f"ACP v{version} disconnected picker and both setup commands passed.", flush=True)
        finally:
            client.close()


def first_cli():
    """Configure the first provider through the actual CLI, then start fresh processes."""
    import re
    import select
    import urllib.parse
    import urllib.request

    requests = []
    with profile(Fixture, requests) as (cmd, env, cwd, path, endpoint):
        def run(*args):
            return subprocess.run(
                cmd + list(args), env=env, cwd=cwd, timeout=30,
                capture_output=True, check=True, text=True,
            ).stdout

        assert "provider=<unset>" in run("setup", "status")
        page = subprocess.Popen(
            cmd + ["setup", "ui"], env=env, cwd=cwd, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True,
        )
        try:
            assert select.select([page.stderr], [], [], 15)[0], "setup URL timeout"
            url = page.stderr.readline().strip().removeprefix("Open local setup: ")
            assert re.fullmatch(r"http://127\.0\.0\.1:\d+/setup\?t=[A-Za-z0-9]{33}", url)
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            fields = {"operation": "save", "provider": "custom", "model": "fixture",
                      "token": "fixture-only", "base_url": endpoint}
            with opener.open(url, urllib.parse.urlencode(fields).encode(), timeout=15) as response:
                assert response.status == 200
                assert b"fixture-only" not in response.read()
            with opener.open(url, timeout=10) as home:
                assert b"Manage Custom endpoint" in home.read()
            with opener.open(url, b"operation=done", timeout=10) as closed:
                assert b"Setup closed" in closed.read()
            stdout, stderr = page.communicate(timeout=15)
            assert page.returncode == 0 and "fixture-only" not in stdout + stderr
        finally:
            if page.poll() is None:
                page.kill()
            page.wait()
        assert "provider=custom" in run("setup", "status")
        assert not requests, requests
        assert "Connected to the fixture." in run("-p", "First CLI challenge")
        assert "First CLI challenge" in str(requests[0]["messages"])
        count = len(requests)
        run("setup", "logout", "custom")
        assert "provider=<unset>" in run("setup", "status")
        assert all(value not in path.read_text() for value in ("fixture-only", endpoint))
        assert len(requests) == count
        print("CLI first setup, delivery and logout verified.", flush=True)


def first_acp(version):
    import re
    import urllib.parse
    import urllib.request

    requests = []
    with profile(requests=requests) as (command, env, cwd, path, endpoint):
        trace = []
        a = Editor(command, env, cwd, trace)
        def prompt(text, request):
            start = len(trace)
            a.prompt(text, request)
            response = a.response(request)["result"]
            if version == 2:
                assert response.get("messageId")
                event = a.until(lambda e: e.get("params", {}).get("update", {}).get("state") == "idle")
                response = event["params"]["update"]
            assert response["stopReason"] == "end_turn", response
            return str(trace[start:])

        try:
            result = a.connect(cwd, version, allow_auth=True)
            assert "Connect a provider" in str(result)
            assert "llmsim" not in str(result)
            if version == 1:
                assert "local_setup_page" in str(trace)
            pattern = re.compile(r"http://127\.0\.0\.1:\d+/setup\?t=[\w-]+")
            if not pattern.search(json.dumps(trace)):
                a.until(lambda event: pattern.search(json.dumps(event)))
            url = pattern.search(json.dumps(trace))[0]
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            with opener.open(url, timeout=10) as page:
                html = page.read()
                assert b"How do you want to connect?" in html and b"llmsim" not in html
            assert "/send" in prompt("Hello from setup", 2)
            assert "llmsim" not in str(trace)
            assert "llmsim" not in prompt("/provider", 11)
            assert "llmsim" not in prompt("/model", 12)
            assert not requests
            print("Empty ACP profile offered a working setup page.", flush=True)

            def submit(**fields):
                data = urllib.parse.urlencode(fields).encode()
                with opener.open(url, data, timeout=15) as page:
                    return page.read()

            for op in ["add", "remove"]:
                submit(operation=op, target="openrouter/vendor/demo:free")
                assert ("vendor/demo:free" in path.read_text()) == (op == "add")
                print("Setup form", op, "verified", flush=True)
            result = submit(
                operation="save",
                provider="custom",
                model="fixture",
                token="not-a-real-key",
                base_url=endpoint,
            )
            assert b"not-a-real-key" not in result and b"Manage Custom endpoint" in result
            assert endpoint in path.read_text()
            # No test-side picker change. The page alone activates the model.
            a.until(lambda e: "custom:fixture" in str(e) and "currentValue" in str(e))
            assert not requests, "saving credentials sent the draft without consent"
            assert "Connected to the fixture." in prompt("/send", 6)
            assert "Hello from setup" in str(requests[0]["messages"])
            count = len(requests)
            assert "No unsent" in prompt("/send", 7)
            assert len(requests) == count
            print(f"ACP v{version} setup, automatic selection and draft delivery verified.", flush=True)
            prompt("/logout custom", 3)
            assert all(
                t not in path.read_text()
                for t in ["not-a-real-key", endpoint, 'default_provider = "custom"']
            )
            print("ACP logout cleared endpoint, credential and default.", flush=True)
        finally:
            a.close()


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run without -O to check assertions")
    for h in sys.argv[1:] or [
        "cli",
        "fullscreen",
        "light",
        "inline",
        "acp",
        "first-cli",
        "first-acp",
        "native-auth",
        "restart-acp",
        "catalog",
    ]:
        if h == "native-auth":
            for version in (1, 2):
                native_auth(version)
        elif h == "catalog":
            for host in ("cli", "fullscreen", "light", "inline", "expanded", "acp1", "acp2"):
                catalog_recovery(host)
        elif h == "restart-acp":
            for version in (1, 2):
                for scenario in ("saved-router", "codex-default", "codex-override"):
                    restart_acp(version, scenario)
        elif h == "first-cli":
            first_cli()
        elif h == "first-acp":
            for version in (1, 2):
                first_acp(version)
                disconnected_picker(version)
        else:
            execute(h)
