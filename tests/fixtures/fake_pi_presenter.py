#!/usr/bin/env python3
"""Offline stand-in for `pi --mode rpc` as the conversation presenter.

FAKE_PRESENTER=ok (default) | fail | hang picks the behaviour, or a file path holding one of
those, so a test can switch it live. FAKE_PRESENTER_LOG=/path appends {argv, prompt} per call.
"""
import json
import os
import sys
import time


def emit(value):
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()


def mode():
    value = os.environ.get("FAKE_PRESENTER", "ok")
    if os.path.isfile(value):
        with open(value) as f:
            return f.read().strip()
    return value


if mode() == "fail":
    sys.exit("Error: Model not found")

MODEL = {"id": "luna", "provider": "ai-router"}
for line in sys.stdin:
    msg = json.loads(line)
    data = {"model": MODEL, "isStreaming": False} if msg["type"] == "get_state" else {}
    emit({"type": "response", "id": msg.get("id"), "command": msg["type"], "success": True, "data": data})
    if msg["type"] != "prompt":
        continue
    prompt = msg["message"]
    if os.environ.get("FAKE_PRESENTER_LOG"):
        with open(os.environ["FAKE_PRESENTER_LOG"], "a") as f:
            f.write(json.dumps({"argv": sys.argv[1:], "prompt": prompt}) + "\n")
    if mode() == "hang":
        time.sleep(600)
    if "has started on" in " ".join(sys.argv):
        text = "Let me look at how each service retries."
    elif "exactly SKIP" in prompt:
        text = "I'm comparing the retry settings in both services."
    else:
        text = ("One bad job blocked the queue because retries had no backoff; I added it in `src/worker.rs`. "
                "All 31 unit tests pass, but the integration suite was not tested: it needs a live queue.")
    emit({"type": "agent_start"})
    emit({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": text}})
    emit({"type": "agent_end", "messages": []})
