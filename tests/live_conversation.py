#!/usr/bin/env python3
"""End-to-end check of conversation mode (docs/conversation-mode.md) with the real hux TUI.

    python3 tests/live_conversation.py [path/to/hux]

Offline and isolated: private PTY, HOME, store and socket; a fake ACP agent does the work and a
fake Pi is the presenter. Takes about 25 s because the timing is real.

    python3 tests/live_conversation.py [path/to/hux] --real DIR "prompt" ["prompt" ...]
        [--main pi:ai-router/claude-opus-5-5] [--presenter "pi:ai-router/gpt-6-luna off"]

Runs prompts in DIR with real models, using your Pi login (this spends tokens, and the agent can
edit DIR), and prints what the user would have seen beside the size of the full record.
"""
import argparse
import json
import os
import shutil
import sys
import tempfile
import time

parser = argparse.ArgumentParser()
parser.add_argument("hux", nargs="?")
parser.add_argument("--real", nargs="+", metavar=("DIR", "PROMPT"))
parser.add_argument("--main", default="pi:ai-router/claude-opus-5-5")
parser.add_argument("--presenter", default="pi:ai-router/gpt-6-luna off")
args = parser.parse_args()
sys.argv = [sys.argv[0]] + ([args.hux] if args.hux else [])

import live_chat_api as api  # noqa: E402  (reads the binary path from sys.argv)
from live_chat_api import act, ok, snap, texts, wait_for, wait_phase  # noqa: E402

PRESENTER = os.path.join(api.HERE, "fixtures", "fake_pi_presenter.py")


def start(root, config, extra_env=None, cwd=None):
    dirs = {k: os.path.join(root, k) for k in ("home", "cfg", "data", "state", "cache", "run", "work")}
    for d in dirs.values():
        os.makedirs(d, exist_ok=True)
    path = os.path.join(root, "hux.toml")
    with open(path, "w") as f:
        f.write(config)
    sock = os.path.join(dirs["run"], "herdr.sock")
    api.FakeHerdr(sock).start()
    env = {"PATH": os.environ["PATH"], "HOME": dirs["home"], "TERM": "xterm-256color",
           "XDG_CONFIG_HOME": dirs["cfg"], "XDG_DATA_HOME": dirs["data"], "XDG_STATE_HOME": dirs["state"],
           "XDG_CACHE_HOME": dirs["cache"], "XDG_RUNTIME_DIR": dirs["run"], "HUX_CONFIG": path,
           "HERDR_ENV": "1", "HERDR_SOCKET_PATH": sock, "HERDR_PANE_ID": api.PANE, **(extra_env or {})}
    tui = api.Hux(env, cwd or dirs["work"], ["--conversation"] if extra_env is not None else [])
    inbox = os.path.join(dirs["run"], f"agent-{api.PANE}.sock")
    wait_for(lambda: os.path.exists(inbox), 60, "inbox socket")
    return tui, inbox


def shown(s):
    """What the user reads, as (who, text)."""
    names = {"user": "you", "assistant": "it", "notice": "note"}
    return [(names[i["kind"]], i["text"]) for i in s["items"] if i["kind"] in names]


