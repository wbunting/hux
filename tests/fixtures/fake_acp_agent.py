#!/usr/bin/env python3
"""Offline ACP agent for exercising hux end to end without credentials.

Prompt text selects the behaviour:
  "slow ..."     streams one chunk every 200 ms until session/cancel (stopReason cancelled)
  "approve ..."  asks session/request_permission for an edit, then reports the outcome
  "edit ..."     emits an edit tool call (rawInput path/oldText/newText) and completes
  "whoami"       replies "model=<id> effort=<level>" (proves live model/effort switches)
  "work [seconds]" narrates, runs tool calls for that long, then writes a long final reply
  "screenshot ..." emits a tool call whose result content is a PNG image block
Prompts with image blocks get a reply listing each received image ("Received N image(s): ...").
Set FAKE_ACP_IMAGES=1 to advertise promptCapabilities.image.
  anything else  streams a thought, a short reply and completes
The agent advertises a model and an effort `configOptions` select and applies
`session/set_config_option`. FAKE_ACP_MODELS=a,b overrides the model ids (first is current).
Every turn ends with a usage_update so usage telemetry is visible.
Set FAKE_ACP_LOG=/path to append every received JSON-RPC line (for transport assertions).
"""
import base64
import json
import os
import struct
import sys
import threading
import time
import zlib

lock = threading.Lock()
MODELS = [m for m in os.environ.get("FAKE_ACP_MODELS", "fake-1,fake-2").split(",") if m]
LEVELS = ["low", "medium", "high"]
config = {"model": MODELS[0], "effort": "medium"}


def config_options():
    return [
        {"id": "model", "name": "Model", "category": "model", "type": "select",
         "currentValue": config["model"],
         "options": [{"value": m, "name": m.replace("-", " ").title()} for m in MODELS]},
        {"id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
         "currentValue": config["effort"],
         "options": [{"value": l, "name": l.title()} for l in LEVELS]},
    ]
cancelled = threading.Event()
pending = {}
next_id = [1000]


def emit(value):
    with lock:
        sys.stdout.write(json.dumps(value) + "\n")
        sys.stdout.flush()


def update(sid, body):
    emit({"jsonrpc": "2.0", "method": "session/update",
          "params": {"sessionId": sid, "update": body}})


def chunk(sid, text, kind="agent_message_chunk"):
    update(sid, {"sessionUpdate": kind, "content": {"type": "text", "text": text}})


