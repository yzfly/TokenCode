#!/usr/bin/env python3
"""Differential test of the web server: `freehand web` and `tokencode web`, each on a scratch FREEHAND_HOME with the
same scripted model API, are given the same API calls. Their JSON replies, the server-sent events of each session,
and the requests each sent to the model are compared after taking out what differs by nature (paths, session IDs,
times, versions).

    python3 tests/differential/web_cmp.py --freehand PATH/TO/FreeHand --python PATH/TO/venv/bin/python \\
        --tokencode target/debug/tokencode [SCENARIO ...]
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import diff  # noqa: E402  (the scripted model API and the request normalising of the CLI comparison)

ARGS = argparse.Namespace()
SCENARIOS: dict[str, object] = {}
KEY_ENV = "TOKENCODE_DIFF_KEY"


def scenario(fn):
    SCENARIOS[fn.__name__] = fn
    return fn


class Side:
    """One server, its scratch home and project folder, and the model API it talks to."""

    def __init__(self, name: str, root: Path, script, settings: dict | None = None, git: bool = False):
        self.name, self.root = name, root
        self.work = root / "work"
        self.home = root / "fh"
        self.work.mkdir(parents=True)
        self.home.mkdir(parents=True)
        (root / "home").mkdir()
        if git:
            for args in (["init", "-q", "-b", "main"], ["config", "user.email", "t@example.com"], ["config", "user.name", "t"]):
                subprocess.run(["git", *args], cwd=self.work, check=True)
            (self.work / "README.md").write_text("hello\n")
            subprocess.run(["git", "add", "."], cwd=self.work, check=True)
            fixed = {**os.environ, "GIT_AUTHOR_DATE": "2026-01-01T00:00:00Z", "GIT_COMMITTER_DATE": "2026-01-01T00:00:00Z"}
            subprocess.run(["git", "commit", "-q", "-m", "first"], cwd=self.work, check=True, env=fixed)
        self.srv = diff.Scripted(script)
        cfg = {"api_base": self.srv.url, "api_key_env": KEY_ENV, "auth": "api_key", "model": "fake",
               "session_titles": "off", "web_theme": "dark", **(settings or {})}
        (self.home / "config.json").write_text(json.dumps(cfg))
        env = {k: v for k, v in os.environ.items() if not k.startswith(("FREEHAND_", "OPENAI_", "ANTHROPIC_"))}
        env.update({"HOME": str(root / "home"), "FREEHAND_HOME": str(self.home), KEY_ENV: "sk-test", "LANG": "C.UTF-8",
                    "TZ": "UTC", "SHELL": "/bin/bash", "TMPDIR": str(root / "tmp")})
        (root / "tmp").mkdir()
        cmd = ([ARGS.python, "-m", "freehand", "web", "--json"] if name == "py" else [ARGS.tokencode, "web", "--json"])
        self.proc = subprocess.Popen(cmd, cwd=self.work, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                     text=True)
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError(f"{name} server did not start: {self.proc.stderr.read()}")
        url = json.loads(line)["url"]
        self.base, self.token = url.split("/?token=")
        self.sids: list[str] = []
        self.seen: dict[str, list] = {}

    def request(self, path, body=None, headers=None, token=True):
        send = {"Authorization": f"Bearer {self.token}"} if token else {}
        if body is not None:
            send["Content-Type"] = "application/json"
        send.update(headers or {})
        req = urllib.request.Request(self.base + path, data=None if body is None else json.dumps(body).encode(),
                                     headers=send, method="GET" if body is None else "POST")
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                raw, status, kind = resp.read(), resp.status, resp.headers.get("Content-Type", "")
        except urllib.error.HTTPError as exc:
            raw, status, kind = exc.read(), exc.code, exc.headers.get("Content-Type", "")
        if kind.startswith("application/json"):
            return status, json.loads(raw)
        if kind.startswith(("text/plain", "text/javascript")):
            return status, {"content-type": kind, "text": raw.decode()}
        return status, {"content-type": kind, "bytes": len(raw)}

    def listen(self, sid):
        """Reads the session's event stream into self.seen[sid] until the server closes."""
        seen = self.seen.setdefault(sid, [])
        req = urllib.request.Request(f"{self.base}/api/sessions/{sid}/events",
                                     headers={"Authorization": f"Bearer {self.token}"})

        def read():
            try:
                with urllib.request.urlopen(req, timeout=120) as resp:
                    for line in resp:
                        if line.startswith(b"data: "):
                            seen.append(json.loads(line[6:]))
            except OSError:
                pass
        threading.Thread(target=read, daemon=True).start()
        wait(lambda: seen and seen[0]["type"] == "hello", "the event stream")

    def close(self):
        self.proc.terminate()
        try:
            self.proc.wait(10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        self.srv.close()


def wait(cond, what, timeout=60.0):
    end = time.time() + timeout
    while time.time() < end:
        if cond():
            return
        time.sleep(0.05)
    raise TimeoutError(f"timed out waiting for {what}")


VOLATILE = {"at", "ts", "updated", "asked", "since", "time", "started", "elapsed_s", "version", "pid", "created",
            "modified", "disk_free", "ui_bytes", "free", "duration_s", "elapsed", "t0", "latency_s", "prompt_cache_key",
            "session_id", "transcript_sha", "src_hash", "model_latency_s", "turn_id", "suggestion_turn", "home",
            "detail"}


def norm(value, side: Side):
    text = json.dumps(value, ensure_ascii=False)
    for i, sid in enumerate(side.sids):
        text = text.replace(sid, f"<SID{i}>")
    text = text.replace(str(side.root), "<ROOT>")
    text = re.sub(r"http://127\.0\.0\.1:\d+", "<URL>", text)
    text = re.sub(r"127\.0\.0\.1:\d+", "<HOST>", text)
    text = re.sub(r"\d{8}-\d{6}-[0-9a-f]{6}", "<NEWSID>", text)
    text = text.replace("TokenCode", "Freehand").replace("tokencode", "freehand")
    text = re.sub(r"\b[0-9a-f]{40}\b", "<SHA>", text)
    text = re.sub(r"\b[0-9a-f]{32}\b", "<HEX>", text)
    text = re.sub(r"\| \d+\.\d+ min elapsed", "| <min> min elapsed", text)
    text = re.sub(r"(exit -?\d+ · |killed after |\[exit -?\d+, )\d+\.\d+s", r"\1<s>", text)
    text = re.sub(r'"\d+\.\ds"', '"<s>"', text)
    text = re.sub(r"date: \d{4}-\d{2}-\d{2}", "date: <date>", text)
    data = json.loads(text)
    return scrub(data)


def scrub(v):
    if isinstance(v, dict):
        return {k: ("<v>" if k in VOLATILE else scrub(x)) for k, x in v.items()}
    if isinstance(v, list):
        return [scrub(x) for x in v]
    return v


LIVE = {"context_tokens", "items", "model_calls", "commands", "cost", "context_share"}


def unlive(v):
    if isinstance(v, dict):
        return {k: ("<live>" if k in LIVE else unlive(x)) for k, x in v.items()}
    if isinstance(v, list):
        return [unlive(x) for x in v]
    return v


def merged(events):
    """Events with consecutive text, reasoning and output deltas joined: how a stream splits them is not behaviour."""
    out = []
    for e in events:
        e = dict(e)
        e.pop("seq", None)
        if out and e["type"] in ("text", "reasoning", "tool_output") and out[-1]["type"] == e["type"]:
            out[-1]["delta"] += e["delta"]
            continue
        out.append(e)
    return out


class Mismatch(AssertionError):
    pass


def same(label, a, b):
    x = json.dumps(a, indent=1, ensure_ascii=False, sort_keys=True)
    y = json.dumps(b, indent=1, ensure_ascii=False, sort_keys=True)
    if x != y:
        import difflib
        d = "\n".join(list(difflib.unified_diff(x.splitlines(), y.splitlines(), "freehand", "tokencode", lineterm=""))[:120])
        raise Mismatch(f"{label} differs:\n{d}")


class Pair:
    def __init__(self, script, **kw):
        tmp = Path(tempfile.mkdtemp(prefix="tokencode-web-"))
        self.tmp = tmp
        self.py = Side("py", tmp / "py", script, **kw)
        try:
            self.rs = Side("rs", tmp / "rs", script, **kw)
        except Exception:
            self.py.close()
            raise

    def both(self, fn):
        return fn(self.py), fn(self.rs)

    def check(self, label, fn, live=False):
        """Calls fn on each side and compares the normalised results. *live*: the state was read while a turn
        ran, when tokencode's counters are those of the turn's last saved step (its agent is in another process)."""
        a, b = self.both(fn)
        x, y = norm(a, self.py), norm(b, self.rs)
        if live:
            x, y = unlive(x), unlive(y)
        same(label, x, y)
        return a, b

    def events(self, label, sid_index=0, last="idle", live=False):
        def done(side):
            sid = side.sids[sid_index]
            wait(lambda: any(e["type"] == last for e in side.seen[sid][1:]), f"{side.name} {last}")
            return merged(side.seen[sid])
        a, b = self.both(done)
        x, y = norm(a, self.py), norm(b, self.rs)
        if live:
            x = [e if e.get("type") in ("idle", "turn_end", "hello") else unlive(e) for e in x]
            y = [e if e.get("type") in ("idle", "turn_end", "hello") else unlive(e) for e in y]
        same(label, x, y)
        for side in (self.py, self.rs):
            side.seen[side.sids[sid_index]][1:] = []

    def requests(self, label):
        a = [diff.scrub(norm(r, self.py)) for r in self.py.srv.requests]
        b = [diff.scrub(norm(r, self.rs)) for r in self.rs.srv.requests]
        same(label, a, b)

    def close(self):
        self.py.close()
        self.rs.close()
        if not ARGS.keep:
            shutil.rmtree(self.tmp, ignore_errors=True)
        else:
            print(f"  kept {self.tmp}")


def new_session(pair: Pair, body=None):
    def make(side):
        status, made = side.request("/api/sessions", body or {})
        if status == 200:
            side.sids.append(made["id"])
            side.listen(made["id"])
        return status, made
    return pair.check("POST /api/sessions", make)


def trust(pair: Pair):
    pair.check("POST /api/trust", lambda s: s.request("/api/trust", {"cwd": str(s.work), "trusted": True}))


def call(name, k, **args):
    return diff.call(name, k, **args)


def say(text):
    return diff.say(text)


# ---- scenarios ------------------------------------------------------------------------------------------------- #
@scenario
def security_and_static():
    pair = Pair([])
    try:
        pair.check("no token", lambda s: s.request("/api/state", token=False))
        pair.check("foreign host", lambda s: s.request("/api/state", headers={"Host": "evil.example:80"}))
        pair.check("foreign origin POST", lambda s: s.request("/api/trust", {"cwd": "/"}, headers={"Origin": "http://evil.example"}))

        def form(side):
            req = urllib.request.Request(side.base + "/api/trust", data=b"cwd=/", method="POST",
                                         headers={"Authorization": f"Bearer {side.token}",
                                                  "Content-Type": "application/x-www-form-urlencoded"})
            try:
                urllib.request.urlopen(req, timeout=10)
            except urllib.error.HTTPError as exc:
                return exc.code, json.loads(exc.read())
        pair.check("form POST", form)

        def login_link(side):
            req = urllib.request.Request(f"{side.base}/?token={side.token}")
            opener = urllib.request.build_opener(NoRedirect)
            try:
                opener.open(req, timeout=10)
            except urllib.error.HTTPError as exc:
                cookie = exc.headers.get("Set-Cookie", "")
                return exc.code, exc.headers.get("Location"), re.sub(r"=[^;]+;", "=<token>;", re.sub(r"_\d+=", "_<port>=", cookie))
        pair.check("token link", login_link)
        pair.check("wrong token link", lambda s: s.request("/?token=nope", token=False))

        def page(side):
            req = urllib.request.Request(side.base + "/", headers={"Authorization": f"Bearer {side.token}"})
            with urllib.request.urlopen(req, timeout=10) as resp:
                body = resp.read().decode()
                return resp.headers.get("Content-Type"), resp.headers.get("Content-Security-Policy"), \
                    'data-theme="dark"' in body
        pair.check("index page", page)
        pair.check("unknown route", lambda s: s.request("/api/nothing"))
        pair.check("unknown session", lambda s: s.request("/api/sessions/nope"))
        pair.check("bad json", lambda s: s.request("/api/sessions", None) if False else raw_post(s, b"{nope"))
    finally:
        pair.close()


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):
        return None


