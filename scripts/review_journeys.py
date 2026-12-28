#!/usr/bin/env python3
"""Compare interaction_lab traces side by side in a standalone HTML file."""

import argparse
import base64
import json
from html import escape
from pathlib import Path

from gallery import GOALS

HEADER = """<!doctype html>
<html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Yolop interaction review</title>
<style>
body{margin:3vw auto;padding:0 2vw;font:16px/1.5 system-ui;background:#f6f5f0;color:#162c31}
details,article{border:1px solid #dadfda;background:white;border-radius:8px;padding:12px;margin:6px 0}
details>div{display:flex;overflow:auto;gap:12px}
article{flex:1;min-width:min(34rem,75vw);max-height:75vh;overflow:auto;padding-top:0}
h3{position:sticky;top:0;background:white;margin:0;padding:8px 0}
summary{cursor:pointer;font-weight:600}
pre{background:#14252b;color:#e1f2ef;padding:12px;overflow:auto;font:13px/1.35 monospace;border-radius:5px}
kbd{display:inline-block;background:#e4eeec;border-radius:4px;padding:1px 6px}
strong{color:#aa3d15}
</style>
<h1>Yolop interaction review</h1>
<p>Each column shows a scripted run. Scroll columns independently to compare the same action.
Terminal captures omit color. Editor traces show requests, replies and tool content, omitting setup metadata.</p>
"""


def describe(event):
    if "cli" in event:
        return "<pre>" + escape(json.dumps(event["cli"], indent=2)) + "</pre>"
    if "frame" in event:
        frame = event["frame"].strip("\n")
        return f"<pre>{escape(frame)}</pre>"
    if "size" in event:
        return "<p>Resize to " + escape(" × ".join(map(str, event["size"]))) + "</p>"
    if "keys" in event:
        return " ".join(f"<kbd>{escape(key)}</kbd>" for key in event["keys"])
    if "send" in event:
        request = event["send"]
        text = request["params"].get("prompt", [{}])[0].get("text", "")
        return f"<p><b>{escape(request['method'])}</b> {escape(text)}</p>"
    response = event["received"]
    update = response.get("params", {}).get("update", {})
    kind = update.get("sessionUpdate", "")
    if kind == "terminal_update" and (encoded := update.get("output", {}).get("data")):
        text = base64.b64decode(encoded).decode(errors="replace")
        return f"<pre>{escape(text)}</pre>"
    if kind in ("agent_message_chunk", "user_message_chunk"):
        return escape(update["content"].get("text", ""))
    if kind in ("tool_call", "tool_call_update", "user_message", "state_update"):
        return (
            "<pre>"
            + escape(json.dumps(update, indent=2, ensure_ascii=False))
            + "</pre>"
        )
    if "error" in response:
        return f"<strong>{escape(str(response['error']))}</strong>"
    stop = response.get("result", {}).get("stopReason")
    return f"<kbd>{escape(stop)}</kbd>" if stop else ""


def render(folders):
    groups = {}
    for folder in folders:
        for file in sorted(folder.glob("*.json")):
            data = json.loads(file.read_text())
            if not isinstance(data, dict) or "trace" not in data:
                continue
            key = data["case"], data["host"], data["seed"]
            groups.setdefault(key, []).append((folder.name, data))
    if not groups:
        raise ValueError("No journey traces found")
    yield HEADER
    yield "<p>Comparing " + " / ".join(escape(f.name) for f in folders) + "</p>"
    for (case, host, seed), runs in sorted(groups.items()):
        failed = any("failure" in data for _, data in runs)
        title = escape(f"{case} · {host} · seed {seed}")
        flag = " <strong>Failed check</strong>" if failed else ""
        yield f"<details><summary>{title}{flag}</summary><p>{escape(GOALS[case])}</p><div>"
        for label, data in runs:
            status = "<strong>Failed</strong>" if "failure" in data else "Passed"
            yield f"<article><h3>{escape(label)} · {status}</h3>"
            if "failure" in data:
                yield f"<pre>{escape(data['failure'])}</pre>"
            for event in data["trace"]:
                yield describe(event)
            yield "</article>"
        yield "</div></details>"
    yield "</html>"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folders", nargs="+", type=Path)
    print("".join(render(parser.parse_args().folders)))
