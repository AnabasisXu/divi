#!/usr/bin/env python3
"""Latency harness for prev's AI reverse lookup.

Implements the budgets and measurement discipline from
docs/plans/2026-11-28-ai-reverse-lookup.md (2.1-2.4):

  stub      L1: stub provider at a fixed cadence, measure prev's own overhead
  provider  L0/L2: real provider through prev, TTFT/provider_ms from done
  cache     L3: same description repeatedly, first-row p95 after warm-up
  ui        L2: browser marks ai:submit -> ai:first-row (optional, Playwright)
  selftest  stub + internal SSE parsers against a fake client, no prev

Only the Python standard library is required except for the optional ui mode.
Raw runs go to /data/artifacts/ai-bench/<mode>-<stamp>.json by default.

Examples:
  ai_latency.py selftest
  ai_latency.py stub --binary target/release/prev --dict ~/divi-corpus/dicts/machine-translate/machine-translate.mdx --runs 50
  ai_latency.py provider --url https://api.example/v1/chat/completions --model qwen2.5:7b --prev-url http://127.0.0.1:9090
  ai_latency.py cache --binary target/release/prev --dict ~/divi-corpus/dicts/machine-translate/machine-translate.mdx
  ai_latency.py cache --prev-url http://127.0.0.1:9090   # prev must already have a provider
  ai_latency.py ui --binary target/release/prev --dict ~/divi-corpus/dicts/machine-translate/machine-translate.mdx --runs 20
  ai_latency.py ui --prev-url http://127.0.0.1:9090 --runs 20   # prev must already have a provider
"""

import argparse
import http.client
import http.server
import io
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from pathlib import Path

ARTIFACTS = Path("/data/artifacts/ai-bench")
DEFAULT_BASE = "/mdx-preview"
DESCRIPTIONS = [
    "在被子里放屁，还把被子盖住",
    "用面包把盘子里的汤汁擦干净",
    "下雨前空气里那种潮湿的土味",
    "把对方的话故意说反来嘲讽",
    "一群人同时说话乱成一团",
]
STUB_LINES = [
    {"word": "Dutch oven", "gloss": "在被窝里放屁后把被子捂紧"},
    {"word": "sop up", "gloss": "用面包把盘里的汤汁擦干净"},
    {"word": "petrichor", "gloss": "雨后泥土的气味"},
    {"word": "say the opposite", "gloss": "故意反着说"},
    {"word": "talk over each other", "gloss": "抢着说话"},
]


# --------------------------------------------------------------------- helpers


def now():
    return time.monotonic()


