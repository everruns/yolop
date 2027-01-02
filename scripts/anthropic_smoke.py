"""Paid, opt-in Anthropic tool challenge. Never log credentials or transcripts."""

import os
import secrets
import subprocess
from pathlib import Path

import interaction_lab as lab

MODEL = "claude-haiku-4-5-20251001"
HOSTS = ("cli", "fullscreen", "light", "inline", "acp1", "acp2")
PROMPT = (
    "Use the read_file tool to read proof.txt. Reply with exactly the prefix "
    "verified- followed by the file contents, on one line. No other text."
)


def diagnostic(text):
    # Only print fixed labels. Errors can contain entire requests and secrets.
    markers = (
        "not available from anthropic",
        "api key",
        "credit balance",
        "rate limit",
        "invalid_request_error",
        "unauthorized",
        "forbidden",
        "400 bad request",
        "401",
        "403",
        "404",
        "429",
        "overloaded",
        "permission denied",
        "timed out",
        "model not found",
        "reasoning effort",
        "unsupported",
        "internal server error",
        "invalid model",
        "quota",
    )
    return ", ".join(m for m in markers if m in text.lower()) or "unclassified error"


def editor_turn(command, env, cwd, version):
    trace = []
    client = lab.Editor(command, env, cwd, trace)
    try:
        session = client.connect(cwd, version, allow_auth=True)
        picker = next(o for o in session["configOptions"] if o["category"] == "model")
        assert picker["currentValue"] == f"anthropic:{MODEL}", (
            "unexpected ACP selection"
        )
        client.prompt(PROMPT, 2)
        response = client.response(2)
        assert "result" in response, "ACP prompt rejected"
        if version == 2:
            client.until(
                lambda e: e.get("params", {}).get("update", {}).get("state") == "idle"
            )
        updates = [
            event["received"].get("params", {}).get("update", {})
            for event in trace
            if "received" in event
        ]
        reads = {
            u["toolCallId"]
            for u in updates
            if u.get("status") == "in_progress"
            and "proof.txt" in str(u.get("rawInput"))
        }
        assert any(
            u.get("toolCallId") in reads and u.get("status") == "completed"
            for u in updates
        ), "no completed file tool in ACP"
        return "".join(
            u["content"]["text"]
            for u in updates
            if u.get("sessionUpdate") == "agent_message_chunk"
        )
    finally:
        client.close()


def challenge(host, key):
    binary = Path("target/debug/yolop").resolve()
    with lab.sandbox(binary, "conversation", 1) as (_, env, cwd):
        # Discard the simulator command. Pass only the selected provider key.
        command = [str(binary), "--provider", "anthropic", "--model", MODEL]
        env["ANTHROPIC_API_KEY"] = key
        nonce = secrets.token_hex(8)
        (cwd / "proof.txt").write_text(nonce)
        expected = "verified-" + nonce
        if host == "cli":
            result = subprocess.run(
                [*command, "-p", PROMPT],
                env=env,
                cwd=cwd,
                capture_output=True,
                timeout=lab.TIMEOUT,
                check=False,
                text=True,
            )
            if result.returncode:
                raise SystemExit(
                    f"CLI exited {result.returncode}: {diagnostic(result.stderr)}"
                )
            output = result.stdout
        elif host.startswith("acp"):
            output = editor_turn(command, env, cwd, int(host[-1]))
        else:
            flags = {
                "fullscreen": [],
                "light": ["--theme", "light"],
                "inline": ["--inline"],
            }
            terminal = lab.Terminal(command + flags[host], env, cwd, [])
            try:
                terminal.resize(125, 36)
                terminal.see("Enter to send")
                terminal.key(PROMPT, "Enter")
                try:
                    output = terminal.see(expected, "Enter to send")
                except AssertionError:
                    raise SystemExit(
                        diagnostic(terminal.run("capture-pane", "-p"))
                    ) from None
            finally:
                terminal.close()
        assert expected in output, "fresh file response missing"


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Assertions must be enabled")
    token = os.environ.get("ANTHROPIC_API_KEY", "").strip()
    if not token:
        raise SystemExit("ANTHROPIC_API_KEY is required for the live check")
    lab.TIMEOUT = 90
    for surface in HOSTS:
        print(f"Live {MODEL} {surface}", flush=True)
        challenge(surface, token)
        print(f"{surface} file challenge passed", flush=True)
