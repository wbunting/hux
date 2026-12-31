#!/usr/bin/env python3
"""Live, isolated end-to-end check of hux's chat.snapshot / chat.action inbox API.

Runs the real hux TUI in a private PTY with an isolated HOME/XDG tree, a fake Herdr
socket (no keeld, no user sessions) and the offline fake ACP agent, then drives the
conversation only through the inbox socket.

    python3 tests/live_chat_api.py [path/to/hux]
"""
import base64
import json
import os
import pty
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib
import fcntl
import termios

HERE = os.path.dirname(os.path.abspath(__file__))
HUX = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    os.environ.get("CARGO_TARGET_DIR", os.path.join(HERE, "..", "target")), "debug", "hux"))
AGENT = os.path.join(HERE, "fixtures", "fake_acp_agent.py")
PANE = "livepane1"

checks = []


def ok(cond, label):
    checks.append((bool(cond), label))
    print(("PASS " if cond else "FAIL ") + label, flush=True)
    if not cond:
        raise SystemExit(f"failed: {label}")


class FakeHerdr(threading.Thread):
    def __init__(self, path):
        super().__init__(daemon=True)
        self.path = path
        self.reports = []
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.bind(path)
        self.sock.listen(64)

    def run(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            with conn:
                data = b""
                while not data.endswith(b"\n"):
                    part = conn.recv(65536)
                    if not part:
                        break
                    data += part
                try:
                    msg = json.loads(data)
                    self.reports.append(msg)
                    conn.sendall(json.dumps({"id": msg.get("id"), "result": {}}).encode() + b"\n")
                except ValueError:
                    pass

    def session(self):
        for msg in reversed(self.reports):
            p = msg.get("params", {})
            if msg.get("method") == "pane.report_agent_session" and p.get("inbox_socket"):
                return p
        return None


class Hux:
    def __init__(self, env, cwd, args=()):
        self.screen = bytearray()
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(cwd)
            os.execve(HUX, [HUX, *args], env)
        self.pid, self.fd = pid, fd
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
        threading.Thread(target=self._drain, daemon=True).start()

    def _drain(self):
        while True:
            try:
                data = os.read(self.fd, 65536)
            except OSError:
                return
            if not data:
                return
            self.screen += data
            # Answer cursor-position and device-attribute queries like a terminal would.
            if b"\x1b[6n" in data:
                os.write(self.fd, b"\x1b[1;1R")
            if b"\x1b[c" in data:
                os.write(self.fd, b"\x1b[?62;c")

    def quit(self, timeout=10):
        """Exit like a user would: Ctrl+D on an empty editor."""
        # Ctrl+C clears any draft (a cancel restores queued messages to the editor).
        os.write(self.fd, b"\x03")
        time.sleep(0.3)
        os.write(self.fd, b"\x04")
        end = time.time() + timeout
        while time.time() < end:
            if os.waitpid(self.pid, os.WNOHANG) != (0, 0):
                self.pid = None
                return True
            time.sleep(0.05)
        return False

    def stop(self):
        if self.pid is None:
            return
        try:
            os.kill(self.pid, signal.SIGTERM)
        except ProcessLookupError:
            return
        for _ in range(50):
            if os.waitpid(self.pid, os.WNOHANG) != (0, 0):
                return
            time.sleep(0.1)
        os.kill(self.pid, signal.SIGKILL)
        os.waitpid(self.pid, 0)


def rpc(path, method, params, timeout=30):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(path)
    s.sendall(json.dumps({"id": "t", "method": method, "params": params}).encode() + b"\n")
    data = b""
    while not data.endswith(b"\n"):
        part = s.recv(1 << 20)
        if not part:
            break
        data += part
    s.close()
    return json.loads(data)


def wait_for(pred, timeout=15, what="condition"):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        time.sleep(0.05)
    raise SystemExit(f"timed out waiting for {what}")


def main():
    ok(os.access(HUX, os.X_OK), f"hux binary {HUX}")
    root = tempfile.mkdtemp(prefix="lc-", dir="/tmp")
    try:
        run(root)
    finally:
        shutil.rmtree(root, ignore_errors=True)
    print(f"\n{sum(c for c, _ in checks)}/{len(checks)} checks passed")


def run(root, *, driver="acp", command=None, scenario=None):
    home, work = os.path.join(root, "h"), os.path.join(root, "w")
    for d in (home, work, os.path.join(root, "cfg", "hux"), os.path.join(root, "data"),
              os.path.join(root, "state"), os.path.join(root, "cache"), os.path.join(root, "run")):
        os.makedirs(d, exist_ok=True)
    with open(os.path.join(root, "cfg", "hux", "config.toml"), "w") as f:
        f.write(f"""[defaults]
provider = "fake"
approval = "ask"

[autotitle]
enabled = false

[providers.fake]
driver = "{driver}"
command = {json.dumps(command or ['python3', AGENT])}
env = {{ FAKE_ACP_LOG = "{os.path.join(root, 'acp.log')}" }}

[providers.fake2]
driver = "acp"
command = ["python3", "{AGENT}"]
env = {{ FAKE_ACP_MODELS = "alt-1,alt-2" }}
""")
    herdr_sock = os.path.join(root, "run", "herdr.sock")
    herdr = FakeHerdr(herdr_sock)
    herdr.start()
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": home,
        "XDG_CONFIG_HOME": os.path.join(root, "cfg"),
        "XDG_DATA_HOME": os.path.join(root, "data"),
        "XDG_STATE_HOME": os.path.join(root, "state"),
        "XDG_CACHE_HOME": os.path.join(root, "cache"),
        "XDG_RUNTIME_DIR": os.path.join(root, "run"),
        "TERM": "xterm-256color",
        "HERDR_ENV": "1",
        "HERDR_SOCKET_PATH": herdr_sock,
        "HERDR_PANE_ID": PANE,
        "FAKE_ACP_IMAGES": "1",
    }
    tui = Hux(env, work)
    inbox = os.path.join(root, "run", f"agent-{PANE}.sock")
    try:
        if scenario:
            wait_for(herdr.session, 20, "inbox registration")
            scenario(inbox, work)
        else:
            exercise(tui, herdr, inbox, env, work, os.path.join(root, "acp.log"))
    finally:
        tui.stop()