def raw_post(side, body: bytes):
    req = urllib.request.Request(side.base + "/api/sessions", data=body, method="POST",
                                 headers={"Authorization": f"Bearer {side.token}", "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            return resp.status, json.loads(resp.read())
    except urllib.error.HTTPError as exc:
        return exc.code, json.loads(exc.read())


@scenario
def chat_turn_with_a_command_then_a_reply():
    script = [[call("bash", 1, command="echo hi > made.txt && cat made.txt")], [say("Made **made.txt**.")],
              [say("Second answer.")]]
    pair = Pair(script)
    try:
        pair.check("GET /api/state before", lambda s: s.request("/api/state"))
        pair.check("POST /api/sessions untrusted", lambda s: s.request("/api/sessions", {}))
        trust(pair)
        new_session(pair)
        pair.check("POST message", lambda s: s.request(f"/api/sessions/{s.sids[0]}/message", {"text": "make a file"}))
        pair.events("events of the first turn")
        pair.check("GET session", lambda s: s.request(f"/api/sessions/{s.sids[0]}"))
        pair.check("POST second message", lambda s: s.request(f"/api/sessions/{s.sids[0]}/message", {"text": "and again"}))
        pair.events("events of the second turn")
        pair.check("GET session after two turns", lambda s: s.request(f"/api/sessions/{s.sids[0]}"))
        pair.check("GET /api/state after", lambda s: s.request("/api/state"))
        pair.check("GET changes", lambda s: s.request(f"/api/sessions/{s.sids[0]}/changes"))
        pair.check("GET context", lambda s: s.request(f"/api/sessions/{s.sids[0]}/context"))
        pair.check("GET rewind-preview", lambda s: s.request(f"/api/sessions/{s.sids[0]}/rewind-preview?n=0"))
        pair.check("GET search", lambda s: s.request("/api/search?q=again"))
        pair.check("GET files", lambda s: s.request("/api/files?q=made"))
        pair.check("GET file-info", lambda s: s.request(f"/api/sessions/{s.sids[0]}/file-info?path=made.txt"))
        pair.check("GET file-preview", lambda s: s.request(f"/api/sessions/{s.sids[0]}/file-preview?path=made.txt"))
        pair.check("GET outside file", lambda s: s.request(f"/api/sessions/{s.sids[0]}/file-info?path=/etc/hostname"))
        pair.check("POST title", lambda s: s.request(f"/api/sessions/{s.sids[0]}/title", {"title": "  A   name "}))
        pair.check("POST pin", lambda s: s.request(f"/api/sessions/{s.sids[0]}/flag", {"name": "pinned", "on": True}))
        pair.check("POST config effort", lambda s: s.request(f"/api/sessions/{s.sids[0]}/config",
                                                            {"key": "reasoning_effort", "value": "low"}))
        pair.check("POST config bad", lambda s: s.request(f"/api/sessions/{s.sids[0]}/config", {"key": "x", "value": 1}))
        pair.events("events of the edits", last="flags")
        pair.check("GET /api/state pinned", lambda s: s.request("/api/state"))
        pair.check("POST undo", lambda s: s.request(f"/api/sessions/{s.sids[0]}/undo", {}))
        pair.check("made.txt after undo", lambda s: (s.work / "made.txt").exists())
        pair.check("POST rewind", lambda s: s.request(f"/api/sessions/{s.sids[0]}/rewind",
                                                     {"n": 1, "what": "conversation"}))
        pair.check("POST branch", lambda s: s.request(f"/api/sessions/{s.sids[0]}/branch", {"n": 0}))
        pair.requests("requests to the model")
    finally:
        pair.close()


@scenario
def shell_command_is_shared_with_the_next_message():
    pair = Pair([[say("Seen.")]])
    try:
        trust(pair)
        new_session(pair)
        pair.check("POST shell", lambda s: s.request(f"/api/sessions/{s.sids[0]}/shell", {"command": "echo shared; echo err >&2"}))
        pair.check("POST message", lambda s: s.request(f"/api/sessions/{s.sids[0]}/message", {"text": "what did I run?"}))
        pair.events("events")
        pair.check("GET session", lambda s: s.request(f"/api/sessions/{s.sids[0]}"))
        pair.requests("requests to the model")
    finally:
        pair.close()


@scenario
def stop_a_running_command():
    pair = Pair([[call("bash", 1, command="echo started; sleep 30")], [say("after")]])
    try:
        trust(pair)
        new_session(pair)
        pair.check("POST message", lambda s: s.request(f"/api/sessions/{s.sids[0]}/message", {"text": "wait"}))

        def stop(side):
            sid = side.sids[0]
            wait(lambda: any(e["type"] == "tool_output" for e in side.seen[sid]), "the command's output")
            return side.request(f"/api/sessions/{sid}/interrupt", {})
        pair.check("POST interrupt", stop)
        pair.events("events of a stopped turn")
        pair.check("GET session", lambda s: s.request(f"/api/sessions/{s.sids[0]}"))
        pair.requests("requests to the model")
    finally:
        pair.close()


@scenario
def messages_sent_while_the_model_works():
    script = [[call("bash", 1, command="sleep 2")], [say("Took it into account.")], [say("Queued one done.")]]
    pair = Pair(script)
    try:
        trust(pair)
        new_session(pair)
        pair.check("POST message", lambda s: s.request(f"/api/sessions/{s.sids[0]}/message", {"text": "work"}))

        def more(side):
            sid = side.sids[0]
            wait(lambda: any(e["type"] == "tool_start" for e in side.seen[sid]), "the command")
            a = side.request(f"/api/sessions/{sid}/message", {"text": "also this", "mode": "steer"})
            b = side.request(f"/api/sessions/{sid}/message", {"text": "then this", "mode": "queue"})
            c = side.request(f"/api/sessions/{sid}/message", {"text": "not this", "mode": "queue"})
            d = side.request(f"/api/sessions/{sid}/unqueue", {"text": "not this"})
            return a, b, c, d
        pair.check("messages while busy", more, live=True)
        pair.events("events", live=True)
        pair.check("GET session", lambda s: s.request(f"/api/sessions/{s.sids[0]}"))
        pair.requests("requests to the model")
    finally:
        pair.close()


@scenario
def settings_and_workbench():
    pair = Pair([[say("ok")]], git=True)
    try:
        trust(pair)
        pair.check("GET settings", lambda s: s.request("/api/settings"))
        pair.check("POST settings theme", lambda s: s.request("/api/settings", {"key": "web_theme", "value": "light"}))
        pair.check("POST settings bad", lambda s: s.request("/api/settings", {"key": "web_theme", "value": "blue"}))
        pair.check("POST mcp add", lambda s: s.request("/api/mcp", {"name": "demo", "command_line": "demo-server --x 'a b'",
                                                                   "pairs_line": "A=1"}))
        pair.check("POST mcp remove", lambda s: s.request("/api/mcp", {"name": "demo", "remove": True}))
        pair.check("GET commands", lambda s: s.request("/api/commands"))
        pair.check("POST model-icons", lambda s: s.request("/api/model-icons", {"models": ["gpt-6.1-sol", "claude-opus-5-5", "zzz"]}))
        pair.check("GET model icon", lambda s: s.request("/api/model-icons/openai.svg"))
        pair.check("POST projects", lambda s: s.request("/api/projects", {"path": str(s.work), "remove": True}))
        pair.check("GET state after hiding", lambda s: s.request("/api/state"))
        pair.check("POST projects back", lambda s: s.request("/api/projects", {"path": str(s.work)}))
        new_session(pair)
        pair.check("POST message", lambda s: s.request(f"/api/sessions/{s.sids[0]}/message", {"text": "hi"}))
        pair.events("events")
        sess = lambda s: f"session={s.sids[0]}"
        pair.check("GET workbench files", lambda s: s.request(f"/api/workbench/files?{sess(s)}"))
        pair.check("GET workbench git", lambda s: s.request(f"/api/workbench/git?{sess(s)}"))
        pair.check("GET workbench git-diff", lambda s: s.request(f"/api/workbench/git-diff?{sess(s)}&path=README.md"))
        pair.check("GET workbench git-summary", lambda s: s.request(f"/api/workbench/git-summary?{sess(s)}&pr=0"))
        pair.check("GET workbench scripts", lambda s: s.request(f"/api/workbench/scripts?{sess(s)}"))
        pair.check("POST workbench scripts", lambda s: s.request("/api/workbench/scripts", {"session": s.sids[0], "items": [{"name": "t", "command": "make test"}]}))
        pair.check("POST workbench state", lambda s: s.request("/api/workbench/state", {"changes": {"theme": "x", "freehand.drafts": {"a": "1"}}, "client": "c", "seq": 1}))
        pair.check("POST workbench state old", lambda s: s.request("/api/workbench/state", {"changes": {"freehand.drafts": {"a": "2"}}, "client": "c", "seq": 1}))
        pair.check("GET workbench state", lambda s: s.request("/api/workbench/state"))
        pair.check("GET workbench usage", lambda s: s.request("/api/workbench/usage"))
        pair.check("GET workbench connections", lambda s: s.request("/api/workbench/connections"))
        pair.check("GET workbench advanced", lambda s: s.request("/api/workbench/advanced"))
        pair.check("POST workbench advanced bad", lambda s: s.request("/api/workbench/advanced", {"values": {"api_base": "http://example.com"}}))
        pair.check("GET workbench health", lambda s: s.request("/api/workbench/health"))
        pair.check("POST git stage", lambda s: (s.work.joinpath("new.txt").write_text("x\n"),
                                                s.request("/api/workbench/git", {"session": s.sids[0], "action": "stage", "paths": ["new.txt"]}))[1])
        pair.check("GET workbench git staged", lambda s: s.request(f"/api/workbench/git?{sess(s)}"))

        def terminal(side):
            started = side.request("/api/workbench/terminal", {"session": side.sids[0], "action": "start"})[1]
            tid = started["id"]
            side.request("/api/workbench/terminal", {"session": side.sids[0], "action": "input", "id": tid, "text": "echo $((40+2))\r"})
            wait(lambda: "42" in side.request(f"/api/workbench/terminals?{sess(side)}&id={tid}")[1]["items"][0]["output"], "terminal output")
            closed = side.request("/api/workbench/terminal", {"session": side.sids[0], "action": "close", "id": tid})
            return sorted(started), closed
        pair.check("terminal", terminal)
        pair.check("POST delete", lambda s: s.request(f"/api/sessions/{s.sids[0]}/delete", {}))
        pair.events("events of the delete", last="deleted")
        pair.check("GET workbench trash", lambda s: s.request("/api/workbench/trash"))
    finally:
        pair.close()


@scenario
def no_project_session():
    pair = Pair([[say("in a workspace")]])
    try:
        new_session(pair, {"no_project": True})
        pair.check("POST message", lambda s: s.request(f"/api/sessions/{s.sids[0]}/message", {"text": "hello"}))
        pair.events("events")
        pair.check("GET state no project", lambda s: s.request("/api/state?no_project=1"))
        pair.check("GET workbench workspaces", lambda s: s.request("/api/workbench/workspaces"))
        pair.requests("requests to the model")
    finally:
        pair.close()


PNG = ("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")


@scenario
def images_are_sent_kept_and_shown():
    pair = Pair([[say("A pixel.")], [say("Again.")]])
    try:
        trust(pair)
        new_session(pair)
        pair.check("POST message with an image", lambda s: s.request(f"/api/sessions/{s.sids[0]}/message",
                                                                     {"text": "what is it?", "images": [{"name": "p.png", "data": PNG}]}))
        pair.events("events")
        pair.check("GET session", lambda s: s.request(f"/api/sessions/{s.sids[0]}"))
        pair.check("GET image", lambda s: s.request(f"/api/sessions/{s.sids[0]}/images/0001.png"))
        pair.check("POST again with the kept picture", lambda s: s.request(f"/api/sessions/{s.sids[0]}/message",
                                                                          {"text": "and now?", "pictures": ["0001.png"]}))
        pair.events("events of the second")
        pair.check("bad image", lambda s: s.request(f"/api/sessions/{s.sids[0]}/message", {"text": "x", "images": [{"data": "%%%"}]}))
        pair.requests("requests to the model")
    finally:
        pair.close()


@scenario
def title_and_next_question():
    pair = Pair([[say("The answer.")], [say("**Title: Counting sheep.**")], [say("count goats next")]],
                settings={"session_titles": "auto", "next_question": True})
    try:
        trust(pair)
        new_session(pair)
        pair.check("POST message", lambda s: s.request(f"/api/sessions/{s.sids[0]}/message", {"text": "count sheep"}))
        pair.events("events", last="title")

        def ask(side):
            state = side.request(f"/api/sessions/{side.sids[0]}")[1]["state"]
            first = side.request(f"/api/sessions/{side.sids[0]}/suggestion", {"turn": state["suggestion_turn"]})
            wait(lambda: any(e["type"] == "suggestion" for e in side.seen[side.sids[0]]), "the suggestion")
            again = side.request(f"/api/sessions/{side.sids[0]}/suggestion", {"turn": state["suggestion_turn"]})
            stale = side.request(f"/api/sessions/{side.sids[0]}/suggestion", {"turn": "old"})
            return first, again, stale
        pair.check("suggestion", ask)
        pair.events("suggestion event", last="suggestion")
        pair.requests("requests to the model")
    finally:
        pair.close()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--freehand", required=True)
    parser.add_argument("--python", required=True)
    parser.add_argument("--tokencode", required=True)
    parser.add_argument("--keep", action="store_true")
    parser.add_argument("scenarios", nargs="*")
    parser.parse_args(namespace=ARGS)
    ARGS.tokencode = str(Path(ARGS.tokencode).resolve())
    diff.ARGS.freehand = ARGS.freehand
    sys.path.insert(0, str(Path(ARGS.freehand) / "tests"))
    names = ARGS.scenarios or list(SCENARIOS)
    failed = []
    for name in names:
        try:
            SCENARIOS[name]()
            print(f"ok    {name}", flush=True)
        except Exception as exc:  # noqa: BLE001
            failed.append(name)
            print(f"FAIL  {name}\n{exc if isinstance(exc, Mismatch) else traceback.format_exc()}", flush=True)
    print(f"\n{len(names) - len(failed)} of {len(names)} scenarios match" + (f"; failed: {' '.join(failed)}" if failed else ""))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