def offline(root):
    mode, log = os.path.join(root, "mode"), os.path.join(root, "presenter.log")

    def presenter(value):
        with open(mode, "w") as f:
            f.write(value)

    def calls():
        if not os.path.exists(log):
            return []
        with open(log) as f:
            return [json.loads(line) for line in f]

    presenter("ok")
    tui, inbox = start(root, f"""
[defaults]
provider = "fake"
approval = "ask"
[autotitle]
enabled = false
[pi_compat]
enabled = false
[conversation]
enabled = true
presenter = "pi:luna off"
ack_after_secs = 2
update_every_secs = 5
timeout_secs = 3
[providers.fake]
driver = "acp"
command = ["python3", "{api.AGENT}"]
[providers.pi]
command = ["python3", "{PRESENTER}"]
env = {{ FAKE_PRESENTER = "{mode}", FAKE_PRESENTER_LOG = "{log}" }}
""")
    n = [0]

    def submit(text):
        n[0] += 1
        s = wait_phase(inbox, ["idle"])
        r = act(inbox, s, f"c{n[0]}", {"type": "submit", "text": text})
        ok("result" in r, f"submitted {text!r}")
        return s

    def settle(count, timeout=20):
        return wait_phase(inbox, ["idle"], timeout, lambda s: len(texts(s, "user")) == count)

    try:
        # Quick: the agent's own words, at once, with no presenter involved.
        submit("hello")
        s = settle(1)
        ok(shown(s) == [("you", "hello"), ("it", "Hello from the fake agent.")], "quick turn is just answered")
        ok(calls() == [], "no presenter call for a quick turn")

        # Slow: "let me look" as soon as a tool is used, one update, then the reworded reply.
        t0 = time.time()
        submit("work 8")
        s = wait_phase(inbox, ["working"], pred=lambda s: len(texts(s, "assistant")) == 2)
        took = time.time() - t0
        ok(took < 2, f"the acknowledgement comes right away ({took:.1f}s)")
        s = settle(2)
        told = [t for who, t in shown(s)][3:]
        ok(told[0] == "Let me look at how each service retries.", "it says what the agent is about to do")
        ok(told.pop(1) == "I'm comparing the retry settings in both services.", "a later update says what is happening")
        ok(len(told) == 2 and told[1].startswith("One bad job blocked the queue")
           and "integration suite was not tested" in told[1], "the reply keeps the outcome and the caveat")
        ok(told[1].endswith("\n\nhttps://git.example.com/pr/12"), "a link the presenter dropped is kept")
        ok({i["kind"] for i in s["items"]} <= {"user", "assistant", "notice"}
           and not any(i.get("thinking") for i in s["items"]), "no tool calls or thinking in the conversation")
        ok(len(calls()) == 3, "one call per message")
        for c in calls():
            ok("RAW-TOOL" not in c["prompt"] and "Considering" not in c["prompt"], "presenter saw no tool payload or thinking")
            ok({"--no-tools", "--no-mcp", "--no-extensions", "--no-session", "--no-context-files"} <= set(c["argv"]),
               "presenter ran with no tools, context or saved session")
        wait_for(lambda: b"One bad job blocked" in tui.screen, 5, "terminal redraw")
        ok(b"RAW-TOOL" not in tui.screen, "the terminal shows the conversation too")

        # The full record is one command away, and back.
        r = act(inbox, s, "d1", {"type": "command", "name": "details"})["result"]
        ok(r["outcome"] == "session_changed", "view change is announced to native chat")
        full = snap(inbox)["result"]
        ok(full["epoch"] == r["next_epoch"], "native draft can follow the new epoch")
        ok(any("RAW-TOOL-OUTPUT" in (i.get("output") or "") for i in texts(full, "tool"))
           and any("rest of the retry code" in a["text"] for a in texts(full, "assistant")), "full record intact")
        act(inbox, full, "d2", {"type": "command", "name": "details"})

        # Stopping: nothing more is said about it.
        presenter("hang")
        submit("work 20")
        s = wait_phase(inbox, ["working"], pred=lambda s: len(texts(s, "user")) == 3)
        act(inbox, s, "stop", {"type": "cancel", "turn": s["turn"]})
        s = settle(3)
        time.sleep(2.5)
        ok(shown(snap(inbox)["result"])[-2:] == [("you", "work 20"), ("note", "Stopped.")], "nothing stale after Stop")

        # A presenter that fails or hangs costs at most its timeout, never the reply.
        for count, value, limit in ((4, "fail", 2.5), (5, "hang", 5)):
            presenter(value)
            t0 = time.time()
            submit("work")
            s = settle(count)
            took = time.time() - t0
            ok("rest of the retry code" in shown(s)[-1][1] and took < limit, f"presenter {value}: full reply shown ({took:.1f}s)")
        presenter("ok")

        # Off: the ordinary view.
        s = snap(inbox)["result"]
        act(inbox, s, "off", {"type": "command", "name": "conversation", "args": "off"})
        ok(texts(snap(inbox)["result"], "tool"), "/conversation off returns to the normal view")
        ok(tui.quit(), "hux exits cleanly")
    finally:
        tui.stop()


def real(root, directory, prompts):
    main, _, model = args.main.partition(":")
    pi_dir = os.environ.get("PI_CODING_AGENT_DIR", os.path.expanduser("~/.pi/agent"))
    tui, inbox = start(root, f"""
[defaults]
provider = "{main}"
model = "{model}"
approval = "yolo"
[autotitle]
enabled = false
[conversation]
presenter = "{args.presenter}"
[providers.pi]
command = ["pi", "--mode", "rpc", "--session-dir", "{root}/pi-sessions"]
""", {"HOME": os.path.expanduser("~"), "PI_CODING_AGENT_DIR": pi_dir,
      "RUST_LOG": "hux_conversation=trace"}, os.path.abspath(directory))
    try:
        for n, prompt in enumerate(prompts, 1):
            s = wait_phase(inbox, ["idle"], 60)
            before, t0 = len(s["items"]), time.time()
            act(inbox, s, f"r{n}", {"type": "submit", "text": prompt})
            print(f"\n=== {prompt}")
            seen = before + 1
            while True:
                s = snap(inbox)["result"]
                for item in s["items"][seen:]:
                    if item.get("text"):
                        print(f"[{time.time() - t0:5.1f}s] {item['kind']}: {item['text']}", flush=True)
                        seen += 1
                if s["status"]["phase"] == "idle" and len(s["items"]) > before + 1 and seen == len(s["items"]):
                    break
                time.sleep(0.1)
            act(inbox, s, f"f{n}", {"type": "command", "name": "details"})
            full = snap(inbox)["result"]
            turn = full["items"][max(i for i, x in enumerate(full["items"]) if x["kind"] == "user"):]
            written = [a["text"] for a in turn if a["kind"] == "assistant" and a["text"]]
            print(f"--- full record: {len(texts({'items': turn}, 'tool'))} tool calls, "
                  f"{sum(map(len, written))} characters written. Agent's own reply:\n{written[-1] if written else '(none)'}")
            act(inbox, full, f"b{n}", {"type": "command", "name": "details"})
        tui.quit()
    finally:
        tui.stop()
        print("\n=== presenter log")
        for base, _, files in os.walk(root):
            for name in (n for n in files if n.endswith(".log")):
                with open(os.path.join(base, name)) as f:
                    print(f.read())


root = tempfile.mkdtemp(prefix="lconv-", dir="/tmp")
try:
    if args.real:
        real(root, args.real[0], args.real[1:])
    else:
        offline(root)
        print(f"\n{len(api.checks)}/{len(api.checks)} checks passed")
finally:
    shutil.rmtree(root, ignore_errors=True)