def request(method, params):
    next_id[0] += 1
    rid = next_id[0]
    ev = threading.Event()
    pending[rid] = [ev, None]
    emit({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
    ev.wait()
    return pending.pop(rid)[1]


def make_png(w, h):
    """A small RGB gradient PNG, built with the standard library."""
    def part(kind, data):
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF))
    rows = b"".join(b"\x00" + b"".join(bytes(((x * 4) % 256, (y * 6) % 256, 180)) for x in range(w))
                    for y in range(h))
    return (b"\x89PNG\r\n\x1a\n" + part(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
            + part(b"IDAT", zlib.compress(rows, 9)) + part(b"IEND", b""))


# Tool-result image for "screenshot" prompts.
TOOL_PNG = base64.b64encode(make_png(640, 400)).decode()


def describe_images(images):
    parts = []
    for b in images:
        raw = base64.b64decode(b.get("data", ""), validate=True)
        parts.append(f"{b.get('mimeType')}:{len(raw)}")
    return f"Received {len(images)} image(s): " + ", ".join(parts)


SESSION_CWD = None


def run_prompt(mid, sid, text, images=()):
    handoff = "<hux_handoff" in text
    # hux may prepend context blocks; the user's words are the last line.
    text = [l for l in text.splitlines() if l.strip()][-1].strip() if text.strip() else ""
    cancelled.clear()
    chunk(sid, "Considering: " + text[:40], "agent_thought_chunk")
    stop = "end_turn"
    if text.startswith("slow"):
        n = 0
        while not cancelled.is_set() and n < 300:
            chunk(sid, f"tick {n} ")
            n += 1
            time.sleep(0.2)
        stop = "cancelled" if cancelled.is_set() else "end_turn"
    elif text.startswith("approve"):
        raw = {"path": "demo.txt", "oldText": "old", "newText": "new"}
        update(sid, {"sessionUpdate": "tool_call", "toolCallId": "tc-ap", "title": "Edit demo.txt",
                     "kind": "edit", "status": "pending", "rawInput": raw})
        result = request("session/request_permission", {
            "sessionId": sid,
            "toolCall": {"toolCallId": "tc-ap", "title": "Edit demo.txt", "kind": "edit", "rawInput": raw},
            "options": [
                {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "always", "name": "Always allow", "kind": "allow_always"},
                {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
            ],
        })
        outcome = (result or {}).get("outcome", {})
        chosen = outcome.get("optionId", outcome.get("outcome", "?"))
        ok = chosen in ("allow", "always")
        update(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "tc-ap",
                     "status": "completed" if ok else "failed",
                     "rawOutput": f"permission: {chosen}"})
        chunk(sid, f"Permission outcome: {chosen}.")
    elif text.startswith("work"):
        secs = float(text.split()[1]) if len(text.split()) > 1 else 0
        chunk(sid, "I'll compare the retry settings in both services first.")
        end, n = time.time() + secs, 0
        while not cancelled.is_set() and (n == 0 or time.time() < end):
            n += 1
            update(sid, {"sessionUpdate": "tool_call", "toolCallId": f"w{n}", "title": "cat RAW-TOOL-TITLE",
                         "kind": "execute", "status": "in_progress", "rawInput": {"command": "RAW-TOOL-INPUT"}})
            cancelled.wait(0.5 if secs else 0)
            if n == 4:
                chunk(sid, "The worker retries at once, while the API waits longer between tries.")
            update(sid, {"sessionUpdate": "tool_call_update", "toolCallId": f"w{n}", "status": "completed",
                         "rawOutput": "RAW-TOOL-OUTPUT"})
        if cancelled.is_set():
            stop = "cancelled"
        else:
            chunk(sid, "The worker retries 3 times with no backoff, so one bad job blocks the queue for 45 seconds. "
                       "I added exponential backoff in `src/worker.rs`. All 31 unit tests pass. The integration "
                       "suite was not tested because it needs a live queue. The change is described in "
                       "https://git.example.com/pr/12. " + "The rest of the retry code is unchanged. " * 8)
    elif text.startswith("pwd"):
        chunk(sid, f"pwd={os.getcwd()} session_cwd={SESSION_CWD} handoff={handoff}")
    elif text.startswith("whoami"):
        chunk(sid, f"model={config['model']} effort={config['effort']}")
    elif images:
        chunk(sid, describe_images(images))
    elif text.startswith("screenshot"):
        update(sid, {"sessionUpdate": "tool_call", "toolCallId": "tc-shot", "title": "Screenshot",
                     "kind": "read", "status": "in_progress", "rawInput": {"target": "page"}})
        update(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "tc-shot", "status": "completed",
                     "content": [{"type": "content", "content": {"type": "image", "mimeType": "image/png",
                                                                 "data": TOOL_PNG}}]})
        chunk(sid, "Captured.")
    elif text.startswith("edit"):
        update(sid, {"sessionUpdate": "tool_call", "toolCallId": "tc-ed", "title": "Edit src/lib.rs",
                     "kind": "edit", "status": "in_progress",
                     "rawInput": {"path": "src/lib.rs", "oldText": "fn a()", "newText": "fn b()"}})
        update(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "tc-ed", "status": "completed",
                     "rawOutput": "Applied 1 edit"})
        chunk(sid, "Renamed `a` to `b`.")
    else:
        for word in ("Hello", " from", " the", " fake", " agent."):
            chunk(sid, word)
            time.sleep(0.02)
    update(sid, {"sessionUpdate": "usage_update", "used": 1234, "size": 200000})
    emit({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": stop}})


LOG = os.environ.get("FAKE_ACP_LOG")

for line in sys.stdin:
    if LOG:
        with open(LOG, "a") as f:
            f.write(line if line.endswith("\n") else line + "\n")
    try:
        m = json.loads(line)
    except ValueError:
        continue
    mid, method, params = m.get("id"), m.get("method"), m.get("params") or {}
    if method is None and mid in pending:
        pending[mid][1] = m.get("result")
        pending[mid][0].set()
    elif method == "initialize":
        emit({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": 1,
            "agentCapabilities": {"loadSession": False, "promptCapabilities": {
                "image": os.environ.get("FAKE_ACP_IMAGES") == "1"}},
            "authMethods": []}})
    elif method == "session/new":
        SESSION_CWD = params.get("cwd")
        emit({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": "fake-1",
                                                      "configOptions": config_options()}})
    elif method == "session/set_config_option":
        cid, value = params.get("configId"), params.get("value")
        allowed = {"model": MODELS, "effort": LEVELS}.get(cid, [])
        if value in allowed:
            config[cid] = value
            emit({"jsonrpc": "2.0", "id": mid, "result": {"configOptions": config_options()}})
        else:
            emit({"jsonrpc": "2.0", "id": mid,
                  "error": {"code": -32602, "message": f"unknown {cid} value {value}"}})
    elif method == "session/prompt":
        text = "".join(b.get("text", "") for b in params.get("prompt", []) if b.get("type") == "text")
        images = [b for b in params.get("prompt", []) if b.get("type") == "image"]
        threading.Thread(target=run_prompt, args=(mid, params.get("sessionId"), text.strip(), images),
                         daemon=True).start()
    elif method == "session/cancel":
        cancelled.set()
    elif mid is not None:
        emit({"jsonrpc": "2.0", "id": mid, "result": {}})