def snap(inbox, **params):
    return rpc(inbox, "chat.snapshot", {"protocol": 1, "pane_id": PANE, **params})


def act(inbox, s, action_id, action, **over):
    params = {"protocol": 1, "pane_id": PANE, "session_id": s["session_id"], "epoch": s["epoch"],
              "action_id": action_id, "action": action, "client": {"kind": "test", "id": "live"}}
    params.update(over)
    return rpc(inbox, "chat.action", params)


def wait_phase(inbox, phases, timeout=20, pred=None):
    def check():
        resp = snap(inbox)
        if "result" not in resp:
            print("snapshot error:", resp, flush=True)
            return None
        r = resp["result"]
        if r["status"]["phase"] in phases and (pred is None or pred(r)):
            return r
        return None
    return wait_for(check, timeout, f"phase {phases}")


def texts(s, kind):
    return [i for i in s["items"] if i["kind"] == kind]


def png(w, h, noise=False):
    """An RGB PNG: a gradient, or incompressible noise to approach the size limits."""
    def part(kind, data):
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF))
    if noise:
        rows = b"".join(b"\x00" + os.urandom(w * 3) for _ in range(h))
    else:
        rows = b"".join(b"\x00" + bytes((x * 7 + y) % 256 for x in range(w * 3)) for y in range(h))
    return (b"\x89PNG\r\n\x1a\n" + part(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
            + part(b"IDAT", zlib.compress(rows, 6)) + part(b"IEND", b""))


def b64(data):
    return base64.b64encode(data).decode()


def thumb_ok(ref, max_edge=512):
    t = ref.get("thumbnail")
    if not t:
        return False
    raw = base64.b64decode(t["data_base64"])
    head = raw[:8] == b"\x89PNG\r\n\x1a\n" if t["mime_type"] == "image/png" else raw[:3] == b"\xff\xd8\xff"
    return head and len(raw) <= 64 * 1024 and max(t["width"], t["height"]) <= max_edge


def exercise_images(inbox, env):
    s = wait_phase(inbox, ["idle"])
    ok(s["capabilities"]["images"] is True, "capabilities.images advertised for an image-capable provider")
    wide, small = png(2400, 1200), png(64, 48)
    noisy = png(1100, 1200, noise=True)
    ok(3_500_000 < len(noisy) <= 4 * 1024 * 1024, f"near-limit noisy PNG ({len(noisy)} bytes)")
    imgs = [{"mime_type": "image/png", "data_base64": b64(wide), "name": "wide.png"},
            {"mime_type": "image/png", "data_base64": b64(small)},
            {"mime_type": "image/png", "data_base64": b64(noisy), "name": "noise.png"}]
    t0 = time.time()
    r = act(inbox, s, "img-1", {"type": "submit_images", "text": "look at these", "images": imgs})
    ok(r.get("result", {}).get("outcome") == "started", f"submit_images starts a turn ({time.time() - t0:.2f}s, ~{sum(len(i['data_base64']) for i in imgs) >> 20} MiB frame)")
    s1 = wait_phase(inbox, ["idle"])
    asst = texts(s1, "assistant")[-1]["text"]
    ok(asst.startswith("Received 3 image(s): image/png:"), f"provider received all images: {asst}")
    sizes = [p.split(":")[1] for p in asst.split(": ", 1)[1].split(", ")]
    ok(sizes[1] == str(len(small)), "small image delivered byte-for-byte")
    ok(asst.split(", ")[2].startswith("image/jpeg:") or int(sizes[2]) <= 3_500_000,
       "near-limit image normalized under the provider cap")
    pastes = os.path.join(env["XDG_CACHE_HOME"], "hux", "pastes")
    saved = sorted(os.listdir(pastes))
    ok(len(saved) == 3, "originals saved under Hux's own paste dir")
    ok(any(open(os.path.join(pastes, f), "rb").read() == small for f in saved), "saved original intact")
    user = texts(s1, "user")[-1]
    ok(user["text"].startswith("look at these") and all(os.path.join(pastes, f) in user["text"] for f in saved),
       "user text carries the saved paths after the typed text")
    refs = user.get("images", [])
    ok(len(refs) == 3 and [r.get("name") for r in refs] == ["wide.png", None, "noise.png"], "user item lists images with names")
    ok(all(thumb_ok(r) for r in refs), "user images carry bounded thumbnails")
    ok((refs[0]["width"], refs[0]["height"]) == (2000, 1000), "dimensions of the image sent to the provider")
    ok(len(json.dumps(s1)) < 1024 * 1024, "snapshot stays small with three image thumbnails")

    # Delta snapshots carry thumbnails only for changed items.
    d = snap(inbox, epoch=s1["epoch"], since_revision=s1["revision"])["result"]
    ok(d["unchanged"], "no image re-send when nothing changed")

    # Rejections: nothing dropped silently, nothing queued.
    e = act(inbox, s1, "img-bad", {"type": "submit_images", "images": [
        {"mime_type": "image/png", "data_base64": b64(small)},
        {"mime_type": "image/jpeg", "data_base64": b64(small)}]})
    ok(e["error"]["message"].startswith("invalid_params: images[1]"), "mismatched content rejected by index")
    e = act(inbox, s1, "img-path", {"type": "submit_images", "images": [{"mime_type": "image/png", "path": "/etc/passwd"}]})
    ok(e["error"]["message"].startswith("invalid_params:"), "paths are not accepted")
    e = act(inbox, s1, "img-many", {"type": "submit_images", "images": [{"mime_type": "image/png", "data_base64": b64(small)}] * 9})
    ok(e["error"]["message"].startswith("invalid_params:"), "more than 8 images rejected")
    act(inbox, s1, "slow-img", {"type": "submit", "text": "slow please"})
    s2 = wait_phase(inbox, ["working"])
    ok(s2["capabilities"].get("queue_images") is True, "capabilities.queue_images advertised")
    e = act(inbox, s2, "img-bad-busy", {"type": "submit_images", "images": [
        {"mime_type": "image/jpeg", "data_base64": b64(small)}]})
    ok(e["error"]["message"].startswith("invalid_params: images[0]"), "invalid images refused while busy too")
    ok(snap(inbox)["result"]["queue"] == {"steering": [], "follow_ups": [], "agent_messages": []}, "nothing queued")
    ok(len(os.listdir(pastes)) == 3, "rejected submits saved nothing")

    # Busy: images queue as an ordered follow-up and go out once, after Stop.
    busy = {"type": "submit_images", "text": "queued look", "images": imgs[1:2]}
    r = act(inbox, s2, "img-busy", busy)
    ok(r.get("result", {}).get("outcome") == "queued", f"image submit while streaming is queued: {r}")
    r = act(inbox, s2, "img-busy", busy)
    ok(r["result"]["duplicate"] is True, "retried image action is a duplicate")
    r = act(inbox, s2, "after-img", {"type": "submit", "text": "after images", "delivery": "follow_up"})
    ok(r["result"]["outcome"] == "queued", "later text follow-up queued")
    q = snap(inbox)["result"]["queue"]
    ok(q["follow_ups"] == ["[1 image] queued look", "after images"] and q["follow_up_images"] == [1, 0],
       f"queue labels and image counts in order: {q}")
    act(inbox, s2, "cancel-img", {"type": "cancel", "turn": s2["turn"]})
    got = lambda r: any(a["text"].startswith("Received 1 image(s)") for a in texts(r, "assistant"))
    s3 = wait_phase(inbox, ["idle"], pred=got)
    ok(s3["turn"] > s2["turn"], "queued image gets a new turn even without a visible idle gap")
    late = act(inbox, s3, "late-stop", {"type": "cancel", "turn": s2["turn"]})
    ok(late["error"]["message"].startswith("stale_request:"), "delayed Stop cannot cancel the image follow-up")
    recv = [a["text"] for a in texts(s3, "assistant") if a["text"].startswith("Received 1 image(s)")]
    ok(recv == [f"Received 1 image(s): image/png:{len(small)}"], f"queued image delivered once after Stop: {recv}")
    ok(texts(s3, "user")[-1]["text"].startswith("queued look") and len(texts(s3, "user")[-1]["images"]) == 1,
       "queued user item carries its image")
    ok(s3["queue"]["follow_ups"] == [] and "follow_up_images" not in s3["queue"],
       "Stop returned the text follow-up to the editor; queue drained")
    ok(len(os.listdir(pastes)) == 4, "queued upload saved once")


    # Tool-result images arrive with thumbnails.
    act(inbox, s3, "shot-1", {"type": "submit", "text": "screenshot the page"})
    s4 = wait_phase(inbox, ["idle"], pred=lambda r: any(i.get("images") for i in texts(r, "tool")))
    shot = [i for i in texts(s4, "tool") if i.get("images")][-1]
    ok(shot["title"] == "Screenshot", "untitled tool update preserves the original title")
    tref = shot["images"][0]
    ok((tref["width"], tref["height"]) == (640, 400) and thumb_ok(tref), "tool image carries size and thumbnail")
    ok((tref["thumbnail"]["width"], tref["thumbnail"]["height"]) == (512, 320), "thumbnail keeps aspect ratio")


def last_assistant(s):
    a = texts(s, "assistant")
    return a[-1]["text"] if a else ""


def exercise_controls(inbox, acp_log):
    """Native model/thinking/slash-command controls against the live ACP provider."""
    c = wait_phase(inbox, ["idle"], pred=lambda s: s.get("controls") and
                   s["controls"]["model"]["options"])
    ctl = c["controls"]
    caps = c["capabilities"]
    ok(caps["set_model"] and caps["set_thinking"] and caps["commands"], "control capabilities advertised")
    vals = [o["value"] for o in ctl["model"]["options"]]
    ok(vals[:2] == ["fake:fake-1", "fake:fake-2"] and ctl["model"]["current"] == "fake:fake-1",
       f"model options from the provider's live catalog {vals}")
    ok(ctl["thinking"] == {"current": "medium", "levels": ["low", "medium", "high"]},
       f"thinking levels from the provider {ctl['thinking']}")
    names = [x["name"] for x in ctl["commands"]]
    ok("compact" in names and "session" in names and "approval" not in names and "settings" not in names,
       "safe commands advertised, permission/settings commands withheld")
    u = snap(inbox, epoch=c["epoch"], since_revision=c["revision"])["result"]
    ok(u["unchanged"] and "controls" not in u, "unchanged poll omits controls")

    r = act(inbox, c, "model-1", {"type": "set_model", "model": "fake:fake-2"})
    ok(r["result"]["outcome"] == "applied" and r["result"]["notice"] == "Model: fake-2",
       f"set_model applied in place {r}")
    r = act(inbox, c, "think-1", {"type": "set_thinking", "level": "high"})
    ok(r["result"]["outcome"] == "applied", f"set_thinking applied {r}")
    s = snap(inbox, epoch=c["epoch"], since_revision=c["revision"])["result"]
    ok(s["session"]["model"] == "fake-2" and s["session"]["thinking_level"] == "high"
       and s["controls"]["model"]["current"] == "fake:fake-2" and s["controls"]["thinking"]["current"] == "high",
       "delta carries the new model and thinking level")
    with open(acp_log) as f:
        sent = [json.loads(l) for l in f if "set_config_option" in l]
    ok([(m["params"]["configId"], m["params"]["value"]) for m in sent][-2:] == [("model", "fake-2"), ("effort", "high")],
       "provider received native session/set_config_option writes")
    act(inbox, c, "whoami-1", {"type": "submit", "text": "whoami"})
    s = wait_phase(inbox, ["idle"], pred=lambda s: "model=" in last_assistant(s))
    ok(last_assistant(s) == "model=fake-2 effort=high", f"next turn runs on the new model ({last_assistant(s)})")

    e = act(inbox, c, "bad-model", {"type": "set_model", "model": "fake:nope"})
    ok(e["error"]["message"].startswith("invalid_params:"), "unoffered model rejected")
    e = act(inbox, c, "bad-level", {"type": "set_thinking", "level": "max"})
    ok(e["error"]["message"].startswith("invalid_params:"), "unoffered thinking level rejected")
    for i, name in enumerate(["approval", "settings", "quit", "fork", "nonsense"]):
        e = act(inbox, c, f"bad-cmd-{i}", {"type": "command", "name": name, "args": "yolo"})
        ok(e["error"]["message"].startswith("unsupported_command:"), f"/{name} fails explicitly")
    e = act(inbox, c, "smuggle", {"type": "command", "name": "session", "text": "/approval yolo"})
    ok(e["error"]["message"].startswith("invalid_params:"), "unknown command fields rejected")
    s = snap(inbox)["result"]
    ok(s["session"]["approval_mode"] == "ask", "approval mode unchanged")

    # Submit stays literal: slash text is a prompt, not a command.
    act(inbox, c, "literal-1", {"type": "submit", "text": "/model fake:fake-1"})
    s = wait_phase(inbox, ["idle"], pred=lambda s: texts(s, "user")[-1]["text"] == "/model fake:fake-1"
                   and "fake agent" in last_assistant(s))
    ok(s["session"]["model"] == "fake-2", "submitted '/model' text did not switch models")

    n_items = s["history"]["total"]
    r = act(inbox, c, "stats-1", {"type": "command", "name": "stats"})
    ok(r["result"]["outcome"] == "applied", "/stats alias runs /session")
    s = snap(inbox)["result"]
    ok(s["history"]["total"] == n_items + 1 and s["items"][-1]["kind"] == "notice"
       and "Thinking: high" in s["items"][-1]["text"], "/session output lands in the transcript")
    r = act(inbox, c, "help-1", {"type": "command", "name": "help"})
    ok(r["result"]["outcome"] == "applied" and snap(inbox)["result"]["items"][-1]["kind"] == "hotkeys",
       "/help alias runs /hotkeys")

    # Busy guard: idle-only commands are refused mid-turn, thinking still applies.
    act(inbox, c, "slow-2", {"type": "submit", "text": "slow again"})
    w = wait_phase(inbox, ["working"])
    e = act(inbox, c, "busy-1", {"type": "set_model", "model": "fake:fake-1"})
    ok(e["error"]["message"].startswith("busy:"), "set_model refused while working")
    e = act(inbox, c, "busy-2", {"type": "command", "name": "compact"})
    ok(e["error"]["message"].startswith("busy:"), "compact refused while working")
    r = act(inbox, c, "think-2", {"type": "set_thinking", "level": "low"})
    ok((r.get("result") or {}).get("outcome") == "applied", f"thinking can change mid-turn {r}")
    act(inbox, w, "cancel-3", {"type": "cancel", "turn": w["turn"]})
    wait_phase(inbox, ["idle"])

    # Cross-provider: discover the other provider's catalog, then hand off.
    r = act(inbox, c, "refresh-1", {"type": "refresh_models"})
    ok(r["result"]["outcome"] == "applied", "refresh_models accepted without blocking")
    s = wait_phase(inbox, ["idle"], timeout=60, pred=lambda s: any(
        o["value"] == "fake2:alt-1" for o in (s.get("controls") or {}).get("model", {}).get("options", [])))
    opt = [o for o in s["controls"]["model"]["options"] if o["value"] == "fake2:alt-1"][0]
    ok(opt["switch"] == "handoff" and opt["provider"] == "fake2", "other provider's models discovered")
    r = act(inbox, s, "handoff-1", {"type": "set_model", "model": "fake2:alt-1"})
    res = r.get("result") or {}
    ok(res.get("outcome") == "applied" and res["session_id"] == s["session_id"] and "next_session_id" not in res,
       f"cross-provider switch hands off inside the same Hux session {r}")
    h = wait_phase(inbox, ["idle"], pred=lambda x: x["session"]["provider"] == "fake2")
    ok(h["session_id"] == s["session_id"] and h["epoch"] == s["epoch"]
       and h["controls"]["model"]["current"] == "fake2:alt-1", "snapshot follows the new provider and model")
    ok(any(i.get("text") == "whoami" for i in texts(h, "user")), "transcript kept across the handoff")
    act(inbox, h, "whoami-2", {"type": "submit", "text": "whoami"})
    h = wait_phase(inbox, ["idle"], pred=lambda x: last_assistant(x).startswith("model=alt"))
    ok(last_assistant(h).startswith("model=alt-1"), f"new provider answers ({last_assistant(h)})")

    # /new replaces the session: the result echoes the old identity and names the new one.
    r = act(inbox, h, "new-1", {"type": "command", "name": "new"})
    res = r.get("result") or {}
    ok(res.get("outcome") == "session_changed" and res["session_id"] == h["session_id"]
       and res["next_session_id"] != h["session_id"] and res["next_epoch"] != h["epoch"],
       f"/new reports session_changed {r}")
    e = act(inbox, h, "stale-after-new", {"type": "set_thinking", "level": "high"})
    ok(e["error"]["message"].startswith("stale_session:"), "old session id is stale after /new")
    n = snap(inbox)["result"]
    ok(n["session_id"] == res["next_session_id"] and n["epoch"] == res["next_epoch"]
       and n["history"]["total"] <= 1, "snapshot shows the fresh session")

def exercise_directories(tui, inbox, work, acp_log):
    """Working-directory picker: bounded read-only listing (also mid-turn) and an idle-only
    move that restarts the provider in the new directory with the conversation's context."""
    for d in ("proj/src", "proj2", ".dot"):
        os.makedirs(os.path.join(work, d), exist_ok=True)
    with open(os.path.join(work, "notes.txt"), "w") as f:
        f.write("x")
    os.symlink(os.path.join(work, "proj2"), os.path.join(work, "alias"))
    real_work = os.path.realpath(work)
    target = os.path.join(real_work, "proj")
    s = wait_phase(inbox, ["idle"])
    ok(s["capabilities"].get("directories") is True, "capabilities.directories advertised")
    ok(s["session"]["cwd"] in (work, real_work), f"starts in the launch directory ({s['session']['cwd']})")

    act(inbox, s, "pwd-1", {"type": "submit", "text": "pwd before"})
    s = wait_phase(inbox, ["idle"], pred=lambda x: last_assistant(x).startswith("pwd="))
    ok(last_assistant(s).startswith(f"pwd={real_work} "), f"provider runs in the launch dir ({last_assistant(s)})")

    r = act(inbox, s, "ls-1", {"type": "list_directories", "path": work})
    res = r.get("result") or {}
    dirs = res.get("directories") or {}
    ok(res.get("outcome") == "listed" and dirs.get("path") == real_work
       and dirs.get("parent") == os.path.dirname(real_work)
       and dirs.get("entries") == ["alias", "proj", "proj2", ".dot"] and "truncated" not in dirs,
       f"list_directories returns sorted subdirectories only {r}")
    r = act(inbox, s, "ls-2", {"type": "list_directories", "path": "/"})
    ok("parent" not in r["result"]["directories"], "root has no parent")
    for i, bad in enumerate(["relative", work + "/../w", work + "/", work + "/notes.txt", work + "/missing"]):
        e = act(inbox, s, f"ls-bad-{i}", {"type": "list_directories", "path": bad})
        ok(e.get("error", {}).get("message", "").startswith("invalid_params:"), f"list refuses {bad!r}")
    e = act(inbox, s, "ls-stale", {"type": "list_directories", "path": work}, session_id="other")
    ok(e["error"]["message"].startswith("stale_session:"), "listing checks the session")

    # Mid-turn: listing still works, moving is refused.
    act(inbox, s, "slow-dir", {"type": "submit", "text": "slow please"})
    w = wait_phase(inbox, ["working"])
    r = act(inbox, w, "ls-busy", {"type": "list_directories", "path": target})
    ok((r.get("result") or {}).get("directories", {}).get("entries") == ["src"], f"listing served while streaming {r}")
    e = act(inbox, w, "cd-busy", {"type": "set_directory", "path": target})
    ok(e.get("error", {}).get("message", "").startswith("busy:"), f"set_directory refused while working {e}")
    act(inbox, w, "cancel-dir", {"type": "cancel", "turn": w["turn"]})
    s = wait_phase(inbox, ["idle"])
    ok(s["session"]["cwd"] in (work, real_work), "refused move left the directory alone")

    e = act(inbox, s, "cd-stale", {"type": "set_directory", "path": target}, epoch="old")
    ok(e["error"]["message"].startswith("stale_epoch:"), "stale epoch move refused")
    e = act(inbox, s, "cd-file", {"type": "set_directory", "path": work + "/notes.txt"})
    ok(e["error"]["message"].startswith("invalid_params:"), "cannot move into a file")
    n_sessions = sum(1 for l in open(acp_log) if '"session/new"' in l)
    r = act(inbox, s, "cd-1", {"type": "set_directory", "path": target})
    res = r.get("result") or {}
    ok(res.get("outcome") == "applied" and res.get("notice") == f"Working directory: {target}"
       and res["session_id"] == s["session_id"] and res["epoch"] == s["epoch"]
       and "next_session_id" not in res and "next_epoch" not in res, f"set_directory applied in place {r}")
    m = snap(inbox)["result"]
    ok(m["session"]["cwd"] == target and m["session_id"] == s["session_id"] and m["epoch"] == s["epoch"]
       and m["revision"] > s["revision"], "snapshot.session.cwd changed; session and epoch kept")
    ok(any(i.get("text") == "pwd before" for i in texts(m, "user")), "transcript kept across the move")
    ok(os.readlink(f"/proc/{tui.pid}/cwd") == target, "hux process followed (Keel derives the pane cwd)")
    news = [json.loads(l) for l in open(acp_log) if '"session/new"' in l]
    ok(len(news) == n_sessions + 1 and news[-1]["params"]["cwd"] == target,
       "provider restarted once, in the new directory")
    dup = act(inbox, s, "cd-1", {"type": "set_directory", "path": target})
    ok(dup["result"]["duplicate"] and sum(1 for l in open(acp_log) if '"session/new"' in l) == n_sessions + 1,
       "retried move returns the stored result without restarting")
    same = act(inbox, m, "cd-same", {"type": "set_directory", "path": target})
    ok(same["result"]["notice"].startswith("Working directory unchanged"), "moving to the same dir is a no-op")

    act(inbox, m, "pwd-2", {"type": "submit", "text": "pwd after"})
    a = wait_phase(inbox, ["idle"], pred=lambda x: last_assistant(x).startswith(f"pwd={target}"))
    ok(last_assistant(a) == f"pwd={target} session_cwd={target} handoff=True",
       f"next turn runs in the new dir with handed-off context ({last_assistant(a)})")
    ok(b"Working directory:" in bytes(tui.screen), "live TUI shows the move")
    return target


def exercise(tui, herdr, inbox, env, work, acp_log):
    reg = wait_for(herdr.session, 20, "inbox registration")
    ok(reg["inbox_socket"] == inbox, "inbox registered via pane.report_agent_session")
    ok(stat.S_IMODE(os.stat(inbox).st_mode) == 0o600, "inbox socket is 0600")

    s0 = wait_phase(inbox, ["idle"])
    ok(s0["protocol"] == 1 and s0["schema"] == 1 and s0["full"], "full snapshot shape")
    ok(s0["session_id"] == reg["agent_session_id"], "session_id matches reported agent_session_id")
    ok(s0["session"]["provider"] == "fake" and s0["session"]["approval_mode"] == "ask",
       "session info (provider, approval mode)")

    u = snap(inbox, epoch=s0["epoch"], since_revision=s0["revision"], session_id=s0["session_id"])["result"]
    ok(u["unchanged"] and u["items"] == [] and u["revision"] == s0["revision"], "unchanged response")

    bad = snap(inbox, session_id="nope")
    ok(bad["error"]["message"].startswith("stale_session:"), "snapshot stale_session")
    bad = snap(inbox, protocol=9)
    ok(bad["error"]["message"].startswith("unsupported_protocol:"), "snapshot unsupported_protocol")

    # Long-poll wakes on the submit.
    result = {}

    def poll():
        t = time.time()
        result["r"] = snap(inbox, epoch=s0["epoch"], since_revision=s0["revision"], wait_ms=8000)
        result["dt"] = time.time() - t
    th = threading.Thread(target=poll)
    th.start()
    time.sleep(0.3)
    r = act(inbox, s0, "submit-1", {"type": "submit", "text": "hello there"})
    ok(r["result"]["outcome"] == "started" and not r["result"]["duplicate"], "submit starts a turn")
    ok(r["result"]["epoch"] == s0["epoch"] and r["result"]["session_id"] == s0["session_id"],
       "action result echoes session_id/epoch")
    th.join()
    ok(result["dt"] < 3 and result["r"]["result"]["revision"] > s0["revision"], "long-poll wakes on change")

    s1 = wait_phase(inbox, ["idle"], pred=lambda s: any(
        "fake agent." in i.get("text", "") for i in texts(s, "assistant")))
    asst = texts(s1, "assistant")[-1]
    ok(asst["text"] == "Hello from the fake agent.", "assistant text streamed")
    ok(asst["thinking"].startswith("Considering"), "thinking captured")
    ok(s1["usage"]["context_tokens"] > 0 or s1["usage"]["context_window"], "usage reported")

    d = snap(inbox, epoch=s0["epoch"], since_revision=r["result"]["revision"])["result"]
    ok(not d["full"] and not d["unchanged"] and d["items"]
       and all(i["rev"] > r["result"]["revision"] for i in d["items"]), "delta returns only changed items")

    dup = act(inbox, s0, "submit-1", {"type": "submit", "text": "hello there"})
    ok(dup["result"]["duplicate"] and dup["result"]["revision"] == r["result"]["revision"],
       "duplicate action_id returns original result")
    s1b = snap(inbox)["result"]
    ok(len(texts(s1b, "user")) == 1, "duplicate not re-applied")

    e = act(inbox, s0, "x-epoch", {"type": "submit", "text": "x"}, epoch="old")
    ok(e["error"]["message"].startswith("stale_epoch:"), "stale_epoch rejected")
    e = act(inbox, s0, "x-sess", {"type": "submit", "text": "x"}, session_id="other")
    ok(e["error"]["message"].startswith("stale_session:"), "stale_session rejected")
    e = act(inbox, s0, "x-keys", {"type": "submit", "text": "x", "keys": "\u001b"})
    ok(e["error"]["message"].startswith("invalid_params:"), "unknown fields (raw keys) rejected")
    e = act(inbox, s0, "x-proto", {"type": "submit", "text": "x"}, protocol=2)
    ok(e["error"]["message"].startswith("unsupported_protocol:"), "action unsupported_protocol")
    e = act(inbox, s0, "bad id!", {"type": "submit", "text": "x"})
    ok(e["error"]["message"].startswith("invalid_params:"), "action_id charset enforced")

    # Edit tool normalization.
    act(inbox, s0, "edit-1", {"type": "submit", "text": "edit please"})
    s2 = wait_phase(inbox, ["idle"], pred=lambda s: any(
        i.get("tool_id") == "tc-ed" and i["status"] == "completed" for i in texts(s, "tool")))
    tool = [i for i in texts(s2, "tool") if i["tool_id"] == "tc-ed"][-1]
    ok(tool["edit"]["path"] == "src/lib.rs" and tool["edit"]["edits"][0]["new_text"] == "fn b()",
       "edit tool normalized")

    # Approval round trip.
    act(inbox, s0, "approve-1", {"type": "submit", "text": "approve it"})
    s3 = wait_phase(inbox, ["blocked"], pred=lambda s: s["pending"]["approval"])
    appr = s3["pending"]["approval"]
    ok([o["kind"] for o in appr["options"]] == ["allow_once", "allow_always", "reject_once"],
       "pending approval with options")
    e = act(inbox, s3, "appr-stale", {"type": "approval", "request_id": "nope", "decision": "allow_once"})
    ok(e["error"]["message"].startswith("stale_request:"), "stale approval rejected")
    r = act(inbox, s3, "appr-1", {"type": "approval", "request_id": appr["request_id"], "decision": "allow_once"})
    ok(r["result"]["outcome"] == "resolved", "approval resolved")
    e = act(inbox, s3, "appr-2", {"type": "approval", "request_id": appr["request_id"], "decision": "deny"})
    ok(e["error"]["message"].startswith("stale_request:"), "second answer to same approval rejected")
    s4 = wait_phase(inbox, ["idle"], pred=lambda s: any(
        "Permission outcome: allow" in i.get("text", "") for i in texts(s, "assistant")))
    ok(s4["pending"]["approval"] is None, "approval cleared after resolution")

    # Cancel.
    act(inbox, s0, "slow-1", {"type": "submit", "text": "slow please"})
    s5 = wait_phase(inbox, ["working"], pred=lambda s: "tick" in (texts(s, "assistant") or [{}])[-1].get("text", ""))
    st = act(inbox, s5, "steer-1", {"type": "submit", "text": "and also this", "delivery": "follow_up"})
    ok(st["result"]["outcome"] == "queued", "follow_up while streaming is queued")
    e = act(inbox, s5, "cancel-stale", {"type": "cancel", "turn": s5["turn"] - 1})
    ok(e["error"]["message"].startswith("stale_request:"), "stale turn cancel rejected")
    c = act(inbox, s5, "cancel-1", {"type": "cancel", "turn": s5["turn"]})
    ok(c["result"]["outcome"] == "cancelled", "cancel accepted")
    s6 = wait_phase(inbox, ["idle"])
    ok(s6["queue"]["follow_ups"] == [] and s6["queue"]["steering"] == [],
       "cancel restores queued messages to the TUI editor (Esc parity)")
    e = act(inbox, s6, "cancel-2", {"type": "cancel", "turn": s6["turn"]})
    ok(e["error"]["message"].startswith("not_streaming:"), "cancel when idle rejected")

    # agent.deliver still works alongside.
    d = rpc(inbox, "agent.deliver", {"from": {"title": "Live test"}, "body": "ping from agent"})
    ok(d["result"]["delivery"] in ("started", "queued"), "agent.deliver still served")
    wait_phase(inbox, ["idle"])

    exercise_images(inbox, env)
    moved = exercise_directories(tui, inbox, work, acp_log)

    ok(b"Permission outcome" in bytes(tui.screen) or b"fake agent" in bytes(tui.screen),
       "TUI kept rendering the conversation")

    # Reconnect after a restart: resume the same session in a new process.
    last = snap(inbox)["result"]
    ok(tui.quit(), "TUI exits on Ctrl+D")
    ok(not os.path.exists(inbox), "inbox socket removed on exit")
    herdr.reports.clear()
    tui2 = Hux(env, work, ["--resume", last["session_id"]])
    try:
        wait_for(herdr.session, 20, "re-registration")
        s7 = wait_phase(inbox, ["idle"])
        ok(s7["session_id"] == last["session_id"], "resumed same session")
        ok(s7["session"]["cwd"] == moved, "--resume without --cwd reopens in the moved directory")
        ok(s7["epoch"] != last["epoch"] and s7["revision"] > last["revision"],
           "restart gets a new epoch and a higher revision")
        f = snap(inbox, epoch=last["epoch"], since_revision=last["revision"])["result"]
        ok(f["full"] and not f["unchanged"], "old epoch gets a full snapshot")
        ok(any("hello there" in i.get("text", "") for i in texts(f, "user")), "history restored after resume")
        for kind in ("user", "tool"):
            pre = [i["images"] for i in texts(last, kind) if i.get("images")]
            post = [i["images"] for i in texts(f, kind) if i.get("images")]
            ok(pre and post == pre and all(thumb_ok(r) for refs in post for r in refs),
               f"{kind} image thumbnails and metadata restored after resume ({len(post)} items)")
        thumb = [i for i in texts(f, "user") if i.get("images")][0]["images"][0]["thumbnail"]["data_base64"]
        out = subprocess.run([HUX, "sessions", "show", last["session_id"], "--json"], env=env,
                             capture_output=True, text=True, timeout=30)
        ok(out.returncode == 0 and "look at these" in out.stdout and "chat_images_v1" not in out.stdout
           and thumb not in out.stdout, "session JSON export carries no thumbnails")
        e = act(inbox, last, "after-restart", {"type": "submit", "text": "x"})
        ok(e["error"]["message"].startswith("stale_epoch:"), "pre-restart epoch action rejected")
        e = act(inbox, s7, "submit-1", {"type": "submit", "text": "hello again"})
        ok(e["result"]["outcome"] == "started", "fresh process accepts new actions")
        wait_phase(inbox, ["idle"])
        exercise_controls(inbox, acp_log)
    finally:
        tui2.stop()


if __name__ == "__main__":
    main()
