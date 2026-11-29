#!/usr/bin/env python3
"""Functional test CLI for prev.

Subcommands:
  corpus   pull the MDX test corpus (official fixtures + real dictionaries)
           from a remote host and unpack it
  run      start prev against fixtures and exercise the CLI, parser, HTTP,
           WebSocket, hot-reload and multi-dictionary contracts
  ui       run the browser workflow with Playwright (keyboard, focus, picker)
  list     list test ids

Examples:
  prevtest.py corpus --host cloud --dest ~/divi-corpus --large
  prevtest.py run --binary target/release/prev --corpus ~/divi-corpus
  prevtest.py run --suite cli,parse --json out.json --junit out.xml
  prevtest.py ui --artifacts ./artifacts

Only the Python standard library is required for `corpus` and `run`.
`ui` needs playwright (`pip install playwright`) and a Chromium binary
(defaults to /usr/bin/chromium, override with PREV_CHROMIUM).
"""

import argparse
import base64
import hashlib
import http.client as http_client
import http.server as http_server
import io
import json
import os
import random
import re
import shutil
import socket
import statistics
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_BIN = ROOT / "target" / "release" / "prev"
DEFAULT_CORPUS = Path(os.environ.get("PREV_TEST_CORPUS", Path.home() / "divi-corpus"))
DEFAULT_BASE = "/mdx-preview"
UTILS_SOURCE = (ROOT / "src" / "static" / "utils.js").read_text()

FIXTURES = [
    "basic",
    "big5",
    "compact",
    "gbk",
    "halfwidth",
    "lzo1x",
    "utf16",
    "utf16nonbmp",
    "version12",
    "version12utf16",
]

CORPUS_FILES = {
    "machine-translate/machine-translate.mdx": "/data/dicts/fin-tech/machine-translate.mdx",
    "usage-qa/英语用法问答.mdx": "/data/dicts/usage_qa/英语用法问答.mdx",
    "usage-qa/英语用法问答.mdd": "/data/dicts/usage_qa/英语用法问答.mdd",
}
CORPUS_LARGE = {
    "bigdict/bigdict.mdx": "/data/dicts/英汉大3/bigdict.mdx",
}

SUITES = ["cli", "parse", "http", "ws", "reload", "multi", "perf", "ai", "aiui", "ui"]
DEFAULT_SUITES = ["cli", "parse", "http", "ws", "reload", "multi", "ai"]

class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


_opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect())


# --------------------------------------------------------------------- helpers


class Failure(AssertionError):
    pass


def check(cond, msg):
    if not cond:
        raise Failure(msg)


def eq(got, want, what):
    if got != want:
        raise Failure(f"{what}: expected {want!r}, got {got!r}")


def contains(haystack, needle, what):
    if needle not in haystack:
        raise Failure(f"{what}: {needle!r} not found in {preview(haystack)}")


def preview(value, limit=300):
    text = value if isinstance(value, str) else repr(value)
    text = text.replace("\n", "\\n")
    return text[:limit] + ("…" if len(text) > limit else "")


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_port(host, port, timeout=10):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.3):
                return True
        except OSError:
            time.sleep(0.02)
    return False


class Resp:
    def __init__(self, status, headers, body):
        self.status = status
        self.headers = {k.lower(): v for k, v in headers.items()}
        self.body = body

    @property
    def text(self):
        return self.body.decode("utf-8", "replace")


def http(url, headers=None, timeout=10):
    req = urllib.request.Request(url, headers=headers or {})
    try:
        with _opener.open(req, timeout=timeout) as r:
            return Resp(r.status, dict(r.headers), r.read())
    except urllib.error.HTTPError as e:
        return Resp(e.code, dict(e.headers), e.read())


# ------------------------------------------------------------------- websocket


class WS:
    """Minimal RFC6455 client: text frames only, no extensions."""

    def __init__(self, host, port, path, origin=None, timeout=5):
        self.host = host
        self.port = port
        self.sock = socket.create_connection((host, port), timeout=timeout)
        key = base64.b64encode(os.urandom(16)).decode()
        lines = [
            f"GET {path} HTTP/1.1",
            f"Host: {host}:{port}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {key}",
            "Sec-WebSocket-Version: 13",
        ]
        if origin is not None:
            lines.append(f"Origin: {origin}")
        self.sock.sendall(("\r\n".join(lines) + "\r\n\r\n").encode())
        head = self._read_until(b"\r\n\r\n", timeout)
        self.status = int(head.split(b" ", 2)[1])
        self._next_id = 1
        if self.status == 101:
            self.sock.settimeout(timeout)

    def _read_until(self, marker, timeout):
        self.sock.settimeout(timeout)
        data = b""
        while marker not in data:
            chunk = self.sock.recv(4096)
            if not chunk:
                break
            data += chunk
        return data

    def _recv(self, n):
        data = b""
        while len(data) < n:
            chunk = self.sock.recv(n - len(data))
            if not chunk:
                raise EOFError("websocket closed")
            data += chunk
        return data

    def send(self, obj):
        payload = json.dumps(obj, ensure_ascii=False).encode()
        header = bytearray([0x81])
        n = len(payload)
        if n < 126:
            header.append(0x80 | n)
        elif n < 65536:
            header.append(0x80 | 126)
            header += struct.pack(">H", n)
        else:
            header.append(0x80 | 127)
            header += struct.pack(">Q", n)
        mask = os.urandom(4)
        header += mask
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        self.sock.sendall(bytes(header) + masked)

    def recv(self, timeout=5):
        self.sock.settimeout(timeout)
        while True:
            b1, b2 = self._recv(2)
            opcode = b1 & 0x0F
            length = b2 & 0x7F
            if length == 126:
                length = struct.unpack(">H", self._recv(2))[0]
            elif length == 127:
                length = struct.unpack(">Q", self._recv(8))[0]
            masked = b2 & 0x80
            mask = self._recv(4) if masked else None
            payload = self._recv(length)
            if mask:
                payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
            if opcode == 9:  # ping
                self.sock.sendall(bytes([0x8A, 0x80]) + os.urandom(4))
                continue
            if opcode == 8:
                raise EOFError("websocket closed by peer")
            if opcode == 1:
                return json.loads(payload.decode())

    def rpc(self, method, params=None, dict_id=0, timeout=5):
        rid = self._next_id
        self._next_id += 1
        self.send({"id": rid, "method": method, "dict": dict_id, "params": params or []})
        deadline = time.time() + timeout
        while time.time() < deadline:
            msg = self.recv(max(0.1, deadline - time.time()))
            if msg.get("id") == rid:
                return msg
        raise Failure(f"no reply to {method} within {timeout}s")

    def event(self, name, timeout=5):
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                msg = self.recv(max(0.1, deadline - time.time()))
            except (socket.timeout, TimeoutError):
                break
            if msg.get("event") == name:
                return msg
        raise Failure(f"no {name!r} event within {timeout}s")

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


# ---------------------------------------------------------------------- server


class Server:
    def __init__(self, ctx, paths, base=DEFAULT_BASE, env=None, extra=None, port=None):
        self.ctx = ctx
        self.paths = [str(p) for p in paths]
        self.base = base
        self.env = env
        self.extra = extra or []
        self.port = port or free_port()
        self.proc = None
        self.lines = []
        self.err_lines = []

    def start(self):
        cmd = [str(self.ctx.binary)] + self.paths + ["--port", str(self.port)]
        if self.base is not None:
            cmd += ["--base", self.base]
        cmd += self.extra
        env = os.environ.copy()
        env.pop("PREVIEW_BASE", None)
        for key in ("PREV_AI_URL", "PREV_AI_MODEL", "PREV_AI_KEY"):
            env.pop(key, None)
        if self.env:
            env.update(self.env)
        self.cmd = cmd
        self.proc = subprocess.Popen(
            cmd,
            cwd=str(self.ctx.workdir),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
            env=env,
        )
        import threading

        def pump(stream, sink):
            for line in iter(stream.readline, ""):
                sink.append(line.rstrip())

        threading.Thread(target=pump, args=(self.proc.stdout, self.lines), daemon=True).start()
        threading.Thread(target=pump, args=(self.proc.stderr, self.err_lines), daemon=True).start()
        if not wait_port("127.0.0.1", self.port, 10):
            self.stop()
            raise Failure(f"server did not listen: cmd={cmd}\nstdout={self.logs()}")
        self.ctx.servers.append(self)
        return self

    @property
    def origin(self):
        return f"http://127.0.0.1:{self.port}"

    @property
    def mount(self):
        b = (self.base or "").strip()
        if b and not b.startswith("/"):
            b = "/" + b
        return b.rstrip("/")

    def url(self, path="/"):
        if path.startswith("http"):
            return path
        return self.origin + self.mount + path

    def get(self, path, headers=None, timeout=10):
        return http(self.url(path), headers, timeout)

    def ws(self, origin=None):
        return WS("127.0.0.1", self.port, (self.base or "") + "/api/v1/ws/", origin=origin)

    def wait_line(self, needle, timeout=10):
        deadline = time.time() + timeout
        while time.time() < deadline:
            for line in self.lines:
                if needle in line:
                    return line
            time.sleep(0.02)
        raise Failure(f"no line containing {needle!r}; stdout={self.lines} stderr={self.err_lines}")

    def logs(self):
        return "stdout=" + " | ".join(self.lines) + " stderr=" + " | ".join(self.err_lines)

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        if self in self.ctx.servers:
            self.ctx.servers.remove(self)


