"""Drive both ChatGPT transports through the debug binary and a strict loopback server."""

import argparse
import json
import mmap
import secrets
import subprocess
from pathlib import Path
from urllib.parse import urlparse

from interaction_lab import sandbox
from provider_smoke import Editor, Fixture, Terminal, profile

MODEL = "gpt-5.4"
TOKEN = "yolop-loopback-fixture"
ERROR = "Missing required parameter: 'tools[1].description'."
HOSTS = ("cli", "fullscreen", "light", "inline", "acp1", "acp2")


def check_tools(tools, plan):
    assert tools, "no tools on coding turn"
    if plan:
        assert [t["type"] for t in tools] == ["web_search", "namespace"], [
            t["type"] for t in tools
        ]
        group = tools[1]
        assert group["name"] == "functions"
        assert (group.get("description") or "").strip(), ERROR
        tools = group["tools"]
    names = set()
    for tool in tools:
        name = tool["name"]
        assert name and name not in names, name
        names.add(name)
        assert tool["type"] == "function", name
        assert (tool.get("description") or "").strip(), name
        assert tool["parameters"]["type"] == "object", name
    assert "read_file" in names, names


class Responses(Fixture):
    def do_GET(self):
        self.server.requests.append(("unexpected GET", self.path))
        self.send_error(404)

    def reject(self, message):
        body = json.dumps(
            {"error": {"type": "invalid_request_error", "message": message}}
        ).encode()
        self.send_response(400)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        # Propagate server-thread failures to the runner, including requests
        # that the agent might retry or silently discard.
        try:
            self.respond()
        except (
            AssertionError,
            KeyError,
            ValueError,
            TypeError,
            IndexError,
            AttributeError,
        ) as error:
            self.server.requests.append(("invalid", repr(error)))
            self.reject(str(error))

    def respond(self):
        assert self.path == "/v1/responses", self.path
        size = int(self.headers["Content-Length"])
        assert 0 < size < 8 * 1024 * 1024
        body = json.loads(self.rfile.read(size))
        assert self.headers["Authorization"] == f"Bearer {TOKEN}"
        assert self.headers.get("ChatGPT-Account-Id") == (
            None if self.plan else "account_test"
        )
        if not self.plan:
            assert self.headers["session_id"] and self.headers["originator"] == "yolop"
        assert body["model"] == MODEL, body["model"]
        assert body["store"] is False and body["stream"] is True
        assert "metadata" not in body
        history = body["input"]
        if (
            not body.get("tools")
            and "in_progress" in str(body)
            and "achieved" in str(body)
        ):
            self.server.requests.append("evaluation")
            return self.stream(
                text=json.dumps({"state": "achieved", "reason": "Answered."})
            )
        check_tools(body["tools"], self.plan)
        turns = [r for r in self.server.requests if r != "evaluation"]
        if not turns:
            assert "reject this turn" in str(history)
            self.server.requests.append("rejected")
            return self.reject(ERROR)
        assert "read proof.txt" in str(history)
        if turns == ["rejected"]:
            assert self.proof not in str(history)
            self.server.requests.append("requested")
            return self.stream(
                call={
                    "id": "fc_read",
                    "type": "function_call",
                    "call_id": "call_read",
                    "name": "read_file",
                    "arguments": json.dumps({"path": "proof.txt"}),
                    "status": "completed",
                }
            )
        assert turns == ["rejected", "requested"], turns
        outputs = [
            i
            for i in history
            if i.get("type") == "function_call_output"
            and i.get("call_id") == "call_read"
        ]
        assert len(outputs) == 1 and self.proof in str(outputs[0]["output"]), str(
            outputs
        )[:300]
        self.server.requests.append("answered")
        self.stream(text=self.receipt)

    def stream(self, *, text=None, call=None):
        if call:
            events = [
                {
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": dict(call, arguments="", status="in_progress"),
                },
                {
                    "type": "response.function_call_arguments.delta",
                    "output_index": 0,
                    "item_id": call["id"],
                    "delta": call["arguments"],
                },
                {"type": "response.output_item.done", "output_index": 0, "item": call},
            ]
        else:
            events = [{"type": "response.output_text.delta", "delta": text}]
        events.append(
            {
                "type": "response.completed",
                "response": {
                    "id": "resp_" + secrets.token_hex(4),
                    "object": "response",
                    "status": "completed",
                    "created_at": 1,
                    "model": MODEL,
                    "output": [call] if call else [],
                },
            }
        )
        self.reply(
            "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events),
            "text/event-stream",
        )