def percentile(values, pct):
    """Nearest-rank percentile; empty input yields 0.0."""
    values = sorted(values)
    if not values:
        return 0.0
    k = max(0, min(len(values) - 1, int(-(-pct * len(values) // 100)) - 1))
    return values[k]


def summarize(samples):
    return {
        "count": len(samples),
        "p50": round(percentile(samples, 50), 2),
        "p95": round(percentile(samples, 95), 2),
        "max": round(max(samples), 2) if samples else 0.0,
    }


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_port(host, port, timeout=10.0):
    deadline = now() + timeout
    while now() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.25):
                return True
        except OSError:
            time.sleep(0.02)
    return False


def post_sse(base, path, body, timeout=25):
    """POST a JSON body and return (connection, response) unread."""
    url = base.rstrip("/") + path
    parts = urllib.parse.urlsplit(url)
    conn = http.client.HTTPConnection(parts.hostname, parts.port, timeout=timeout)
    payload = json.dumps(body, ensure_ascii=False).encode("utf-8")
    headers = {
        "Content-Type": "application/json",
        "Accept": "text/event-stream",
        "Content-Length": str(len(payload)),
    }
    conn.request("POST", parts.path + (("?" + parts.query) if parts.query else ""), body=payload, headers=headers)
    return conn, conn.getresponse()


class SseEvent:
    __slots__ = ("event", "data", "at")

    def __init__(self, event, data, at):
        self.event = event
        self.data = data
        self.at = at


class SseReader:
    """Incremental text/event-stream parser over a readline()-capable object."""

    def __init__(self, stream):
        self.stream = stream
        self.bytes = 0

    def events(self):
        name, data = None, []
        while True:
            raw = self.stream.readline()
            if not raw:
                break
            self.bytes += len(raw)
            at = now()
            line = raw.decode("utf-8", "replace").rstrip("\r\n")
            if not line:
                if name or data:
                    yield SseEvent(name or "message", "\n".join(data), at)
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
            yield SseEvent(name or "message", "\n".join(data), now())


# ---------------------------------------------------------------- stub provider


def _chunk(content):
    return {
        "id": "chatcmpl-stub",
        "object": "chat.completion.chunk",
        "created": int(time.time()),
        "model": "stub",
        "choices": [{"index": 0, "delta": {"content": content}, "finish_reason": None}],
    }


class StubProvider:
    """OpenAI-compatible SSE stub: one NDJSON candidate per content chunk.

    mode="normal" streams `lines` then a finish chunk and [DONE].
    mode="500" answers the request with a 500 and a JSON error body.
    mode="hang" opens the response and never writes.
    """

    def __init__(self, first_delay=0.05, gap=0.05, lines=None, mode="normal", hang=30.0):
        self.first_delay = first_delay
        self.gap = gap
        self.lines = [dict(x) for x in (lines if lines is not None else STUB_LINES)]
        self.mode = mode
        self.hang = hang
        self.requests = []
        self.first_sent_at = None
        self.done_at = None
        self.stopped = False
        stub = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                pass

            def do_POST(self):
                length = int(self.headers.get("content-length") or 0)
                body = self.rfile.read(length)
                stub.requests.append(
                    {
                        "path": self.path,
                        "body": body.decode("utf-8", "replace"),
                        "auth": self.headers.get("authorization"),
                        "at": now(),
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
                        payload = "data: " + json.dumps(_chunk(json.dumps(line, ensure_ascii=False) + "\n"), ensure_ascii=False)
                        self.wfile.write((payload + "\n\n").encode("utf-8"))
                        self.wfile.flush()
                        if stub.first_sent_at is None:
                            stub.first_sent_at = now()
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
                    stub.done_at = now()
                except (BrokenPipeError, ConnectionResetError):
                    pass

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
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


# ---------------------------------------------------------------------- runner


def stub_iteration(base, q, stub, timeout=25):
    """One /api/ai/find call; returns timings in ms plus raw event facts."""
    t0 = now()
    if stub is not None:
        stub.first_sent_at = None
    result = {
        "q": q,
        "status": None,
        "candidates": [],
        "errors": [],
        "first_ms": None,
        "done_ms": None,
        "overhead_ms": None,
        "bytes": 0,
        "done": None,
        "failure": "",
    }
    try:
        conn, resp = post_sse(base, "/api/ai/find", {"q": q}, timeout=timeout)
    except (OSError, http.client.HTTPException) as e:
        result["failure"] = f"{type(e).__name__}: {e}"
        return result
    result["status"] = resp.status
    reader = SseReader(resp)
    try:
        if resp.status != 200:
            body = resp.read()
            reader.bytes += len(body)
            result["failure"] = body.decode("utf-8", "replace")[:200]
            return result
        for ev in reader.events():
            if ev.event == "candidate":
                if result["first_ms"] is None:
                    result["first_ms"] = (ev.at - t0) * 1000
                    if stub is not None and stub.first_sent_at is not None:
                        result["overhead_ms"] = (ev.at - stub.first_sent_at) * 1000
                result["candidates"].append(json.loads(ev.data))
            elif ev.event == "error":
                result["errors"].append(json.loads(ev.data))
            elif ev.event == "done":
                result["done"] = json.loads(ev.data)
                result["done_ms"] = (ev.at - t0) * 1000
    except (OSError, http.client.HTTPException, ValueError) as e:
        result["failure"] = f"{type(e).__name__}: {e}"
    finally:
        result["bytes"] = reader.bytes
        conn.close()
    return result


def run_series(base, qs, stub, runs, warmup):
    # The query is unique per run: prev caches successful results, and a cache
    # hit would measure neither provider nor server streaming.
    for i in range(warmup):
        stub_iteration(base, f"{qs[i % len(qs)]} #w{i}", stub)
        time.sleep(0.02)
    samples = []
    for i in range(runs):
        samples.append(stub_iteration(base, f"{qs[i % len(qs)]} #{i}", stub))
    return samples


def spawn_prev(args, env_extra=None, dicts=None):
    if not args.binary:
        raise SystemExit("stub/provider/cache/ui need --prev-url, or --binary with --dict")
    dicts = dicts if dicts is not None else args.dict
    if not dicts:
        raise SystemExit("--binary needs at least one --dict (prev <path>... --port N)")
    port = args.port or free_port()
    cmd = [str(Path(args.binary).expanduser())] + [str(Path(d).expanduser()) for d in dicts]
    cmd += ["--port", str(port), "--base", DEFAULT_BASE]
    env = os.environ.copy()
    env.pop("PREVIEW_BASE", None)
    env.pop("PREV_AI_URL", None)
    env.pop("PREV_AI_MODEL", None)
    env.pop("PREV_AI_KEY", None)
    if env_extra:
        env.update(env_extra)
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env)
    if not wait_port("127.0.0.1", port, 15):
        proc.kill()
        out, err = proc.communicate(timeout=5)
        raise SystemExit(f"prev did not listen on {port}\nstdout={out}\nstderr={err}")
    return f"http://127.0.0.1:{port}{DEFAULT_BASE}", proc


def prev_base(args, env_extra=None):
    if args.prev_url:
        return args.prev_url.rstrip("/"), None
    return spawn_prev(args, env_extra)


def finish_record(args, mode, record, thresholds, samples, violations=None):
    violations = list(violations or [])
    errors = sum(1 for s in samples if s.get("failure") or s.get("status") != 200 or s.get("errors"))
    if errors:
        violations.append(f"{errors}/{len(samples)} runs failed, errored, or returned non-200")
    if not samples:
        violations.append("no samples collected")
    for key, limit in thresholds:
        if limit is None:
            continue
        stat = record["metrics"].get(key)
        if not stat or stat["count"] == 0:
            violations.append(f"{key}: no valid samples")
            continue
        if stat["p95"] > limit:
            violations.append(f"{key}.p95 {stat['p95']} ms > {limit} ms")
    record["errors"] = errors
    record["violations"] = violations
    record["loadavg"] = [round(x, 2) for x in os.getloadavg()]
    record["nproc"] = os.cpu_count()
    out = Path(args.json) if args.json else Path(ARTIFACTS) / f"{mode}-{time.strftime('%Y%m%d-%H%M%S')}.json"
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(record, ensure_ascii=False, indent=2))
    print(json.dumps({k: v for k, v in record.items() if k != "samples"}, ensure_ascii=False, indent=2))
    print(f"raw: {out}")
    if violations:
        for v in violations:
            print(f"[FAIL] {v}", file=sys.stderr)
        return 1
    print("[PASS] all budgets met")
    return 0


# ----------------------------------------------------------------------- modes


def mode_stub(args):
    if args.prev_url:
        raise SystemExit(
            "stub mode starts a private stub and must spawn prev so it can point prev at it; "
            "pass --binary and --dict instead of --prev-url"
        )
    stub = StubProvider(first_delay=args.first_delay_ms / 1000, gap=args.gap_ms / 1000)
    try:
        base, proc = prev_base(args, {"PREV_AI_URL": stub.url, "PREV_AI_MODEL": "stub"})
        try:
            qs = args.descriptions or DESCRIPTIONS
            samples = run_series(base, qs, stub, args.runs, args.warmup)
        finally:
            if proc:
                proc.terminate()
                proc.wait(timeout=10)
    finally:
        stub.stop()
    ok = [s for s in samples if s["first_ms"] is not None and s["done_ms"] is not None and not s["errors"]]
    metrics = {
        "overhead_ms": summarize([s["overhead_ms"] for s in ok if s["overhead_ms"] is not None]),
        "first_ms": summarize([s["first_ms"] for s in ok]),
        "total_ms": summarize([s["done_ms"] for s in ok]),
        "response_bytes": summarize([s["bytes"] for s in samples]),
    }
    record = {
        "mode": "stub",
        "binary": args.binary,
        "prev_url": args.prev_url,
        "first_delay_ms": args.first_delay_ms,
        "gap_ms": args.gap_ms,
        "statuses": {},
        "failed_runs": [s for s in samples if s["failure"] or s["status"] != 200],
        "metrics": metrics,
        "samples": samples,
    }
    for s in samples:
        record["statuses"][str(s["status"])] = record["statuses"].get(str(s["status"]), 0) + 1
    thresholds = [
        ("overhead_ms", args.max_overhead_ms),
        ("first_ms", args.max_first_ms),
        ("total_ms", args.max_total_ms),
    ]
    return finish_record(args, "stub", record, thresholds, samples)


def provider_iteration(base, q, timeout):
    t0 = now()
    result = {"q": q}
    try:
        conn, resp = post_sse(base, "/api/ai/find", {"q": q}, timeout=timeout)
        reader = SseReader(resp)
        result["status"] = resp.status
        if resp.status != 200:
            result["failure"] = resp.read().decode("utf-8", "replace")[:200]
            conn.close()
            return result
        first = None
        for ev in reader.events():
            if ev.event == "candidate" and first is None:
                first = ev.at
            elif ev.event == "error":
                result.setdefault("errors", []).append(json.loads(ev.data))
            elif ev.event == "done":
                result["done"] = json.loads(ev.data)
                result["total_ms"] = (ev.at - t0) * 1000
        result["first_ms"] = (first - t0) * 1000 if first else None
        conn.close()
    except (OSError, http.client.HTTPException, ValueError) as e:
        result["failure"] = f"{type(e).__name__}: {e}"
    return result


def mode_provider(args):
    if not args.url:
        raise SystemExit("provider mode needs --url")
    key = os.environ.get(args.key_env) if args.key_env else None
    env_extra = {"PREV_AI_URL": args.url, "PREV_AI_MODEL": args.model or "unknown"}
    if key:
        env_extra["PREV_AI_KEY"] = key
    stub_base, proc = prev_base(args, env_extra)
    try:
        qs = args.descriptions or DESCRIPTIONS
        for i in range(args.warmup):
            provider_iteration(stub_base, f"{qs[i % len(qs)]} #w{i}", args.timeout)
        samples = []
        for i in range(args.runs):
            samples.append(provider_iteration(stub_base, f"{qs[i % len(qs)]} #{i}", args.timeout))
    finally:
        if proc:
            proc.terminate()
            proc.wait(timeout=10)
    ok = [s for s in samples if s.get("done") and not s.get("failure") and not s.get("errors")]
    metrics = {
        "ttft_ms": summarize([s["done"].get("ttft_ms", 0) for s in ok]),
        "provider_ms": summarize([s["done"].get("provider_ms", 0) for s in ok]),
        "first_row_ms": summarize([s["first_ms"] for s in ok if s.get("first_ms") is not None]),
    }
    record = {
        "mode": "provider",
        "provider_url": args.url,
        "model": args.model,
        "key_env": args.key_env,
        "key_present": bool(key),
        "runs": args.runs,
        "metrics": metrics,
        "samples": samples,
    }
    thresholds = [("ttft_ms", args.max_first_ms), ("provider_ms", args.max_total_ms)]
    return finish_record(args, "provider", record, thresholds, samples)


def mode_cache(args):
    # The first call has to succeed for there to be anything cached: a spawned
    # prev needs a provider, so start the stub unless prev is already running.
    stub = None
    proc = None
    if args.prev_url:
        base = args.prev_url.rstrip("/")
    else:
        stub = StubProvider(first_delay=0.03, gap=0.02)
        try:
            base, proc = prev_base(args, {"PREV_AI_URL": stub.url, "PREV_AI_MODEL": "stub"})
        except BaseException:
            stub.stop()
            raise
    q = args.q or DESCRIPTIONS[0]
    try:
        first = stub_iteration(base, q, None, timeout=args.timeout)
        samples = [dict(first, cache_prime=True)]
        # --runs counts calls, including the prime call whose result is the miss.
        for _ in range(max(0, args.runs - 1)):
            samples.append(stub_iteration(base, q, None, timeout=args.timeout))
    finally:
        if proc:
            proc.terminate()
            proc.wait(timeout=10)
        if stub:
            stub.stop()
    hits = [s for s in samples[1:] if s["first_ms"] is not None and not s["failure"] and s["status"] == 200]
    cached = [s for s in hits if (s["done"] or {}).get("cached") is True]
    metrics = {
        "first_row_ms": summarize([s["first_ms"] for s in hits]),
        "cached_rows": {"count": len(cached), "expected": len(samples) - 1},
    }
    record = {
        "mode": "cache",
        "q": q,
        "stub_provider": stub is not None,
        "calls": len(samples),
        "prime": first,
        "metrics": metrics,
        "cache_misses": len(samples) - 1 - len(cached),
        "samples": samples,
    }
    extra = []
    if record["cache_misses"]:
        extra.append(f"{record['cache_misses']} cache misses after the first call")
    return finish_record(args, "cache", record, [("first_row_ms", args.max_cache_ms)], samples, extra)


def mode_ui(args):
    try:
        from playwright.sync_api import sync_playwright
    except ImportError as e:
        print(f"[SKIP] ui mode: playwright not installed ({e}); pip install playwright")
        record = {"mode": "ui", "skipped": f"playwright not installed: {e}", "metrics": {}}
        out = Path(args.json) if args.json else Path(ARTIFACTS) / f"ui-{time.strftime('%Y%m%d-%H%M%S')}.json"
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(json.dumps(record, ensure_ascii=False, indent=2))
        print(f"raw: {out}")
        return 0
    executable = os.environ.get("PREV_CHROMIUM", "/usr/bin/chromium")
    if not Path(executable).exists():
        print(f"[SKIP] ui mode: no chromium at {executable} (set PREV_CHROMIUM)")
        return 0
    # A browser run needs a working provider: start the stub unless prev is
    # already running with one configured.
    stub = None
    proc = None
    if args.prev_url:
        base = args.prev_url.rstrip("/")
    else:
        stub = StubProvider(first_delay=0.03, gap=0.02)
        try:
            base, proc = prev_base(args, {"PREV_AI_URL": stub.url, "PREV_AI_MODEL": "stub"})
        except BaseException:
            stub.stop()
            raise
    page_url = args.page or base.rstrip("/") + "/"
    qs = args.descriptions or DESCRIPTIONS
    samples = []
    try:
        with sync_playwright() as pw:
            browser = pw.chromium.launch(headless=True, executable_path=executable, args=["--no-sandbox"])
            page = browser.new_page(viewport={"width": 1280, "height": 820})
            page.goto(page_url, wait_until="load")
            page.keyboard.press("Alt+a")
            page.wait_for_timeout(200)
            mode_on = "AI 查词" in page.inner_text("#status")
            for i in range(args.warmup + args.runs):
                measured = i >= args.warmup
                q = f"{qs[i % len(qs)]} #{i}"
                if not mode_on:
                    if measured:
                        samples.append({"q": q, "failure": "Alt+A did not enter AI mode"})
                    break
                page.fill("#query", q)
                page.keyboard.press("Enter")
                sample = {"q": q, "status": 200}
                try:
                    page.wait_for_selector(".word-row.ai", timeout=8000)
                    sample["submit"] = page.evaluate(
                        "() => { const e = performance.getEntriesByName('ai:submit'); return e.length ? e[e.length-1].startTime : null }"
                    )
                    sample["first_row"] = page.evaluate(
                        "() => { const e = performance.getEntriesByName('ai:first-row'); return e.length ? e[e.length-1].startTime : null }"
                    )
                    if sample["submit"] is None or sample["first_row"] is None:
                        sample["failure"] = "missing ai:submit or ai:first-row performance mark"
                    else:
                        sample["first_ms"] = sample["first_row"] - sample["submit"]
                except Exception as e:
                    sample["failure"] = f"{type(e).__name__}: {e}"
                if measured:
                    samples.append(sample)
            browser.close()
    finally:
        if proc:
            proc.terminate()
            proc.wait(timeout=10)
        if stub:
            stub.stop()
    ok = [s for s in samples if s.get("first_ms") is not None]
    metrics = {"first_row_ms": summarize([s["first_ms"] for s in ok])}
    record = {
        "mode": "ui",
        "page": page_url,
        "stub_provider": stub is not None,
        "runs": args.runs,
        "metrics": metrics,
        "samples": samples,
    }
    return finish_record(args, "ui", record, [("first_row_ms", args.max_first_ms)], samples)


# -------------------------------------------------------------------- selftest


class FakePrev:
    """Minimal stand-in for prev's /api/ai/find SSE endpoint."""

    def __init__(self, stub, partial=False):
        self.stub = stub
        self.partial = partial
        self.requests = []
        fake = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                pass

            def do_POST(self):
                length = int(self.headers.get("content-length") or 0)
                body = json.loads(self.rfile.read(length) or b"{}")
                fake.requests.append(body)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream; charset=utf-8")
                self.send_header("Cache-Control", "no-store")
                self.send_header("Connection", "close")
                self.end_headers()
                self.close_connection = True
                t0 = now()
                try:
                    conn = http.client.HTTPConnection("127.0.0.1", fake.stub.httpd.server_address[1], timeout=10)
                    conn.request(
                        "POST",
                        "/v1/chat/completions",
                        body=json.dumps(
                            {
                                "model": "stub",
                                "stream": True,
                                "max_tokens": 220,
                                "messages": [
                                    {"role": "system", "content": "你是反向词典。"},
                                    {"role": "user", "content": body.get("q")},
                                ],
                            }
                        ),
                        headers={"Content-Type": "application/json"},
                    )
                    resp = conn.getresponse()
                    reader = SseReader(resp)
                    buf = ""
                    count = 0
                    ttft = None
                    for ev in reader.events():
                        if ev.data == "[DONE]":
                            break
                        chunk = json.loads(ev.data)
                        content = chunk["choices"][0]["delta"].get("content") or ""
                        if content and ttft is None:
                            ttft = (now() - t0) * 1000
                        buf += content
                        while "\n" in buf:
                            line, buf = buf.split("\n", 1)
                            if not line.strip():
                                continue
                            cand = json.loads(line)
                            count += 1
                            payload = {"word": cand["word"], "gloss": cand["gloss"], "dict": None, "k_id": None}
                            self.wfile.write(
                                ("event: candidate\ndata: " + json.dumps(payload, ensure_ascii=False) + "\n\n").encode()
                            )
                            self.wfile.flush()
                    if fake.partial:
                        self.wfile.write(b'event: error\ndata: {"message":"provider timeout","partial":true}\n\n')
                        self.wfile.flush()
                        return
                    done = {
                        "count": count,
                        "cached": False,
                        "ttft_ms": int(ttft or 0),
                        "provider_ms": int((now() - t0) * 1000),
                    }
                    self.wfile.write(("event: done\ndata: " + json.dumps(done) + "\n\n").encode())
                    self.wfile.flush()
                    conn.close()
                except (BrokenPipeError, ConnectionResetError, OSError):
                    pass

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.httpd.daemon_threads = True
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    @property
    def base(self):
        return f"http://127.0.0.1:{self.httpd.server_address[1]}"

    def stop(self):
        self.httpd.shutdown()
        self.httpd.server_close()


def mode_selftest(args):
    failures = []

    def expect(cond, msg):
        if cond:
            print(f"  ok: {msg}")
        else:
            failures.append(msg)
            print(f"  FAIL: {msg}")

    print("selftest: stub provider -> fake prev -> harness client")
    stub = StubProvider(first_delay=0.03, gap=0.02)
    fake = FakePrev(stub)
    try:
        result = stub_iteration(fake.base, DESCRIPTIONS[0], stub)
        expect(result["status"] == 200, f"status 200 (got {result['status']})")
        expect(len(result["candidates"]) == len(STUB_LINES), f"{len(STUB_LINES)} candidates (got {len(result['candidates'])})")
        expect([c["word"] for c in result["candidates"]] == [l["word"] for l in STUB_LINES], "candidate order")
        expect(result["first_ms"] is not None and result["first_ms"] > 0, "first candidate time recorded")
        expect(result["overhead_ms"] is not None and result["overhead_ms"] < 100, "overhead computed locally")
        expect(result["done_ms"] is not None and result["done_ms"] > result["first_ms"], "done after first candidate")
        expect(result["done"] and result["done"]["count"] == len(STUB_LINES), "done count matches")
        expect(result["bytes"] > 0, "response bytes counted")
        expect(not result["errors"] and not result["failure"], "no error events")
        expect(len(stub.requests) == 1, "stub saw one request")
        expect(fake.requests and fake.requests[0].get("q") == DESCRIPTIONS[0], "client request carries q")
        req = json.loads(stub.requests[0]["body"])
        expect(req.get("max_tokens") == 220 and req.get("stream") is True, "provider request shape")
        expect(req["messages"][-1]["content"] == DESCRIPTIONS[0], "description reaches the provider")
    finally:
        fake.stop()
        stub.stop()

    print("selftest: parser surfaces error events and partial streams")
    canned = (
        b'event: candidate\ndata: {"word":"a","gloss":"b","dict":0,"k_id":1}\n\n'
        b'event: error\ndata: {"message":"provider timeout","partial":true}\n\n'
    )
    reader = SseReader(io.BytesIO(canned))
    events = list(reader.events())
    expect([e.event for e in events] == ["candidate", "error"], "event names")
    expect(json.loads(events[1].data)["partial"] is True, "error partial flag")
    expect(reader.bytes == len(canned), f"byte count {reader.bytes} == {len(canned)}")

    print("selftest: 500 stub")
    stub = StubProvider(mode="500")
    try:
        parts = urllib.parse.urlsplit(stub.url)
        conn = http.client.HTTPConnection(parts.hostname, parts.port, timeout=5)
        conn.request("POST", parts.path, body=b"{}", headers={"Content-Type": "application/json"})
        resp = conn.getresponse()
        body = resp.read()
        expect(resp.status == 500, f"500 status (got {resp.status})")
        expect(b"stub upstream failure" in body, "500 body")
        conn.close()
    finally:
        stub.stop()

    print("selftest: hang stub sends nothing")
    stub = StubProvider(mode="hang", hang=10)
    try:
        parts = urllib.parse.urlsplit(stub.url)
        conn = http.client.HTTPConnection(parts.hostname, parts.port, timeout=0.3)
        conn.request("POST", parts.path, body=b"{}", headers={"Content-Type": "application/json"})
        resp = conn.getresponse()
        expect(resp.status == 200, f"hang opens 200 (got {resp.status})")
        try:
            resp.readline()
            expect(False, "hang must not send data")
        except socket.timeout:
            expect(True, "hang blocks the reader until the timeout")
        conn.close()
    finally:
        stub.stopped = True
        stub.httpd.shutdown()
        stub.httpd.server_close()

    print("selftest: stats")
    values = [1, 2, 3, 4, 5]
    expect(percentile(values, 50) == 3, "p50")
    expect(percentile(values, 95) == 5, "p95 nearest rank")
    expect(summarize(values)["max"] == 5, "max")

    if failures:
        print(f"selftest: {len(failures)} failure(s)")
        for f in failures:
            print(f"  - {f}")
        return 1
    print("selftest: PASS")
    return 0


# ------------------------------------------------------------------------ main


def main(argv=None):
    ap = argparse.ArgumentParser(description="prev AI reverse-lookup latency harness")
    ap.add_argument("--selftest", action="store_true", help="run the stub and parser self-check, no prev needed")
    sub = ap.add_subparsers(dest="mode")
    common = dict(
        binary=dict(default="", help="prev binary; used when --prev-url is absent"),
        prev_url=dict(default="", help="base URL of a running prev, e.g. http://127.0.0.1:9090"),
        dict=dict(default=None, action="append", help="dictionary path for a spawned prev (repeatable)"),
        port=dict(type=int, default=0, help="port for a spawned prev"),
        runs=dict(type=int, default=20),
        json=dict(default=""),
        max_overhead_ms=dict(type=float, default=50),
        max_first_ms=dict(type=float, default=800),
        max_total_ms=dict(type=float, default=3000),
        max_cache_ms=dict(type=float, default=30),
        descriptions=dict(default=None, help="file with one description per line"),
        timeout=dict(type=float, default=25),
    )

    def add(name, **extra):
        p = sub.add_parser(name)
        opts = dict(common)
        opts.update(extra)
        for key, kwargs in opts.items():
            p.add_argument("--" + key.replace("_", "-"), **kwargs)
        return p

    add("stub", first_delay_ms=dict(type=float, default=50), gap_ms=dict(type=float, default=50),
        warmup=dict(type=int, default=3), runs=dict(type=int, default=50))
    add("provider", url=dict(default=""), model=dict(default=""), key_env=dict(default="PREV_AI_KEY"),
        warmup=dict(type=int, default=3))
    add("cache", q=dict(default=""), runs=dict(type=int, default=10))
    add("ui", page=dict(default=""), warmup=dict(type=int, default=0))
    sub.add_parser("selftest")

    args = ap.parse_args(argv)
    if args.selftest or args.mode == "selftest":
        return mode_selftest(args)
    if not args.mode:
        ap.print_help()
        return 2
    if getattr(args, "descriptions", None):
        args.descriptions = [
            line.strip() for line in Path(args.descriptions).read_text().splitlines() if line.strip()
        ]
    return {
        "stub": mode_stub,
        "provider": mode_provider,
        "cache": mode_cache,
        "ui": mode_ui,
    }[args.mode](args)


if __name__ == "__main__":
    sys.exit(main())