# ------------------------------------------------------------------- test core


class Test:
    def __init__(self, suite, name, fn):
        self.suite = suite
        self.name = name
        self.id = f"{suite}.{name}"
        self.fn = fn


TESTS = []


def test(suite, name):
    def deco(fn):
        TESTS.append(Test(suite, name, fn))
        return fn

    return deco


class Result:
    def __init__(self, ident, suite, status, seconds, detail=""):
        self.id = ident
        self.suite = suite
        self.status = status
        self.seconds = seconds
        self.detail = detail

    def as_dict(self):
        return {
            "id": self.id,
            "suite": self.suite,
            "status": self.status,
            "seconds": round(self.seconds, 3),
            "detail": self.detail,
        }


class Ctx:
    def __init__(self, args):
        self.binary = Path(args.binary).expanduser().resolve()
        self.corpus = Path(args.corpus).expanduser().resolve()
        self.verbose = args.verbose
        self.keep = args.keep
        self.servers = []
        stamp = time.strftime("%Y%m%d-%H%M%S")
        self.artifacts = Path(args.artifacts).expanduser().resolve() if args.artifacts else None
        if self.artifacts:
            self.artifacts.mkdir(parents=True, exist_ok=True)
        base = Path(args.workdir).expanduser() if args.workdir else None
        if base:
            base.mkdir(parents=True, exist_ok=True)
            self.workdir = base / f"prevtest-{stamp}"
        else:
            self.workdir = Path(tempfile.mkdtemp(prefix=f"prevtest-{stamp}-"))
        self.workdir.mkdir(parents=True, exist_ok=True)
        self.gen = self.workdir / "gen"
        self.gen.mkdir(parents=True, exist_ok=True)
        self.metrics = {}

    def fixture(self, name):
        root = self.corpus / "fixtures" / name
        files = sorted(root.rglob("*.mdx")) if root.exists() else []
        if not files:
            raise Failure(f"missing fixture {name!r} under {root}; run: prevtest.py corpus")
        return files[0]

    def dict_file(self, name, filename):
        p = self.corpus / "dicts" / name / filename
        if not p.exists():
            raise Failure(f"missing dictionary {p}; run: prevtest.py corpus")
        return p

    def server(self, paths, **kwargs):
        srv = Server(self, paths, **kwargs)
        return srv.start()

    def stop_servers(self):
        for srv in list(self.servers):
            srv.stop()

    def cleanup(self):
        self.stop_servers()
        if not self.keep and not self.artifacts:
            shutil.rmtree(self.workdir, ignore_errors=True)


def run_cli(ctx, args, env=None, timeout=20):
    e = os.environ.copy()
    e.pop("PREVIEW_BASE", None)
    if env:
        e.update(env)
    return subprocess.run(
        [str(ctx.binary)] + args,
        capture_output=True,
        text=True,
        timeout=timeout,
        env=e,
    )


# ------------------------------------------------------------------ generated


def slug(text, limit=40):
    out = re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")
    return out[:limit] or "test"