def journey(host, plan):
    print(host, "ChatGPT plan" if plan else "legacy Codex", flush=True)
    requests, trace = [], []

    class Server(Responses):
        proof = secrets.token_hex(12)
        receipt = "verified-" + secrets.token_hex(4)

    Server.plan = plan
    with profile(Server, requests) as (cmd, env, cwd, path, url):
        env["YOLOP_TEST_CODEX_PORT"] = str(urlparse(url).port)
        login = (
            f'default_provider = "codex"\n[default_models]\ncodex = "{MODEL}"\n'
            f'[[models]]\nprovider = "codex"\nmodel = "{MODEL}"\n'
            f'[codex_auth]\naccess_token = "{TOKEN}"\nclient_id = "app_test"\n'
            + (
                'flow = "open-source"\nscope = "chatgpt.tokens.use.direct"\nsubject = "subject"\n'
                if plan
                else 'account_id = "account_test"\n'
            )
        )
        # Cover both a saved login and a grant arriving from a separate
        # login process while the editor has an unconfigured session open.
        external_login = host.startswith("acp") and plan
        if not external_login:
            path.write_text(login)
        (cwd / "proof.txt").write_text(Server.proof)
        client = None

        def send(message, number, expect):
            if host == "cli":
                args = (
                    ["config", "models", "list"]
                    if message == "/model"
                    else ["-p", message]
                )
                result = subprocess.run(
                    cmd + args,
                    cwd=cwd,
                    env=env,
                    text=True,
                    check=False,
                    capture_output=True,
                    timeout=45,
                )
                output = result.stderr if expect == "400" else result.stdout
                assert (result.returncode != 0) == (expect == "400"), output
                assert TOKEN not in result.stdout + result.stderr
            elif host.startswith("acp"):
                start = len(trace)
                client.prompt(message, number)
                response = client.response(number)
                if expect != "400":
                    assert "result" in response, response
                if host == "acp2" and "result" in response:
                    client.until(
                        lambda e: (
                            e.get("params", {}).get("update", {}).get("state") == "idle"
                        )
                    )
                output = str([e["received"] for e in trace[start:] if "received" in e])
            else:
                client.key(message, "Enter")
                if message == "/model":
                    output = client.see("Browse all models")
                    client.key("Enter")
                    client.see("Enter to send", absent=("Browse all models",))
                else:
                    output = client.see(expect, "Enter to send")
            if expect == "400":
                assert "tools[1].description" in output, output[-1200:]
                assert "Check model and parameter support" not in output
            assert expect in output, output[-1200:]
            assert TOKEN not in output

        try:
            if host.startswith("acp"):
                client = Editor(cmd, env, cwd, trace)
                version = int(host[-1])
                result = client.connect(cwd, version, allow_auth=True)
                model = next(
                    o for o in result["configOptions"] if o["category"] == "model"
                )
                if external_login:
                    assert model["currentValue"] == "setup", model
                    assert not requests
                    path.write_text(login)
                    client.until(
                        lambda e: (
                            e.get("params", {}).get("sessionId") == client.session
                            and "config_option_update" in str(e)
                            and f"codex:{MODEL}" in str(e)
                        )
                    )
                else:
                    assert model["currentValue"] == f"codex:{MODEL}", model
                params = {
                    "sessionId": client.session,
                    "configId": "model",
                    "value": f"codex:{MODEL}",
                }
                if version == 2:
                    params["type"] = "id"
                client.send("session/set_config_option", params, 2)
                selected = client.response(2)["result"]["configOptions"]
                assert any(
                    o["category"] == "model" and o["currentValue"] == f"codex:{MODEL}"
                    for o in selected
                ), selected
            elif host != "cli":
                flags = {
                    "fullscreen": [],
                    "light": ["--theme", "light"],
                    "inline": ["--inline"],
                }
                client = Terminal(cmd + flags[host], env, cwd, trace)
                client.resize(125, 36)
                client.see("Enter to send")
            send("/model", 3, MODEL)
            assert not requests, requests
            send("reject this turn", 4, "400")
            send("/model", 5, MODEL)
            assert requests == ["rejected"], requests
            send("read proof.txt", 6, Server.receipt)
            assert [r for r in requests if r != "evaluation"] == [
                "rejected",
                "requested",
                "answered",
            ], requests
            if host.startswith("acp"):
                before = len(requests)
                send("/logout codex", 7, "codex")
                assert TOKEN not in path.read_text()
                session = client.session
                client.close()
                client = Editor(cmd, env, cwd, trace)
                resumed = client.connect(cwd, version, session, allow_auth=True)
                picker = next(
                    o for o in resumed["configOptions"] if o["category"] == "model"
                )
                assert picker["currentValue"] == "setup", picker
                send("keep this draft", 8, "/send")
                assert len(requests) == before, requests
                assert TOKEN not in str(trace)
        except Exception:
            print("Requests", requests[:8])
            if trace and "frame" in trace[-1]:
                print(trace[-1]["frame"])
            raise
        finally:
            if client:
                client.close()


def live(config):
    """Explicit account check. Never include provider output or credentials in failures."""
    config = config.resolve(strict=True)
    if not (config / "settings.toml").is_file():
        raise SystemExit(
            "Expected a dedicated Yolop configuration with a ChatGPT login"
        )
    binary = Path("target/debug/yolop").resolve()
    with sandbox(binary, "conversation", 1) as (_, env, cwd):
        env["YOLOP_CONFIG_DIR"] = str(config)
        proof = secrets.token_hex(12)
        (cwd / "proof.txt").write_text(proof)
        prompt = "Read proof.txt with read_file. Reply with only its contents."
        result = subprocess.run(
            [str(binary), "--provider", "codex", "-p", prompt],
            env=env,
            cwd=cwd,
            text=True,
            check=False,
            capture_output=True,
            timeout=120,
        )
        if result.returncode or proof not in result.stdout:
            raise SystemExit(
                f"Live ChatGPT file challenge failed (exit {result.returncode})"
            )
        print("Live ChatGPT file challenge passed")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run without -O to check assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("hosts", nargs="*", metavar="HOST")
    parser.add_argument(
        "--live-config",
        type=Path,
        help="Use a signed-in test profile for a real CLI turn. Consumes account quota.",
    )
    args = parser.parse_args()
    if args.live_config:
        if args.hosts:
            parser.error("The live check runs a single CLI turn")
        live(args.live_config)
    else:
        # Never run a synthetic profile against a stale or release binary
        # that does not implement the loopback-only test transport.
        with (
            open("target/debug/yolop", "rb") as binary,
            mmap.mmap(binary.fileno(), 0, access=mmap.ACCESS_READ) as image,
        ):
            if image.find(b"YOLOP_TEST_CODEX_PORT") == -1:
                parser.error("Rebuild the debug binary with cargo build before testing")
        for surface in args.hosts or HOSTS:
            if surface not in HOSTS:
                parser.error(f"Expected one of {HOSTS}")
            for route in (True, False):
                journey(surface, route)
