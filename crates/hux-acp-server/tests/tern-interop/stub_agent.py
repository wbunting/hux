#!/usr/bin/env python3
"""Offline ACP agent for the Tern interop smoke test.

Speaks just enough of the Agent Client Protocol over stdio for `hux acp`
to wrap it as a provider (`driver = "acp"`). No network, no credentials:
every reply is canned ("<STUB_NAME> reply: <prompt>"). STUB_MCP answers with
the names of the MCP servers the session was given. A prompt containing STUB_PERMISSION asks the client to
approve a fake edit before answering; STUB_HANG streams a chunk and holds the
turn open until `session/cancel`. The triggers are distinct tokens because
hux may put context in front of the user's text.
"""

import json
import os
import sys

SESSION = "stub-1"
state = {"model": "stub-small", "next_id": 1000, "mcp": []}
NAME = os.environ.get("STUB_NAME", "stub")


def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def update(update):
    send({"jsonrpc": "2.0", "method": "session/update",
          "params": {"sessionId": SESSION, "update": update}})


def read():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    return json.loads(line)


def models():
    return {
        "currentModelId": state["model"],
        "availableModels": [
            {"modelId": "stub-small", "name": "Stub Small"},
            {"modelId": "stub-large", "name": "Stub Large"},
        ],
    }


def ask_permission():
    state["next_id"] += 1
    rid = state["next_id"]
    send({"jsonrpc": "2.0", "id": rid, "method": "session/request_permission", "params": {
        "sessionId": SESSION,
        "toolCall": {"toolCallId": "edit-1", "title": "Edit notes.txt", "kind": "edit",
                     "status": "pending"},
        "options": [
            {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
            {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
        ],
    }})
    while True:
        msg = read()
        if msg.get("id") == rid and "method" not in msg:
            outcome = (msg.get("result") or {}).get("outcome") or {}
            return outcome.get("optionId") if outcome.get("outcome") == "selected" else None
        # Notifications (e.g. session/cancel) while waiting are ignored.


def prompt(rid, params):
    text = " ".join(b.get("text", "") for b in params.get("prompt", []) if b.get("type") == "text")
    if "STUB_HANG" in text:
        # Held open until the client stops the turn.
        update({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "working"}})
        while True:
            msg = read()
            if msg.get("method") == "session/cancel":
                send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "cancelled"}})
                return
    update({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "thinking"}})
    update({"sessionUpdate": "plan", "entries": [
        {"content": "Answer the prompt", "priority": "medium", "status": "in_progress"}]})
    if "STUB_PERMISSION" in text:
        update({"sessionUpdate": "tool_call", "toolCallId": "edit-1", "title": "Edit notes.txt",
                "kind": "edit", "status": "pending"})
        choice = ask_permission()
        status = "completed" if choice == "allow" else "failed"
        update({"sessionUpdate": "tool_call_update", "toolCallId": "edit-1", "status": status,
                "content": [{"type": "content",
                             "content": {"type": "text", "text": f"permission: {choice}"}}]})
    if "STUB_MCP" in text:
        names = ",".join(sorted(s.get("name", "") for s in state["mcp"]))
        text = f"mcp=[{names}]"
    update({"sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": f"{NAME} reply: {text}"}})
    send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})


def main():
    while True:
        msg = read()
        method, rid, params = msg.get("method"), msg.get("id"), msg.get("params") or {}
        if method is None:
            continue
        if method == "initialize":
            send({"jsonrpc": "2.0", "id": rid, "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": True,
                                      "promptCapabilities": {"embeddedContext": True}},
                "agentInfo": {"name": "stub", "version": "0.0.0"},
                "authMethods": [],
            }})
        elif method in ("session/new", "session/load"):
            state["mcp"] = params.get("mcpServers") or []
            result = {"models": models()}
            if method == "session/new":
                result["sessionId"] = SESSION
            else:
                # A native load replays the agent's own history before answering.
                update({"sessionUpdate": "user_message_chunk",
                        "content": {"type": "text", "text": "native history"}})
                update({"sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "native replay"}})
            send({"jsonrpc": "2.0", "id": rid, "result": result})
        elif method == "session/set_model":
            state["model"] = params.get("modelId", state["model"])
            send({"jsonrpc": "2.0", "id": rid, "result": {}})
        elif method == "session/prompt":
            prompt(rid, params)
        elif method == "session/cancel":
            pass
        elif rid is not None:
            send({"jsonrpc": "2.0", "id": rid,
                  "error": {"code": -32601, "message": f"method not found: {method}"}})


if __name__ == "__main__":
    main()
