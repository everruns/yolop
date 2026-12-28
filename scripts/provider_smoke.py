"""Exercise saved menu changes and ACP setup against a loopback model.

Run from the repository root after cargo build. The model only chooses
between two fixed calls. Check changes through a separate CLI process.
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
def profile():
    binary = Path("target/debug/yolop").resolve()
    with (
        ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server,
        sandbox(binary, "conversation", 1) as (_, env, cwd),
    ):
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
    with profile() as (command, env, cwd, path, endpoint):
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


def first_acp():
    import re
    import urllib.parse
    import urllib.request

    with profile() as (command, env, cwd, path, endpoint):
        trace = []
        a = Editor(command, env, cwd, trace)
        try:
            a.send("initialize", {"protocolVersion": 1, "clientCapabilities": {}}, 0)
            assert "local_setup_page" in [
                m["id"] for m in a.response(0)["result"]["authMethods"]
            ]
            a.send("session/new", {"cwd": str(cwd), "mcpServers": []}, 1)
            a.session = a.response(1)["result"]["sessionId"]
            pattern = re.compile(r"http://127\.0\.0\.1:\d+/setup\?t=[\w-]+")
            if not pattern.search(json.dumps(trace)):
                a.until(lambda event: pattern.search(json.dumps(event)))
            url = pattern.search(json.dumps(trace))[0]
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            with opener.open(url, timeout=10) as page:
                assert b'name="provider"' in page.read()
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
            assert b"not-a-real-key" not in result
            assert endpoint in path.read_text()
            # The page changes defaults. Open sessions have an independent
            # model selection. Exercise that handshake before claiming success.
            a.prompt("/model add custom/fixture", 4)
            assert "result" in a.response(4)
            a.send(
                "session/set_config_option",
                {
                    "sessionId": a.session,
                    "configId": "model",
                    "value": "custom:fixture",
                },
                5,
            )
            assert "result" in a.response(5)
            start = len(trace)
            a.prompt("Hello", 6)
            assert a.response(6)["result"]["stopReason"] == "end_turn"
            updates = (
                event.get("received", {}).get("params", {}).get("update", {})
                for event in trace[start:]
            )
            text = "".join(
                update["content"]["text"]
                for update in updates
                if update.get("sessionUpdate") == "agent_message_chunk"
            )
            assert "Connected to the fixture." in text
            print("ACP selection and first reply verified.")
            a.prompt("/logout custom", 3)
            assert "result" in a.response(3)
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
        "first-acp",
    ]:
        if h == "first-acp":
            first_acp()
        else:
            execute(h)