def build_fixtures(ctx):
    g = ctx.gen
    basic = ctx.fixture("basic").read_bytes()
    swift = ctx.dict_file("machine-translate", "machine-translate.mdx")

    def mkdir(name):
        p = g / name
        if p.exists():
            shutil.rmtree(p)
        p.mkdir(parents=True)
        return p

    bad = mkdir("bad")
    (bad / "good.mdx").write_bytes(basic)
    (bad / "broken.mdx").write_bytes(basic[: max(16, len(basic) // 2)])
    (bad / "junk.mdx").write_bytes(bytes(random.Random(7).randrange(256) for _ in range(1024)))
    (bad / "zero.mdx").write_bytes(b"")

    only = mkdir("only-bad")
    (only / "junk.mdx").write_bytes(b"\x00" * 4096)

    # Names must not collide with the random workdir prefix: the picker filter
    # matches dictionary name *and* path, so a one-letter name like "b" would
    # match every row whenever the temp directory happens to contain that letter.
    multi = mkdir("multi")
    multi.mkdir(exist_ok=True)
    shutil.copyfile(swift, multi / "alpha.mdx")
    shutil.copyfile(ctx.fixture("basic"), multi / "beta.mdx")

    hot = mkdir("hot")
    shutil.copyfile(swift, hot / "hot.mdx")
    (hot / "hot.css").write_text("body{color:#111}\n")

    same = mkdir("same")
    a = same / "a"
    b = same / "b"
    a.mkdir()
    b.mkdir()
    shutil.copyfile(swift, a / "a.mdx")
    shutil.copyfile(ctx.fixture("basic"), b / "b.mdx")
    (a / "same.css").write_text("body{color:red}\n")
    (b / "same.css").write_text("body{color:blue}\n")

    nested = mkdir("nested")
    (nested / "x" / "deep").mkdir(parents=True)
    shutil.copyfile(swift, nested / "x" / "deep" / "one.mdx")
    shutil.copyfile(ctx.fixture("basic"), nested / "two.mdx")

    mkdir("empty")


# ---------------------------------------------------------------- cli suite


@test("cli", "version")
def _(ctx):
    p = run_cli(ctx, ["--version"])
    eq(p.returncode, 0, "exit code")
    check(re.match(r"^prev \d+\.\d+\.\d+ \(built \d{4}-\d{2}-\d{2}", p.stdout), f"version output {p.stdout!r}")
    eq(p.stderr, "", "stderr")


@test("cli", "help")
def _(ctx):
    p = run_cli(ctx, ["--help"])
    eq(p.returncode, 0, "exit code")
    contains(p.stdout, "usage: prev", "help text")
    contains(p.stdout, "--base", "help text")
    contains(p.stdout, "PREVIEW_BASE", "help text")


@test("cli", "no_args")
def _(ctx):
    p = run_cli(ctx, [])
    eq(p.returncode, 2, "exit code")
    contains(p.stderr, "invalid arguments", "stderr")


@test("cli", "missing_path")
def _(ctx):
    p = run_cli(ctx, ["/nonexistent/dictionary.mdx"])
    eq(p.returncode, 1, "exit code")
    contains(p.stderr, "no such file or directory", "stderr")


@test("cli", "not_mdx")
def _(ctx):
    f = ctx.workdir / "note.txt"
    f.write_text("not a dictionary")
    p = run_cli(ctx, [str(f)])
    eq(p.returncode, 1, "exit code")
    contains(p.stderr, "not an .mdx file", "stderr")


@test("cli", "bad_port")
def _(ctx):
    p = run_cli(ctx, [str(ctx.fixture("basic")), "--port", "notanumber"])
    eq(p.returncode, 2, "exit code")


@test("cli", "empty_dir")
def _(ctx):
    p = run_cli(ctx, [str(ctx.gen / "empty")])
    eq(p.returncode, 1, "exit code")
    contains(p.stderr, "no .mdx files found", "stderr")


@test("cli", "port_busy")
def _(ctx):
    port = free_port()
    with socket.socket() as s:
        s.bind(("127.0.0.1", port))
        s.listen(1)
        p = run_cli(ctx, [str(ctx.fixture("basic")), "--port", str(port)])
    eq(p.returncode, 1, "exit code")
    contains(p.stderr, "cannot listen", "stderr")


@test("cli", "banner_single")
def _(ctx):
    srv = ctx.server([ctx.dict_file("machine-translate", "machine-translate.mdx")])
    line = srv.wait_line("headwords from")
    check(re.search(r"prev: \d+ headwords from ", line), f"banner {line!r}")


@test("cli", "export_text")
def _(ctx):
    out = ctx.gen / "export.jsonl"
    p = run_cli(ctx, [str(ctx.fixture("basic")), "--export-text", str(out)])
    eq(p.returncode, 0, "exit code")
    lines = out.read_text(encoding="utf-8").splitlines()
    check(len(lines) > 0, "no exported entries")
    rows = [json.loads(line) for line in lines]
    check(all({"dict", "k_id", "word", "text"} <= set(r) for r in rows), "missing field")
    check(all(r["text"].strip() for r in rows), "blank text row")
    contains(p.stderr, f"exported {len(lines)} entries", "stderr summary")
    eq(p.stdout, "", "stdout stays clean with a file target")


@test("cli", "export_text_stdout")
def _(ctx):
    p = run_cli(ctx, [str(ctx.fixture("basic")), "--export-text", "-"])
    eq(p.returncode, 0, "exit code")
    rows = [json.loads(line) for line in p.stdout.splitlines()]
    check(len(rows) > 0, "no entries on stdout")
    contains(p.stderr, "exported", "summary goes to stderr")


@test("cli", "banner_multi")
def _(ctx):
    srv = ctx.server([ctx.gen / "multi"])
    line = srv.wait_line("dictionaries")
    check(re.search(r"prev: 2 dictionaries, \d+ entries", line), f"banner {line!r}")


@test("cli", "dedupe_inputs")
def _(ctx):
    f = ctx.dict_file("machine-translate", "machine-translate.mdx")
    srv = ctx.server([str(f), str(f.parent)])
    line = srv.wait_line("headwords from")
    check("dictionaries" not in line, f"duplicate file loaded twice: {line!r}")


@test("cli", "recursive_dir")
def _(ctx):
    srv = ctx.server([ctx.gen / "nested"])
    line = srv.wait_line("dictionaries")
    contains(line, "2 dictionaries", "recursive discovery")


@test("cli", "base_normalize")
def _(ctx):
    srv = ctx.server([ctx.fixture("basic")], base="mdx-preview/")
    r = http(srv.origin + "/")
    eq(r.status, 302, "root redirect")
    eq(r.headers["location"], "/mdx-preview/", "location")
    eq(srv.get("/").status, 200, "index under normalized base")


@test("cli", "base_root")
def _(ctx):
    srv = ctx.server([ctx.fixture("basic")], base="")
    eq(srv.get("/").status, 200, "index at site root")
    eq(http(srv.origin + "/api/parser").status, 200, "api at site root")


@test("cli", "env_base")
def _(ctx):
    srv = ctx.server([ctx.fixture("basic")], base="/ignored", env={"PREVIEW_BASE": "/envbase"})
    eq(srv.get("/").status, 200, "cli base index")
    eq(http(srv.origin + "/envbase/api/parser").status, 404, "--base must win")
    via_env = ctx.server([ctx.fixture("basic")], base=None, env={"PREVIEW_BASE": "/envbase"})
    eq(http(via_env.origin + "/envbase/api/parser").status, 200, "env default applies without --base")


@test("cli", "skip_corrupt")
def _(ctx):
    srv = ctx.server([ctx.gen / "bad"])
    data = srv.get("/api/parser").text
    check(data.count('"id"') == 1, f"only good.mdx should load: {preview(data)}")
    deadline = time.time() + 3
    while time.time() < deadline and not any("skipping" in x for x in srv.err_lines):
        time.sleep(0.05)
    check(any("skipping" in x for x in srv.err_lines), f"no skip diagnostics: {srv.err_lines}")


@test("cli", "all_corrupt")
def _(ctx):
    p = run_cli(ctx, [str(ctx.gen / "only-bad")])
    eq(p.returncode, 1, "exit code")
    contains(p.stderr + p.stdout, "skipping", "diagnostics")
    contains(p.stderr, "no readable dictionaries", "stderr")


# -------------------------------------------------------------- parse suite


def parse_fixture(ctx, name):
    srv = ctx.server([ctx.fixture(name)])
    data = json.loads(srv.get("/api/parser").text)
    eq(len(data["dicts"]), 1, f"{name}: dictionary count")
    d = data["dicts"][0]
    check(d["count"] > 0, f"{name}: entry count")
    ws = srv.ws()
    try:
        reply = ws.rpc("suggest_words", ["", 0, False])
        check(reply.get("error") is None, f"{name}: suggest error {reply}")
        items = reply["result"]["items"]
        check(len(items) > 0, f"{name}: empty headword list")
        word = items[0][0]
        check(word.strip() != "", f"{name}: empty first headword")
        check("\ufffd" not in word, f"{name}: replacement char in {word!r}")
        item = srv.get(f"/api/d/0/item/{items[0][1]}")
        eq(item.status, 200, f"{name}: first entry")
        contains(item.text, "/api/d/0/res/", f"{name}: resource base")
        contains(item.text, "id=\"entry-body\"", f"{name}: item template")
        return srv, d, items
    finally:
        ws.close()


def fixture_test(name):
    def fn(ctx):
        srv, d, items = parse_fixture(ctx, name)
        eq(srv.get(f"/api/d/0/item/{d['count'] + 1}").status, 404, f"{name}: out-of-range id")

    return fn


for _name in ["basic", "big5", "gbk", "utf16", "utf16nonbmp", "version12", "version12utf16", "halfwidth", "compact"]:
    TESTS.append(Test("parse", _name, fixture_test(_name)))


@test("parse", "encodings")
def _(ctx):
    srv, _, items = parse_fixture(ctx, "gbk")
    eq([w for w, _ in items][:3], ["alpha", "beta", "gamma"], "gbk headwords")
    body = srv.get("/api/d/0/item/1").text
    check("\ufffd" not in body, "gbk: replacement char in entry")

    srv, _, items = parse_fixture(ctx, "big5")
    words = "".join(w for w, _ in items)
    check(any("\u4e00" <= c <= "\u9fff" for c in words), f"big5: no CJK headword in {preview(words)}")
    body = srv.get("/api/d/0/item/1").text
    check("\ufffd" not in body, "big5: replacement char in entry")


@test("parse", "utf16_entry_text")
def _(ctx):
    for name in ["utf16", "utf16nonbmp", "halfwidth", "compact"]:
        srv, _, items = parse_fixture(ctx, name)
        body = srv.get(f"/api/d/0/item/{items[0][1]}").text
        check("\ufffd" not in body, f"{name}: replacement chars in entry body")
        check("\x00" not in body, f"{name}: NUL bytes in entry body")


@test("parse", "utf16_surrogates")
def _(ctx):
    _, _, items = parse_fixture(ctx, "utf16nonbmp")
    joined = "".join(w for w, _ in items)
    check(any(ord(c) > 0xFFFF for c in joined), f"no non-BMP headword in {preview(joined)}")


@test("parse", "compact_html")
def _(ctx):
    srv, _, items = parse_fixture(ctx, "compact")
    item = srv.get(f"/api/d/0/item/{items[0][1]}")
    check("<" in item.text and ">" in item.text, "compact entry lost markup")
    css = srv.get("/api/d/0/res/test.css")
    eq(css.status, 200, "disk CSS next to .mdx")
    eq(css.headers.get("cache-control"), "no-store", "disk CSS cache policy")
    check("{" in css.text, "CSS body")


@test("parse", "lzo1x_rejected")
def _(ctx):
    srv = ctx.server([ctx.fixture("lzo1x")])
    ws = srv.ws()
    try:
        reply = ws.rpc("suggest_words", ["", 0, False])
        check(reply.get("error"), f"LZO dictionary should fail the index: {reply}")
        contains(str(reply["error"]), "LZO", "index error")
        item = srv.get("/api/d/0/item/1")
        eq(item.status, 500, "entry status")
        contains(item.text, "INDEX_ERROR", "entry body")
        eq(srv.get("/api/parser").status, 200, "process must stay alive")
    finally:
        ws.close()


# --------------------------------------------------------------- http suite


def two_dict_server(ctx):
    return ctx.server([ctx.dict_file("machine-translate", "machine-translate.mdx"), ctx.corpus / "dicts" / "usage-qa"])


@test("http", "index_and_dist")
def _(ctx):
    srv = two_dict_server(ctx)
    r = http(srv.origin + "/")
    eq(r.status, 302, "root redirect")
    index = srv.get("/")
    eq(index.status, 200, "index")
    eq(index.headers.get("cache-control"), "no-store", "index cache policy")
    contains(index.text, 'id="query"', "search box")
    contains(index.text, "autofocus", "autofocus")
    css = srv.get("/dist/site.css")
    eq(css.status, 200, "site.css")
    eq(css.headers.get("content-type"), "text/css; charset=utf-8", "css type")
    js = srv.get("/dist/utils.js")
    eq(js.status, 200, "utils.js")
    # The asset is served verbatim and builds URLs from PREVIEW_MOUNT, so it
    # must not be rewritten server-side whichever prefix is in use.
    eq(js.text, UTILS_SOURCE, "utils.js served verbatim")
    contains(index.text, 'href="dist/site.css"', "relative stylesheet")
    contains(index.text, 'window.PREVIEW_MOUNT = "/mdx-preview"', "mount injected")
    eq(srv.get("/dist/nope.js").status, 404, "unknown dist asset")
    # The scope covers `/mdx-preview/...` only; the bare prefix redirects instead
    # of 404 so a pasted URL without the trailing slash still works.
    bare = http(srv.origin + "/mdx-preview")
    eq(bare.status, 302, "bare prefix redirect")
    eq(bare.headers["location"], "/mdx-preview/", "bare prefix location")


@test("http", "parser_contract")
def _(ctx):
    srv = two_dict_server(ctx)
    r = srv.get("/api/parser")
    eq(r.status, 200, "parser status")
    eq(r.headers.get("content-type"), "application/json", "parser type")
    data = json.loads(r.text)
    eq(len(data["dicts"]), 2, "dictionary count")
    for i, d in enumerate(data["dicts"]):
        eq(d["id"], i, "sequential id")
        check(d["name"] and d["path"].endswith(".mdx"), f"dict metadata {d}")
        check(d["count"] > 0, f"count {d}")


@test("http", "item_bounds")
def _(ctx):
    srv = two_dict_server(ctx)
    eq(srv.get("/api/d/0/item/1").status, 200, "first entry")
    eq(srv.get("/api/d/0/item/0").status, 404, "id 0")
    eq(srv.get("/api/d/0/item/4294967295").status, 404, "max id")
    eq(srv.get("/api/d/9/item/1").status, 404, "unknown dictionary")
    contains(srv.get("/api/d/9/item/1").text, "unknown dictionary", "error body")


@test("http", "lookup")
def _(ctx):
    srv = two_dict_server(ctx)
    ws = srv.ws()
    try:
        word = ws.rpc("suggest_words", ["", 0, False])["result"]["items"][0][0]
    finally:
        ws.close()
    r = srv.get("/api/d/0/lookup/" + urllib.parse.quote(word, safe=""))
    eq(r.status, 200, "lookup status")
    data = json.loads(r.text)
    check(data["items"], f"lookup({word}) empty")
    eq(data["items"][0][0], word, "lookup first hit")
    miss = srv.get("/api/d/0/lookup/" + urllib.parse.quote("zzzz-no-such-word", safe=""))
    eq(json.loads(miss.text)["items"], [], "lookup miss")


@test("http", "traversal_and_misc")
def _(ctx):
    srv = two_dict_server(ctx)
    for path in ["/api/d/0/res/../README.md", "/api/d/0/res/..%2F..%2Fetc%2Fpasswd"]:
        status = srv.get(path).status
        check(status in (400, 404), f"traversal {path} -> {status}")
    eq(srv.get("/api/static/../Cargo.toml").status, 404, "removed static route")
    eq(srv.get("/favicon.ico").status, 204, "favicon")
    eq(srv.get("/no/such/route.png").status, 404, "unknown route")


def dict_id(srv, name):
    for d in json.loads(srv.get("/api/parser").text)["dicts"]:
        if d["name"] == name:
            return d["id"]
    raise Failure(f"dictionary {name!r} not loaded")


@test("http", "mdd_resource")
def _(ctx):
    # 英语用法问答.mdd carries \Bookerly-*.ttf; entries point at ate.css,
    # which this archive does not contain.
    srv = ctx.server([ctx.corpus / "dicts" / "usage-qa"])
    r = srv.get("/api/d/0/res/Bookerly-Regular.ttf")
    eq(r.status, 200, "mdd font")
    eq(r.headers.get("content-type"), "font/ttf", "mdd mime")
    check("max-age=3600" in r.headers.get("cache-control", ""), "mdd cache policy")
    check(r.body[:4] == b"\x00\x01\x00\x00", "mdd font bytes")
    eq(srv.get("/api/d/0/res/ate.css").status, 404, "missing mdd resource")


@test("http", "disk_per_dict")
def _(ctx):
    srv = ctx.server([ctx.gen / "same"])
    a = srv.get("/api/d/0/res/same.css", {"Referer": srv.origin + "/api/d/0/item/1"})
    b = srv.get("/api/d/1/res/same.css", {"Referer": srv.origin + "/api/d/1/item/1"})
    eq(a.status, 200, "dictionary a css")
    eq(b.status, 200, "dictionary b css")
    eq(a.text, "body{color:red}\n", "a css body")
    eq(b.text, "body{color:blue}\n", "b css body")
    eq(a.headers.get("cache-control"), "no-store", "disk override policy")


@test("http", "fallback_mdd_referer")
def _(ctx):
    srv = ctx.server([ctx.corpus / "dicts" / "usage-qa"])
    referer = srv.origin + "/mdx-preview/api/d/0/item/2"
    r = srv.get("/Bookerly-Regular.ttf", {"Referer": referer})
    eq(r.status, 200, "root-absolute mdd resource via referer")
    eq(r.headers.get("content-type"), "font/ttf", "mdd mime")


@test("http", "fallback_disk_referer")
def _(ctx):
    srv = ctx.server([ctx.gen / "same"])
    referer = srv.origin + "/mdx-preview/api/d/0/item/1"
    r = srv.get("/same.css", {"Referer": referer})
    eq(r.status, 200, "root-absolute disk resource via referer")
    eq(r.text, "body{color:red}\n", "referer dictionary")


# ----------------------------------------------------------------- ws suite


@test("ws", "suggest_paging")
def _(ctx):
    srv = ctx.server([ctx.dict_file("machine-translate", "machine-translate.mdx")])
    ws = srv.ws()
    try:
        first = ws.rpc("suggest_words", ["", 0, False])["result"]
        second = ws.rpc("suggest_words", ["", 20, False])["result"]
        eq(len(first["items"]), 20, "page size")
        eq(first["has_more"], True, "has_more")
        first_words = {w for w, _ in first["items"]}
        second_words = {w for w, _ in second["items"]}
        check(not (first_words & second_words), "pages overlap")
        desc = ws.rpc("suggest_words", ["", 0, True])["result"]
        check(desc["items"][0][0] != first["items"][0][0], "desc order differs")
    finally:
        ws.close()


@test("ws", "load_text_and_random")
def _(ctx):
    srv = ctx.server([ctx.dict_file("machine-translate", "machine-translate.mdx")])
    ws = srv.ws()
    try:
        text = ws.rpc("load_text", [1])["result"]
        check(isinstance(text, str) and len(text) > 0, f"load_text {preview(text)}")
        rnd = ws.rpc("random")["result"]
        check(1 <= rnd["k_id"], "random id")
        eq(ws.rpc("load_text", [rnd["k_id"]])["result"] != "", True, "random entry loads")
    finally:
        ws.close()


@test("ws", "initials_and_jump")
def _(ctx):
    srv = ctx.server([ctx.dict_file("machine-translate", "machine-translate.mdx")])
    count = json.loads(srv.get("/api/parser").text)["dicts"][0]["count"]
    ws = srv.ws()
    try:
        anchors = ws.rpc("initials", [10])["result"]
        eq(len(anchors), 10, "anchor count")
        eq(anchors[0][1], 0, "first anchor")
        eq(anchors[-1][1], count - 1, "last anchor")
        offsets = [a[1] for a in anchors]
        eq(offsets, sorted(set(offsets)), "anchors unique and ordered")
        eq(ws.rpc("jump", [100, False])["result"]["offset"], 100, "jump asc")
        eq(ws.rpc("jump", [100, True])["result"]["offset"], count - 1 - 100, "jump desc")
        eq(ws.rpc("jump", [10 ** 9, False])["result"]["offset"], count - 1, "jump clamped")
    finally:
        ws.close()


@test("ws", "errors")
def _(ctx):
    srv = ctx.server([ctx.dict_file("machine-translate", "machine-translate.mdx")])
    ws = srv.ws()
    try:
        eq(ws.rpc("nope")["error"], "unknown method", "unknown method")
        eq(ws.rpc("suggest_words", [""], dict_id=99)["error"], "unknown dictionary", "unknown dict")
        raw = ws.rpc("suggest_words", [""], dict_id=None)["error"]
        eq(raw, "unknown dictionary", "missing dict")
    finally:
        ws.close()


@test("ws", "redirect_broadcast")
def _(ctx):
    srv = ctx.server([ctx.gen / "multi"])
    a = srv.ws()
    b = srv.ws()
    try:
        a.send({"id": 777, "method": "redirect", "dict": 0, "params": [42]})
        ea = a.event("redirect", 3)
        eb = b.event("redirect", 3)
        for e in (ea, eb):
            eq(e["dict"], 0, "event dict")
            eq(e["params"], [42], "event params")
    finally:
        a.close()
        b.close()


@test("ws", "origin")
def _(ctx):
    srv = ctx.server([ctx.fixture("basic")])
    evil = WS("127.0.0.1", srv.port, "/mdx-preview/api/v1/ws/", origin="http://evil.example")
    eq(evil.status, 403, "cross-origin handshake")
    evil.close()
    same = srv.ws(origin=f"http://127.0.0.1:{srv.port}")
    eq(same.status, 101, "same-origin handshake")
    same.close()
    none = srv.ws()
    eq(none.status, 101, "no-origin handshake")
    none.close()


# ------------------------------------------------------------- reload suite


@test("reload", "css_js_events")
def _(ctx):
    srv = ctx.server([ctx.gen / "hot" / "hot.mdx", ctx.gen / "same" / "a" / "a.mdx"])
    ws = srv.ws()

    def drain(seconds=0.8):
        end = time.time() + seconds
        while time.time() < end:
            try:
                ws.recv(max(0.05, end - time.time()))
            except (socket.timeout, TimeoutError):
                return
            except EOFError:
                return

    try:
        (ctx.gen / "hot" / "edit.css").write_text("body{color:#222}\n")
        ev = ws.event("reload", 4)
        eq(ev["dict"], 0, "css reload dictionary")
        drain()
        (ctx.gen / "hot" / "ignored.txt").write_text("x")
        try:
            ws.event("reload", 1.2)
            raise Failure("txt write must not reload")
        except Failure as e:
            if "txt write" in str(e):
                raise
        (ctx.gen / "hot" / "edit.js").write_text("var a=1\n")
        ev = ws.event("reload", 4)
        eq(ev["dict"], 0, "js reload dictionary")
    finally:
        ws.close()


# -------------------------------------------------------------- multi suite


@test("multi", "isolation")
def _(ctx):
    srv = ctx.server([ctx.gen / "multi"])
    ws = srv.ws()
    try:
        words_a = [w for w, _ in ws.rpc("suggest_words", ["", 0, False], dict_id=0)["result"]["items"]]
        words_b = [w for w, _ in ws.rpc("suggest_words", ["", 0, False], dict_id=1)["result"]["items"]]
    finally:
        ws.close()
    only_a = [w for w in words_a if w not in words_b]
    check(only_a, "dictionaries share every headword")
    word = only_a[0]
    eq(json.loads(srv.get("/api/d/1/lookup/" + urllib.parse.quote(word, safe="")).text)["items"] or [], [], "cross-dict leak")
    item_a = srv.get("/api/d/0/item/1")
    item_b = srv.get("/api/d/1/item/1")
    contains(item_a.text, "/api/d/0/res/", "a resource base")
    contains(item_b.text, "/api/d/1/res/", "b resource base")


@test("multi", "switching_keeps_entry")
def _(ctx):
    srv = ctx.server([ctx.gen / "multi"])
    eq(srv.get("/api/d/0/item/1").status, 200, "a entry")
    eq(srv.get("/api/d/1/item/1").status, 200, "b entry")
    eq(srv.get("/api/d/0/item/1").status, 200, "a entry after b")


# --------------------------------------------------------------- perf suite


def percentile(values, pct):
    values = sorted(values)
    if not values:
        return 0.0
    k = min(len(values) - 1, int(round((pct / 100) * (len(values) - 1))))
    return values[k] * 1000


@test("perf", "swift_mt")
def _(ctx):
    perf_run(ctx, ctx.dict_file("machine-translate", "machine-translate.mdx"), name="machine-translate", budget_start=4.0, budget_item=80)


@test("perf", "bigdict")
def _(ctx):
    path = ctx.corpus / "dicts" / "bigdict" / "bigdict.mdx"
    if not path.exists():
        return "missing bigdict; run `prevtest.py corpus --large`"
    perf_run(ctx, path, name="bigdict", budget_start=10.0, budget_item=150)


def perf_run(ctx, path, name, budget_start, budget_item):
    t0 = time.time()
    srv = ctx.server([path])
    start = time.time() - t0
    entries = json.loads(srv.get("/api/parser").text)["dicts"][0]["count"]
    ws = srv.ws()
    try:
        t = time.time()
        reply = ws.rpc("suggest_words", ["", 0, False], timeout=30)
        index = time.time() - t
        check(reply.get("error") is None, f"{name}: index error {reply}")
        count = len(reply["result"]["items"])
        items = reply["result"]["items"]
        lat = []
        for _ in range(200):
            word = random.choice(items)[0]
            t = time.time()
            r = srv.get("/api/d/0/lookup/" + urllib.parse.quote(word, safe=""))
            lat.append(time.time() - t)
            eq(r.status, 200, "lookup during perf")
        rss = 0
        with open(f"/proc/{srv.proc.pid}/status") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    rss = int(line.split()[1]) // 1024
        metrics = {
            "entries": entries,
            "startup_s": round(start, 3),
            "index_s": round(index, 3),
            "page_size": count,
            "rss_mb": rss,
            "lookup_p50_ms": round(percentile(lat, 50), 2),
            "lookup_p95_ms": round(percentile(lat, 95), 2),
        }
        ctx.metrics[name] = metrics
        check(start < budget_start, f"{name}: startup {start:.2f}s > {budget_start}s")
        check(index < budget_start, f"{name}: index {index:.2f}s > {budget_start}s")
        check(percentile(lat, 50) < budget_item, f"{name}: p50 {percentile(lat, 50):.1f}ms")
    finally:
        ws.close()
        srv.stop()


# ------------------------------------------------------------------ ai suite


AI_DESCRIPTION = "在被子里放屁，还把被子盖住"
AI_STUB_LINES = [
    {"word": "Dutch oven", "gloss": "在被窝里放屁后把被子捂紧"},
    {"word": "sop up", "gloss": "用面包把盘里的汤汁擦干净"},
    {"word": "petrichor", "gloss": "雨后泥土的气味"},
    {"word": "say the opposite", "gloss": "故意反着说"},
    {"word": "talk over each other", "gloss": "抢着说话"},
]


def ai_chunk(content):
    return {
        "id": "chatcmpl-stub",
        "object": "chat.completion.chunk",
        "created": int(time.time()),
        "model": "stub",
        "choices": [{"index": 0, "delta": {"content": content}, "finish_reason": None}],
    }


class AiStub:
    """Threaded OpenAI-compatible SSE provider for /api/ai/find tests.

    normal: one NDJSON candidate per content chunk, `first_delay` after the
            request and `gap` apart, then a finish chunk and [DONE].
    500:    the request itself fails with a 500 and a JSON error body.
    hang:   the SSE response opens and never writes.
    """

    def __init__(self, first_delay=0.05, gap=0.08, lines=None, mode="normal", hang=30.0):
        self.first_delay = first_delay
        self.gap = gap
        self.lines = [dict(x) for x in (lines if lines is not None else AI_STUB_LINES)]
        self.mode = mode
        self.hang = hang
        self.requests = []
        self.sent = []
        self.first_sent_at = None
        self.done_at = None
        self.stopped = False
        stub = self

        class Handler(http_server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def do_POST(self):
                length = int(self.headers.get("content-length") or 0)
                body = self.rfile.read(length)
                stub.requests.append(
                    {
                        "path": self.path,
                        "body": body.decode("utf-8", "replace"),
                        "auth": self.headers.get("authorization"),
                        "at": time.monotonic(),
                    }
                )
                if stub.mode == "500":
                    payload = b'{"error":{"message":"stub upstream failure"}}'
                    self.send_response(500)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                    self.close_connection = True
                    return
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Connection", "close")
                self.end_headers()
                self.close_connection = True
                if stub.mode == "hang":
                    time.sleep(stub.hang)
                    return
                try:
                    time.sleep(stub.first_delay)
                    for line in list(stub.lines):
                        if stub.stopped:
                            break
                        chunk = ai_chunk(json.dumps(line, ensure_ascii=False) + "\n")
                        self.wfile.write(("data: " + json.dumps(chunk, ensure_ascii=False) + "\n\n").encode("utf-8"))
                        self.wfile.flush()
                        stub.sent.append(line["word"])
                        if stub.first_sent_at is None:
                            stub.first_sent_at = time.monotonic()
                        time.sleep(stub.gap)
                    tail = {
                        "id": "chatcmpl-stub",
                        "object": "chat.completion.chunk",
                        "created": int(time.time()),
                        "model": "stub",
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                    }
                    self.wfile.write(("data: " + json.dumps(tail) + "\n\n").encode())
                    self.wfile.write(b"data: [DONE]\n\n")
                    self.wfile.flush()
                    stub.done_at = time.monotonic()
                except (BrokenPipeError, ConnectionResetError):
                    pass

        self.httpd = http_server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.httpd.daemon_threads = True
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    @property
    def url(self):
        return f"http://127.0.0.1:{self.httpd.server_address[1]}/v1/chat/completions"

    def stop(self):
        self.stopped = True
        self.httpd.shutdown()
        self.httpd.server_close()


class AiEvent:
    __slots__ = ("event", "data", "at")

    def __init__(self, event, data, at):
        self.event = event
        self.data = data
        self.at = at


class AiStream:
    """Streaming POST client for /api/ai/find; also records byte counts."""

    def __init__(self, url, body, timeout=25):
        parts = urllib.parse.urlsplit(url)
        self.conn = http_client.HTTPConnection(parts.hostname, parts.port, timeout=timeout)
        payload = json.dumps(body, ensure_ascii=False).encode("utf-8")
        self.started = time.monotonic()
        self.conn.request(
            "POST",
            parts.path + (("?" + parts.query) if parts.query else ""),
            body=payload,
            headers={
                "Content-Type": "application/json",
                "Accept": "text/event-stream",
                "Content-Length": str(len(payload)),
            },
        )
        self.resp = self.conn.getresponse()
        self.status = self.resp.status
        self.headers = {k.lower(): v for k, v in self.resp.getheaders()}
        self.bytes = 0

    def events(self):
        name, data = None, []
        while True:
            raw = self.resp.readline()
            if not raw:
                break
            self.bytes += len(raw)
            at = time.monotonic()
            line = raw.decode("utf-8", "replace").rstrip("\r\n")
            if not line:
                if name or data:
                    yield AiEvent(name or "message", "\n".join(data), at)
                name, data = None, []
                continue
            if line.startswith(":"):
                continue
            field, _, value = line.partition(":")
            if value.startswith(" "):
                value = value[1:]
            if field == "event":
                name = value
            elif field == "data":
                data.append(value)
        if name or data:
            yield AiEvent(name or "message", "\n".join(data), time.monotonic())

    def close(self):
        try:
            self.resp.close()
        finally:
            self.conn.close()

    def body_text(self):
        return self.resp.read().decode("utf-8", "replace")


def ai_find(srv, q, timeout=25):
    return AiStream(srv.url("/api/ai/find"), {"q": q}, timeout=timeout)


def ai_expect_status(stream, want, what="ai find status"):
    if stream.status != want:
        raise Failure(f"{what}: expected {want}, got {stream.status} ({preview(stream.body_text())})")


def ai_server(ctx, stub, paths=None):
    env = {"PREV_AI_URL": stub.url, "PREV_AI_MODEL": "stub-model"}
    return ctx.server(paths or [ctx.fixture("basic")], env=env)


@test("ai", "stream_order")
def _(ctx):
    stub = AiStub(first_delay=0.05, gap=0.05)
    try:
        srv = ai_server(ctx, stub)
        stream = ai_find(srv, AI_DESCRIPTION)
        try:
            ai_expect_status(stream, 200)
            check(
                stream.headers.get("content-type", "").startswith("text/event-stream"),
                f"content type {stream.headers.get('content-type')!r}",
            )
            eq(stream.headers.get("cache-control"), "no-store", "cache policy")
            events = list(stream.events())
            size = stream.bytes
        finally:
            stream.close()
        names = [e.event for e in events]
        eq(names.count("candidate"), 5, f"candidate events: {names}")
        eq(names[-1], "done", f"event order: {names}")
        check(all(n == "candidate" for n in names[:-1]), f"event order: {names}")
        payloads = [json.loads(e.data) for e in events[:-1]]
        eq([p["word"] for p in payloads], [line["word"] for line in AI_STUB_LINES], "candidate order")
        eq([p["gloss"] for p in payloads], [line["gloss"] for line in AI_STUB_LINES], "candidate glosses")
        for p in payloads:
            check({"word", "gloss", "dict", "k_id"} <= set(p), f"candidate fields {p}")
            check(isinstance(p["word"], str) and len(p["word"]) <= 64, f"word {p}")
            check(isinstance(p["gloss"], str) and len(p["gloss"]) <= 120, f"gloss {p}")
            check((p["dict"] is None) == (p["k_id"] is None), f"dict/k_id pairing {p}")
        done = json.loads(events[-1].data)
        eq(done["count"], 5, "done count")
        eq(done["cached"], False, "done cached")
        check(isinstance(done["ttft_ms"], int) and done["ttft_ms"] > 0, f"ttft_ms {done}")
        check(isinstance(done["provider_ms"], int) and done["provider_ms"] >= done["ttft_ms"], f"provider_ms {done}")
        check(size > 0, f"stream bytes {size}")
    finally:
        stub.stop()


@test("ai", "first_candidate_before_provider_done")
def _(ctx):
    stub = AiStub(first_delay=0.05, gap=0.15)
    try:
        srv = ai_server(ctx, stub)
        stream = ai_find(srv, AI_DESCRIPTION)
        try:
            ai_expect_status(stream, 200)
            it = stream.events()
            first = next(it)
            eq(first.event, "candidate", f"first event {first.event}")
            check(
                stub.done_at is None,
                "provider had finished before the first candidate reached the client",
            )
            rest = list(it)
        finally:
            stream.close()
        done = [e for e in rest if e.event == "done"]
        eq(len(done), 1, f"done events {[e.event for e in rest]}")
        check(done[0].at > first.at, "done precedes the first candidate")
        check(done[0].at - first.at >= 0.4, f"candidates arrived in one burst ({done[0].at - first.at:.3f}s)")
        eq(len([e for e in rest if e.event == "candidate"]), 4, "remaining candidates")
    finally:
        stub.stop()


@test("ai", "missing_env_gives_503")
def _(ctx):
    srv = ctx.server([ctx.fixture("basic")])
    stream = ai_find(srv, AI_DESCRIPTION)
    try:
        ai_expect_status(stream, 503)
    finally:
        stream.close()


@test("ai", "local_recall_without_provider")
def _(ctx):
    path = ctx.corpus / "dicts" / "profanity"
    mdx = sorted(path.rglob("*.mdx")) if path.exists() else []
    if not mdx:
        return "large corpus missing (prevtest.py corpus --large)"
    srv = ctx.server([mdx[0]])
    stream = ai_find(srv, "明天要是交不出报告我就死定了，可惜我帮不上你")
    try:
        ai_expect_status(stream, 200)
        events = list(stream.events())
    finally:
        stream.close()
    cands = [e for e in events if e.event == "candidate"]
    check(cands, f"recall produced no candidates: {[e.event for e in events]}")
    eq(events[-1].event, "done", f"last event {events[-1].event}")
    done = json.loads(events[-1].data)
    eq(done["provider_ms"], 0, "recall alone must not call the provider")
    payloads = [json.loads(e.data) for e in cands]
    eq(payloads[0]["word"], "ones ass is grass", "top recall hit")
    check(
        all(p["dict"] == 0 and p["k_id"] is not None for p in payloads),
        f"recall hits must resolve to entries: {payloads}",
    )


@test("ai", "provider_500_gives_error_event")
def _(ctx):
    stub = AiStub(mode="500")
    try:
        srv = ai_server(ctx, stub)
        stream = ai_find(srv, AI_DESCRIPTION)
        try:
            ai_expect_status(stream, 200)
            events = list(stream.events())
        finally:
            stream.close()
        errors = [e for e in events if e.event == "error"]
        eq(len(errors), 1, f"error events {[e.event for e in events]}")
        payload = json.loads(errors[0].data)
        check(isinstance(payload.get("message"), str) and payload["message"], f"error message {payload}")
        check(isinstance(payload.get("partial"), bool), f"error partial {payload}")
        eq(len(stub.requests), 1, "provider attempts")
    finally:
        stub.stop()


@test("ai", "bad_query_gives_400")
def _(ctx):
    stub = AiStub()
    try:
        srv = ai_server(ctx, stub)
        for q, what in ((("测" * 201), "201 chars"), ("   ", "whitespace only")):
            stream = ai_find(srv, q)
            try:
                ai_expect_status(stream, 400, f"{what} status")
            finally:
                stream.close()
        eq(len(stub.requests), 0, "provider was called for an invalid query")
    finally:
        stub.stop()


@test("ai", "cache_hit")
def _(ctx):
    stub = AiStub(first_delay=0.03, gap=0.02)
    try:
        srv = ai_server(ctx, stub)
        first = ai_find(srv, AI_DESCRIPTION)
        try:
            ai_expect_status(first, 200)
            first_events = list(first.events())
        finally:
            first.close()
        first_done = json.loads(first_events[-1].data)
        eq(first_done["cached"], False, "first call cached flag")
        second = ai_find(srv, AI_DESCRIPTION)
        try:
            ai_expect_status(second, 200)
            second_events = list(second.events())
        finally:
            second.close()
        second_done = json.loads(second_events[-1].data)
        eq(second_done["cached"], True, "second call cached flag")
        eq(second_done["ttft_ms"], 0, "cache hit ttft")
        eq(second_done["count"], 5, "cache hit count")
        eq(
            [json.loads(e.data)["word"] for e in second_events if e.event == "candidate"],
            [line["word"] for line in AI_STUB_LINES],
            "cache hit words",
        )
        eq(len(stub.requests), 1, "provider calls across two identical queries")
    finally:
        stub.stop()


def run_ai_ui(ctx, args):
    try:
        from playwright.sync_api import sync_playwright
    except ImportError:
        return [Result("aiui.import", "aiui", "skip", 0.0, "playwright not installed (pip install playwright)")]

    executable = os.environ.get("PREV_CHROMIUM", "/usr/bin/chromium")
    if not Path(executable).exists():
        executable = None

    stub = AiStub(first_delay=0.05, gap=0.25)
    srv = None
    out = []

    def step_result(name, seconds, status="pass", detail=""):
        out.append(Result(f"aiui.{name}", "aiui", status, seconds, detail))

    try:
        srv = ai_server(ctx, stub, [ctx.dict_file("machine-translate", "machine-translate.mdx")])
        ws = srv.ws()
        try:
            items = ws.rpc("suggest_words", ["", 0, False], timeout=30)["result"]["items"]
        finally:
            ws.close()
        resolved = items[0][0]
        hit = srv.get("/api/d/0/lookup/" + urllib.parse.quote(resolved, safe=""))
        eq(hit.status, 200, "resolved word lookup")
        check(json.loads(hit.text)["items"], f"fixture word {resolved!r} does not resolve")
        stub.lines = [
            {"word": resolved, "gloss": "词典里有的词"},
            {"word": "zzzz-no-such-entry", "gloss": "词典里没有"},
            {"word": "qqqq-no-such-entry", "gloss": "也没有"},
        ]

        with sync_playwright() as pw:
            try:
                browser = pw.chromium.launch(headless=True, executable_path=executable, args=["--no-sandbox"])
            except Exception as e:
                return [Result("aiui.launch", "aiui", "skip", 0.0, f"cannot launch chromium: {e}")]
            page = browser.new_page(viewport={"width": 1280, "height": 820})
            context = page.context
            page_errors = []
            page.on("pageerror", lambda e: page_errors.append(str(e)))
            try:
                context.grant_permissions(["clipboard-read", "clipboard-write"])
            except Exception:
                pass

            def step(name, fn):
                t = time.time()
                try:
                    fn()
                    step_result(name, time.time() - t)
                except Exception as e:
                    step_result(name, time.time() - t, "fail", str(e))
                    raise

            try:
                page.goto(srv.url("/"), wait_until="load")
                step("focus", lambda: page.wait_for_function(
                    "document.activeElement && document.activeElement.id === 'query'"))
                step("baseline", lambda: page.wait_for_selector(".word-row", timeout=8000))

                def enter_mode():
                    page.fill("#query", "a")
                    page.wait_for_timeout(350)
                    page.keyboard.press("Alt+a")
                    page.wait_for_timeout(200)
                    check("AI 查词" in page.inner_text("#status"), "Alt+A did not enter AI mode")

                step("alt_a_enters", enter_mode)

                def first_row():
                    page.fill("#query", AI_DESCRIPTION)
                    page.keyboard.press("Enter")
                    page.wait_for_selector(".word-row.ai", timeout=8000)
                    check(stub.done_at is None, "all rows arrived only after the provider finished")
                    check(page.locator(".word-row.ai").count() >= 1, "no AI rows")

                step("first_row_progressive", first_row)

                def all_rows():
                    page.wait_for_function(
                        "() => document.querySelectorAll('.word-row.ai').length >= 3", timeout=8000)
                    words = page.eval_on_selector_all(".word-row.ai", "els => els.map(e => e.dataset.word)")
                    eq(words, [line["word"] for line in stub.lines], "AI row order")

                step("rows_append", all_rows)

                def resolved_click():
                    page.locator(".word-row.ai").nth(0).click()
                    page.wait_for_timeout(700)
                    src = page.get_attribute("#entry", "src") or ""
                    check("/api/d/0/item/" in src, f"resolved row did not open the entry ({src})")

                step("resolved_row_opens", resolved_click)

                def unresolved_click():
                    page.locator(".word-row.ai").nth(1).click()
                    page.wait_for_timeout(300)
                    check("已复制" in page.inner_text("#status"), "unresolved row did not copy")

                step("unresolved_row_copies", unresolved_click)

                def esc_restores():
                    page.keyboard.press("Escape")
                    page.wait_for_timeout(500)
                    check("AI 查词" not in page.inner_text("#status"), "Esc did not leave AI mode")
                    eq(page.input_value("#query"), "a", "query after Esc")
                    eq(page.locator(".word-row.ai").count(), 0, "AI rows after Esc")
                    check(page.locator(".word-row").count() > 0, "normal rows after Esc")

                step("esc_restores", esc_restores)

                if page_errors:
                    step_result("page_errors", 0, "fail", "; ".join(page_errors))
                else:
                    step_result("page_errors", 0)
            except Exception:
                pass
            finally:
                browser.close()
    except Exception as e:
        step_result("setup", 0, "fail", f"{type(e).__name__}: {e}")
    finally:
        if srv:
            srv.stop()
        stub.stop()
    return out


# ------------------------------------------------------------------ ui suite


def run_ui(ctx, args):
    try:
        from playwright.sync_api import sync_playwright
    except ImportError:
        return [Result("ui.import", "ui", "skip", 0.0, "playwright not installed (pip install playwright)")]

    srv = ctx.server([ctx.gen / "multi"])
    base_url = srv.url("/")
    out = []
    shot_dir = None
    if ctx.artifacts:
        shot_dir = ctx.artifacts / "ui"
        shot_dir.mkdir(parents=True, exist_ok=True)

    executable = os.environ.get("PREV_CHROMIUM", "/usr/bin/chromium")
    if not Path(executable).exists():
        executable = None

    current = {"name": "ui.start"}

    def step_result(name, seconds, status="pass", detail=""):
        out.append(Result(f"ui.{name}", "ui", status, seconds, detail))

    with sync_playwright() as pw:
        try:
            browser = pw.chromium.launch(headless=True, executable_path=executable, args=["--no-sandbox"])
        except Exception as e:
            return [Result("ui.launch", "ui", "skip", 0.0, f"cannot launch chromium: {e}")]
        page = browser.new_page(viewport={"width": 1280, "height": 820})
        page_errors = []
        page.on("pageerror", lambda e: page_errors.append(str(e)))

        def shot(name):
            if shot_dir:
                page.screenshot(path=str(shot_dir / f"{name}.png"), full_page=True)

        def step(name, fn):
            current["name"] = name
            t = time.time()
            try:
                fn()
                shot(name)
                step_result(name, time.time() - t)
            except Exception as e:
                shot(name + "-failed")
                if shot_dir:
                    (shot_dir / f"{name}-failed.html").write_text(page.content())
                step_result(name, time.time() - t, "fail", str(e))
                raise

        try:
            page.goto(base_url, wait_until="load")
            step("focus", lambda: page.wait_for_function("document.activeElement && document.activeElement.id === 'query'"))
            step("word_list", lambda: page.wait_for_selector(".word-row", timeout=8000))
            step("status", lambda: check(page.locator("#status").inner_text().find("词条") >= 0, "status text"))

            def filtered():
                page.fill("#query", "a")
                page.wait_for_timeout(350)
                rows = page.locator(".word-row")
                check(rows.count() > 0, "filtered list empty")
                texts = [rows.nth(i).inner_text() for i in range(min(rows.count(), 20))]
                check(all("a" in t.lower() for t in texts), f"rows not filtered: {texts[:3]}")
                check(page.locator(".word-row mark").count() > 0, "no highlight")
            step("filter_highlight", filtered)

            def keyboard_pick():
                page.keyboard.press("Escape")
                page.wait_for_timeout(250)
                page.keyboard.press("ArrowDown")
                page.keyboard.press("ArrowDown")
                page.keyboard.press("Enter")
                page.wait_for_timeout(600)
                src = page.get_attribute("#entry", "src") or ""
                check("/api/d/0/item/" in src, f"iframe src {src}")
                eq(page.evaluate("document.activeElement.id"), "query", "focus after pick")
            step("keyboard_pick", keyboard_pick)

            def random_key():
                before = page.input_value("#query")
                page.keyboard.press("F5")
                page.wait_for_timeout(700)
                after = page.input_value("#query")
                check(after != "", "F5 left query empty")
                check(page.get_attribute("#entry", "src") not in (None, "", "about:blank"), "F5 loaded nothing")
            step("f5_random", random_key)

            def shortcuts():
                page.keyboard.press("Control+l")
                page.wait_for_timeout(50)
                eq(page.evaluate("document.activeElement.id"), "query", "Ctrl+L focus")
                order = page.inner_text("#sort-btn")
                page.keyboard.press("Alt+r")
                page.wait_for_timeout(350)
                check(page.inner_text("#sort-btn") != order, "Alt+R did not toggle order")
            step("shortcuts", shortcuts)

            def browse_mode():
                page.keyboard.press("Alt+v")
                page.wait_for_timeout(200)
                check("浏览模式" in page.inner_text("#status"), "Alt+V did not turn browse on")
                before = page.get_attribute("#entry", "src")
                page.keyboard.press("ArrowDown")
                page.wait_for_timeout(700)
                after = page.get_attribute("#entry", "src") or ""
                check("/api/d/" in after and after != before, f"browse did not open on ArrowDown ({before} -> {after})")
                page.keyboard.press("Alt+v")
                page.wait_for_timeout(200)
                check("浏览模式" not in page.inner_text("#status"), "Alt+V did not turn browse off")
                page.keyboard.press("ArrowDown")
                page.wait_for_timeout(600)
                eq(page.get_attribute("#entry", "src") or "", after, "ArrowDown opened an entry with browse off")
            step("browse_mode", browse_mode)

            def union_mode():
                page.fill("#query", "a")
                page.wait_for_timeout(700)
                single = page.locator(".word-row").count()
                page.keyboard.press("Alt+m")
                page.wait_for_timeout(1000)
                check("联合查词" in page.inner_text("#status"), "Alt+M did not turn union on")
                check(page.locator(".word-row").count() >= single, "union shrank the list")
                check(page.locator(".word-dict").count() > 0, "union rows carry no dictionary badge")
                page.keyboard.press("Alt+m")
                page.wait_for_timeout(900)
                check("联合查词" not in page.inner_text("#status"), "Alt+M did not turn union off")
                eq(page.locator(".word-dict").count(), 0, "badges survived union off")
            step("union_mode", union_mode)

            def picker():
                page.keyboard.press("Control+p")
                page.wait_for_timeout(200)
                check(page.evaluate("!document.getElementById('dict-pop').hidden"), "picker not open")
                page.fill("#dict-filter", "beta")
                page.wait_for_timeout(100)
                eq(page.locator("#dict-list .dict-row").count(), 1, "picker filter")
                page.keyboard.press("Enter")
                page.wait_for_timeout(500)
                check("2/2" in page.inner_text("#status"), "dictionary did not switch")
                eq(page.evaluate("document.activeElement.id"), "query", "focus after picker")
            step("dict_picker", picker)

            def alt_switch():
                page.keyboard.press("Alt+1")
                page.wait_for_timeout(500)
                check("1/2" in page.inner_text("#status"), "Alt+1 did not switch back")
            step("alt_digit", alt_switch)

            def history():
                page.keyboard.press("Escape")
                page.wait_for_timeout(250)
                page.locator(".word-row").nth(0).click()
                page.wait_for_timeout(500)
                first = page.get_attribute("#entry", "src") or ""
                page.keyboard.press("ArrowDown")
                page.keyboard.press("Enter")
                page.wait_for_timeout(600)
                second = page.get_attribute("#entry", "src") or ""
                check(second != first, f"second entry did not load ({first})")
                page.keyboard.press("Alt+ArrowLeft")
                page.wait_for_timeout(600)
                eq(page.get_attribute("#entry", "src"), first, "Alt+Left did not restore entry")
            step("history", history)

            def resize():
                before = page.evaluate("document.getElementById('sidebar').getBoundingClientRect().width")
                box = page.locator("#splitter").bounding_box()
                page.mouse.move(box["x"] + 2, box["y"] + 200)
                page.mouse.down()
                page.mouse.move(box["x"] + 92, box["y"] + 200, steps=8)
                page.mouse.up()
                page.wait_for_timeout(200)
                after = page.evaluate("document.getElementById('sidebar').getBoundingClientRect().width")
                check(abs(after - before) > 40, f"splitter did not move ({before} -> {after})")
                page.dblclick("#splitter")
                page.wait_for_timeout(150)
                reset = page.evaluate("document.getElementById('sidebar').getBoundingClientRect().width")
                check(abs(reset - 260) < 6, f"double-click reset {reset}")
            step("splitter", resize)

            def hot_reload():
                page.click(".word-row")
                page.wait_for_timeout(400)
                (ctx.gen / "multi" / "ui-hot.css").write_text("body{color:#123}\n")
                page.wait_for_timeout(1200)
                check("?t=" in (page.get_attribute("#entry", "src") or ""), "hot reload not applied")
            step("hot_reload", hot_reload)

            if page_errors:
                step_result("page_errors", 0, "fail", "; ".join(page_errors))
            else:
                step_result("page_errors", 0)
        except Exception:
            pass
        finally:
            browser.close()
    return out


# ------------------------------------------------------------------- outputs


def write_json(path, results):
    data = [r.as_dict() for r in results]
    Path(path).write_text(json.dumps(data, ensure_ascii=False, indent=2))


def write_junit(path, results):
    import xml.etree.ElementTree as ET

    suites = ET.Element("testsuites")
    by_suite = {}
    for r in results:
        by_suite.setdefault(r.suite, []).append(r)
    for suite, items in by_suite.items():
        el = ET.SubElement(
            suites,
            "testsuite",
            name=suite,
            tests=str(len(items)),
            failures=str(sum(1 for r in items if r.status == "fail")),
            skipped=str(sum(1 for r in items if r.status == "skip")),
            time=f"{sum(r.seconds for r in items):.3f}",
        )
        for r in items:
            case = ET.SubElement(el, "testcase", classname=suite, name=r.id, time=f"{r.seconds:.3f}")
            if r.status == "fail":
                ET.SubElement(case, "failure", message=r.detail[:2000])
            elif r.status == "skip":
                ET.SubElement(case, "skipped", message=r.detail)
    ET.ElementTree(suites).write(path, encoding="utf-8", xml_declaration=True)


def main():
    ap = argparse.ArgumentParser(description="prev functional test CLI")
    sub = ap.add_subparsers(dest="cmd", required=True)

    pc = sub.add_parser("corpus", help="pull and unpack the MDX test corpus")
    pc.add_argument("--host", default="cloud", help="ssh host with /data/dicts (default cloud)")
    pc.add_argument("--dest", default=str(DEFAULT_CORPUS))
    pc.add_argument("--large", action="store_true", help="also pull bigdict (79 MB)")
    pc.add_argument("--force", action="store_true")

    pr = sub.add_parser("run", help="run functional suites")
    pr.add_argument("--binary", default=str(DEFAULT_BIN))
    pr.add_argument("--corpus", default=str(DEFAULT_CORPUS))
    pr.add_argument("--suite", default=",".join(DEFAULT_SUITES), help="comma separated; default all but perf/ui")
    pr.add_argument("--filter", default="", help="regex on test id")
    pr.add_argument("--json", default="", help="write results as JSON")
    pr.add_argument("--junit", default="", help="write results as JUnit XML")
    pr.add_argument("--artifacts", default="", help="artifact directory (keeps workdir)")
    pr.add_argument("--workdir", default="", help="parent for the work directory")
    pr.add_argument("--keep", action="store_true")
    pr.add_argument("--verbose", action="store_true")
    pr.add_argument("--require-ui", action="store_true", help="treat a missing Playwright as failure")

    pl = sub.add_parser("list", help="list test ids")
    pl.add_argument("--suite", default=",".join(SUITES))

    args = ap.parse_args()
    if args.cmd == "corpus":
        return cmd_corpus(args)
    if args.cmd == "list":
        for t in TESTS:
            if t.suite in args.suite.split(","):
                print(t.id)
        return 0
    return cmd_run(args)


def cmd_corpus(args):
    dest = Path(args.dest).expanduser()
    raw = dest / "raw"
    fixtures = dest / "fixtures"
    dicts = dest / "dicts"
    for d in (raw, fixtures, dicts):
        d.mkdir(parents=True, exist_ok=True)

    print(f"corpus: {dest}")
    if not (fixtures / "basic").exists() or args.force:
        print(f"  pulling official fixtures from {args.host}:/data/dicts/mdx测试文件")
        blob = remote_tar(args.host, "/data/dicts/mdx测试文件", ["*.zip"])
        with tarfile.open(fileobj=io.BytesIO(blob)) as tf:
            tf.extractall(raw)
        for z in sorted(raw.glob("*.zip")):
            name = z.stem
            target = fixtures / name
            if target.exists() and not args.force:
                continue
            target.mkdir(parents=True, exist_ok=True)
            with zipfile.ZipFile(z) as zf:
                for member in zf.infolist():
                    base = Path(member.filename).name
                    if member.is_dir() or base.startswith("._") or not base:
                        continue
                    if Path(base).suffix.lower() not in (".mdx", ".mdd", ".css", ".js"):
                        continue
                    (target / base).write_bytes(zf.read(member))
            print(f"    {name}: {target}")

    items = dict(CORPUS_FILES)
    if args.large:
        items.update(CORPUS_LARGE)
    for rel, remote in items.items():
        out = dicts / rel
        if out.exists() and not args.force:
            continue
        out.parent.mkdir(parents=True, exist_ok=True)
        print(f"  pulling {remote} ({out.relative_to(dest)})")
        out.write_bytes(remote_cat(args.host, remote))

    missing = [n for n in FIXTURES if not any((fixtures / n).rglob("*.mdx"))]
    if missing:
        print(f"corpus: missing fixtures: {', '.join(missing)}", file=sys.stderr)
        return 1
    print("corpus: ok")
    return 0


def remote_tar(host, remote_dir, patterns):
    # patterns are shell globs expanded by the remote shell
    cmd = "cd " + shell_quote(remote_dir) + " && tar cf - " + " ".join(patterns)
    p = subprocess.run(["ssh", "-o", "BatchMode=yes", host, cmd], capture_output=True)
    if p.returncode != 0:
        raise SystemExit(f"ssh {host} failed: {p.stderr.decode('utf-8', 'replace')}")
    return p.stdout


def remote_cat(host, remote_path):
    p = subprocess.run(["ssh", "-o", "BatchMode=yes", host, "cat -- " + shell_quote(remote_path)], capture_output=True)
    if p.returncode != 0:
        raise SystemExit(f"ssh {host} failed for {remote_path}: {p.stderr.decode('utf-8', 'replace')}")
    return p.stdout


def shell_quote(text):
    return "'" + str(text).replace("'", "'\\''") + "'"


def cmd_run(args):
    suites = [s for s in args.suite.split(",") if s]
    if "all" in suites:
        suites = list(SUITES)
    unknown = [s for s in suites if s not in SUITES]
    if unknown:
        print(f"unknown suites: {', '.join(unknown)}", file=sys.stderr)
        return 2
    ctx = Ctx(args)
    if not ctx.binary.exists():
        print(f"binary not found: {ctx.binary}", file=sys.stderr)
        return 2
    build_fixtures(ctx)
    selected = [t for t in TESTS if t.suite in suites]
    if args.filter:
        rx = re.compile(args.filter)
        selected = [t for t in selected if rx.search(t.id)]
    results = []
    print(f"prevtest: {len(selected)} tests, binary={ctx.binary}, corpus={ctx.corpus}")
    try:
        for t in selected:
            start = time.time()
            try:
                detail = t.fn(ctx)
                status = "skip" if isinstance(detail, str) else "pass"
                results.append(Result(t.id, t.suite, status, time.time() - start, detail or ""))
                print(f"[{status}] {t.id} ({time.time() - start:.2f}s)" + (f" — {detail}" if detail else ""))
            except Failure as e:
                results.append(Result(t.id, t.suite, "fail", time.time() - start, str(e)))
                print(f"[FAIL] {t.id} ({time.time() - start:.2f}s)")
                print(f"       {e}")
            except Exception as e:
                results.append(Result(t.id, t.suite, "fail", time.time() - start, f"{type(e).__name__}: {e}"))
                print(f"[FAIL] {t.id} ({time.time() - start:.2f}s)")
                print(f"       {type(e).__name__}: {e}")
            finally:
                ctx.stop_servers()
        for extra, runner in (("aiui", run_ai_ui), ("ui", run_ui)):
            if extra not in suites:
                continue
            for r in runner(ctx, args):
                if r.status == "skip" and args.require_ui:
                    r.status = "fail"
                results.append(r)
                print(f"[{r.status}] {r.id}" + (f" — {r.detail}" if r.detail else ""))
    finally:
        ctx.cleanup()
    if ctx.metrics:
        print("metrics:")
        for name, m in ctx.metrics.items():
            print(f"  {name}: " + " ".join(f"{k}={v}" for k, v in m.items()))
    if args.json:
        write_json(args.json, results)
    if args.junit:
        write_junit(args.junit, results)
    failed = sum(1 for r in results if r.status == "fail")
    skipped = sum(1 for r in results if r.status == "skip")
    passed = sum(1 for r in results if r.status == "pass")
    print(f"summary: {passed} passed, {failed} failed, {skipped} skipped")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
