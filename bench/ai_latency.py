#!/usr/bin/env python3
"""Latency harness for prev's AI chat (`POST /api/ai/chat`).

Budgets come from docs/plans/2026-11-28-ai-chat-tools.md §8:

  no-tool fast path   1.5 s p50    one provider call
  one tool round      3.0 s p50    two provider calls (tool round is not streamed)

Cache is not applicable: the chat endpoint is stateless and caches nothing,
so every request pays its own provider round trips. There is no cache mode to
measure.

Modes:
  no-tool   stub provider answers round 1 with text; measures the fast path
            and the server's own overhead (delta arrival - provider write)
  one-tool  stub provider answers round 1 with one tool call and round 2 with
            a streamed answer; measures the same for the two-call loop
  provider  real provider through prev; reports first answer delta, total,
            rounds and tool calls from the done event
  selftest  stub + fake prev; checks the harness itself, needs no prev

Only the Python standard library is required. Raw runs go to
/data/artifacts/ai-bench/<mode>-<stamp>.json by default.

Examples:
  ai_latency.py --selftest
  ai_latency.py no-tool --binary target/release/prev --dict ~/divi-corpus/fixtures/basic/basic.mdx
  ai_latency.py one-tool --binary target/release/prev --dict ~/divi-corpus/fixtures/basic/basic.mdx
  ai_latency.py provider --url https://api.example/v1/chat/completions --model qwen2.5:7b \
      --binary target/release/prev --dict ~/divi-corpus/fixtures/basic/basic.mdx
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
import threading
import time
import urllib.parse
from pathlib import Path

ARTIFACTS = Path("/data/artifacts/ai-bench")
DEFAULT_BASE = "/mdx-preview"
QUESTIONS = [
    "在被子里放屁，还把被子盖住，用英语怎么说",
    "用面包把盘子里的汤汁擦干净怎么说",
    "下雨前空气里那种潮湿的土味叫什么",
    "把对方的话故意说反来嘲讽怎么说",
    "一群人同时说话乱成一团怎么说",
]
FAST_TEXT = "Dutch oven：在被窝里放屁后把被子捂紧。"
ANSWER_DELTAS = ["Dutch oven ", "指在被窝里放屁后", "把被子捂紧。"]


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


def open_post(url, body, timeout=25):
    """POST a JSON body and return (connection, response) unread."""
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


def post_sse(base, path, body, timeout=25):
    return open_post(base.rstrip("/") + path, body, timeout)


def chat_body(question):
    return {"messages": [{"role": "user", "content": question}]}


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
    """Two-round OpenAI-compatible stub for /api/ai/chat.

    Round 1 is non-streaming: it answers `fast_text` when no tools are
    scripted, otherwise one assistant turn with `tool_calls`.
    Round 2 is streaming: `deltas` go out as SSE content chunks.

    mode="500" fails requests; mode="hang" opens the SSE response and never
    writes, which exercises provider timeouts in the selftest only.
    """

    def __init__(
        self,
        fast_text=FAST_TEXT,
        tool_calls=None,
        deltas=None,
        first_delay=0.03,
        gap=0.02,
        mode="normal",
        hang=10.0,
    ):
        self.fast_text = fast_text
        self.tool_calls = [dict(c) for c in tool_calls] if tool_calls else None
        self.deltas = list(deltas) if deltas is not None else list(ANSWER_DELTAS)
        self.first_delay = first_delay
        self.gap = gap
        self.mode = mode
        self.hang = hang
        self.requests = []
        self.sent = []
        self.fast_sent_at = None
        self.stream_sent_at = None
        self.done_at = None
        self.stopped = False
        stub = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                pass

            def answer_json(self, obj):
                payload = json.dumps(obj, ensure_ascii=False).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                stub.fast_sent_at = now()
                stub.done_at = now()

            def do_POST(self):
                length = int(self.headers.get("content-length") or 0)
                raw = self.rfile.read(length)
                try:
                    body = json.loads(raw or b"{}")
                except ValueError:
                    body = {}
                record = {
                    "body": body,
                    "stream": body.get("stream") is True,
                    "auth": self.headers.get("authorization"),
                    "at": now(),
                }
                stub.requests.append(record)
                if stub.mode == "500":
                    payload = b'{"error":{"message":"stub upstream failure"}}'
                    self.send_response(500)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                    self.close_connection = True
                    return
                if record["stream"]:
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
                        for text in list(stub.deltas):
                            if stub.stopped:
                                break
                            self.wfile.write(
                                ("data: " + json.dumps(_chunk(text), ensure_ascii=False) + "\n\n").encode("utf-8")
                            )
                            self.wfile.flush()
                            stub.sent.append(text)
                            if stub.stream_sent_at is None:
                                stub.stream_sent_at = now()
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
                    return
                if stub.tool_calls:
                    calls = [
                        {
                            "id": f"call_{i}",
                            "type": "function",
                            "function": {
                                "name": call["name"],
                                "arguments": json.dumps(call.get("args") or {}, ensure_ascii=False),
                            },
                        }
                        for i, call in enumerate(stub.tool_calls)
                    ]
                    self.answer_json(
                        {
                            "id": "chatcmpl-stub",
                            "object": "chat.completion",
                            "created": int(time.time()),
                            "model": "stub",
                            "choices": [
                                {
                                    "index": 0,
                                    "message": {"role": "assistant", "content": None, "tool_calls": calls},
                                    "finish_reason": "tool_calls",
                                }
                            ],
                        }
                    )
                    return
                self.answer_json(
                    {
                        "id": "chatcmpl-stub",
                        "object": "chat.completion",
                        "created": int(time.time()),
                        "model": "stub",
                        "choices": [
                            {
                                "index": 0,
                                "message": {"role": "assistant", "content": stub.fast_text},
                                "finish_reason": "stop",
                            }
                        ],
                    }
                )

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.httpd.daemon_threads = True
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    @property
    def url(self):
        return f"http://127.0.0.1:{self.httpd.server_address[1]}/v1/chat/completions"

    def reset_timing(self):
        self.fast_sent_at = None
        self.stream_sent_at = None

    def reference_at(self):
        """Write time of the provider response that produced the answer."""
        return self.stream_sent_at if self.stream_sent_at is not None else self.fast_sent_at

    def stop(self):
        self.stopped = True
        self.httpd.shutdown()
        self.httpd.server_close()


# ---------------------------------------------------------------------- runner


def chat_iteration(base, question, stub, timeout=25):
    """One /api/ai/chat call; returns timings in ms plus raw event facts."""
    t0 = now()
    if stub is not None:
        stub.reset_timing()
    result = {
        "q": question,
        "status": None,
        "status_events": 0,
        "deltas": [],
        "tools": [],
        "citations": [],
        "errors": [],
        "first_ms": None,
        "total_ms": None,
        "overhead_ms": None,
        "bytes": 0,
        "done": None,
        "failure": "",
    }
    try:
        conn, resp = post_sse(base, "/api/ai/chat", chat_body(question), timeout=timeout)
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
            if ev.event == "status":
                result["status_events"] += 1
            elif ev.event == "delta":
                if result["first_ms"] is None:
                    result["first_ms"] = (ev.at - t0) * 1000
                    ref = stub.reference_at() if stub is not None else None
                    if ref is not None and ref >= t0:
                        result["overhead_ms"] = (ev.at - ref) * 1000
                result["deltas"].append(json.loads(ev.data)["text"])
            elif ev.event == "tool":
                result["tools"].append(json.loads(ev.data))
            elif ev.event == "citation":
                result["citations"].append(json.loads(ev.data))
            elif ev.event == "error":
                result["errors"].append(json.loads(ev.data))
            elif ev.event == "done":
                result["done"] = json.loads(ev.data)
                result["total_ms"] = (ev.at - t0) * 1000
    except (OSError, http.client.HTTPException, ValueError) as e:
        result["failure"] = f"{type(e).__name__}: {e}"
    finally:
        result["bytes"] = reader.bytes
        conn.close()
    return result


def run_series(base, questions, stub, runs, warmup):
    # Chat keeps no cache, so a repeated question is a fresh pair of provider
    # calls; the suffix only keeps the provider transcript unique per run.
    for i in range(warmup):
        chat_iteration(base, f"{questions[i % len(questions)]} #w{i}", stub)
        time.sleep(0.02)
    samples = []
    for i in range(runs):
        samples.append(chat_iteration(base, f"{questions[i % len(questions)]} #{i}", stub))
    return samples


def spawn_prev(args, env_extra=None):
    if not args.binary:
        raise SystemExit("this mode needs --prev-url, or --binary with --dict")
    if not args.dict:
        raise SystemExit("--binary needs at least one --dict (prev <path>... --port N)")
    port = args.port or free_port()
    cmd = [str(Path(args.binary).expanduser())] + [str(Path(d).expanduser()) for d in args.dict]
    cmd += ["--port", str(port), "--base", DEFAULT_BASE]
    env = os.environ.copy()
    env.pop("PREVIEW_BASE", None)
    for key in ("PREV_AI_URL", "PREV_AI_MODEL", "PREV_AI_KEY", "PREV_AI_REASONING"):
        env.pop(key, None)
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


def stop_proc(proc):
    if proc:
        proc.terminate()
        proc.wait(timeout=10)


def finish_record(args, mode, record, thresholds, samples, violations=None):
    violations = list(violations or [])
    errors = sum(1 for s in samples if s.get("failure") or s.get("status") != 200 or s.get("errors"))
    missing_done = sum(1 for s in samples if s.get("status") == 200 and not s.get("errors") and s.get("done") is None)
    if errors:
        violations.append(f"{errors}/{len(samples)} runs failed, errored, or returned non-200")
    if missing_done:
        violations.append(f"{missing_done}/{len(samples)} runs ended without a done event")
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


def collect_metrics(samples):
    ok = [
        s
        for s in samples
        if s.get("first_ms") is not None and s.get("total_ms") is not None and s.get("done") and not s.get("errors")
    ]
    return {
        "overhead_ms": summarize([s["overhead_ms"] for s in ok if s.get("overhead_ms") is not None]),
        "first_ms": summarize([s["first_ms"] for s in ok]),
        "total_ms": summarize([s["total_ms"] for s in ok]),
        "rounds": summarize([int(s["done"].get("rounds", 0)) for s in ok]),
        "tool_calls": summarize([int(s["done"].get("tool_calls", 0)) for s in ok]),
        "tools_seen": summarize([len(s.get("tools") or []) for s in ok]),
        "response_bytes": summarize([s.get("bytes", 0) for s in samples]),
    }


def status_counts(samples):
    counts = {}
    for s in samples:
        counts[str(s["status"])] = counts.get(str(s["status"]), 0) + 1
    return counts


def first_budget(args, default):
    return args.max_first_ms if args.max_first_ms else default


# ----------------------------------------------------------------------- modes


def mode_no_tool(args):
    if args.prev_url:
        raise SystemExit(
            "no-tool mode starts a private stub and must spawn prev so it can point prev at it; "
            "pass --binary and --dict instead of --prev-url"
        )
    stub = StubProvider(first_delay=args.first_delay_ms / 1000, gap=args.gap_ms / 1000)
    proc = None
    try:
        base, proc = prev_base(args, {"PREV_AI_URL": stub.url, "PREV_AI_MODEL": "stub"})
        questions = args.questions or QUESTIONS
        samples = run_series(base, questions, stub, args.runs, args.warmup)
    finally:
        stop_proc(proc)
        stub.stop()
    record = {
        "mode": "no-tool",
        "binary": args.binary,
        "first_delay_ms": args.first_delay_ms,
        "gap_ms": args.gap_ms,
        "statuses": status_counts(samples),
        "failed_runs": [s for s in samples if s["failure"] or s["status"] != 200],
        "metrics": collect_metrics(samples),
        "samples": samples,
    }
    thresholds = [
        ("overhead_ms", args.max_overhead_ms),
        ("first_ms", first_budget(args, 1500)),
        ("total_ms", args.max_total_ms),
    ]
    return finish_record(args, "no-tool", record, thresholds, samples)


def mode_one_tool(args):
    if args.prev_url:
        raise SystemExit(
            "one-tool mode starts a private stub and must spawn prev so it can point prev at it; "
            "pass --binary and --dict instead of --prev-url"
        )
    if args.tool == "lookup_word":
        calls = [{"name": "lookup_word", "args": {"word": args.tool_word}}]
    else:
        calls = [{"name": "list_dictionaries", "args": {}}]
    stub = StubProvider(
        tool_calls=calls,
        first_delay=args.first_delay_ms / 1000,
        gap=args.gap_ms / 1000,
    )
    proc = None
    try:
        base, proc = prev_base(args, {"PREV_AI_URL": stub.url, "PREV_AI_MODEL": "stub"})
        questions = args.questions or QUESTIONS
        samples = run_series(base, questions, stub, args.runs, args.warmup)
    finally:
        stop_proc(proc)
        stub.stop()
    record = {
        "mode": "one-tool",
        "binary": args.binary,
        "tool": args.tool,
        "tool_word": args.tool_word if args.tool == "lookup_word" else None,
        "first_delay_ms": args.first_delay_ms,
        "gap_ms": args.gap_ms,
        "statuses": status_counts(samples),
        "failed_runs": [s for s in samples if s["failure"] or s["status"] != 200],
        "metrics": collect_metrics(samples),
        "samples": samples,
    }
    thresholds = [
        ("overhead_ms", args.max_overhead_ms),
        ("first_ms", first_budget(args, 3000)),
        ("total_ms", args.max_total_ms),
    ]
    return finish_record(args, "one-tool", record, thresholds, samples)


def mode_provider(args):
    if not args.url:
        raise SystemExit("provider mode needs --url")
    key = os.environ.get(args.key_env) if args.key_env else None
    env_extra = {"PREV_AI_URL": args.url, "PREV_AI_MODEL": args.model or "unknown"}
    if key:
        env_extra["PREV_AI_KEY"] = key
    proc = None
    try:
        base, proc = prev_base(args, env_extra)
        questions = args.questions or QUESTIONS
        samples = run_series(base, questions, None, args.runs, args.warmup)
    finally:
        stop_proc(proc)
    record = {
        "mode": "provider",
        "provider_url": args.url,
        "model": args.model,
        "key_env": args.key_env,
        "key_present": bool(key),
        "statuses": status_counts(samples),
        "failed_runs": [s for s in samples if s["failure"] or s["status"] != 200],
        "metrics": collect_metrics(samples),
        "samples": samples,
    }
    thresholds = [
        ("first_ms", first_budget(args, 3000)),
        ("total_ms", args.max_total_ms),
    ]
    return finish_record(args, "provider", record, thresholds, samples)


# -------------------------------------------------------------------- selftest


def fake_tool_result(call):
    try:
        args = json.loads(call["function"].get("arguments") or "{}")
    except ValueError:
        args = {}
    name = call["function"]["name"]
    if name == "lookup_word":
        data = {
            "dict": 0,
            "name": "stub",
            "k_id": 1,
            "word": args.get("word", ""),
            "text": "stub entry body",
            "truncated": False,
        }
    elif name == "get_entry":
        data = {
            "dict": args.get("dict", 0),
            "name": "stub",
            "k_id": args.get("k_id", 1),
            "word": "stub",
            "text": "stub entry body",
            "truncated": False,
        }
    elif name == "search_words":
        data = {"items": [{"dict": 0, "name": "stub", "k_id": 1, "word": args.get("query", "stub")}]}
    elif name == "list_dictionaries":
        data = {"items": [{"id": 0, "name": "stub", "count": 1}]}
    else:
        return {"ok": False, "error": f"unknown tool {name}"}
    return {"ok": True, "data": data}


class FakePrev:
    """Minimal stand-in for prev's /api/ai/chat SSE endpoint.

    It follows the same two-round shape as the server: a non-streaming tool
    round, local tool execution, then one streamed final answer.
    """

    def __init__(self, stub, partial=False):
        self.stub = stub
        self.partial = partial
        self.requests = []
        fake = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                pass

            def fail(self, status, message):
                payload = json.dumps({"error": message}, ensure_ascii=False).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                self.close_connection = True

            def provider_call(self, payload):
                conn, resp = open_post(fake.stub.url, payload, timeout=10)
                try:
                    body = json.loads(resp.read() or b"{}")
                    return resp.status, body
                finally:
                    conn.close()

            def provider_stream(self, payload):
                conn, resp = open_post(fake.stub.url, payload, timeout=10)
                reader = SseReader(resp)
                try:
                    for ev in reader.events():
                        if ev.data == "[DONE]":
                            break
                        chunk = json.loads(ev.data)
                        text = chunk["choices"][0]["delta"].get("content") or ""
                        if text:
                            yield text
                finally:
                    conn.close()

            def send_event(self, name, data):
                self.wfile.write(
                    ("event: " + name + "\ndata: " + json.dumps(data, ensure_ascii=False) + "\n\n").encode()
                )
                self.wfile.flush()

            def do_POST(self):
                length = int(self.headers.get("content-length") or 0)
                try:
                    body = json.loads(self.rfile.read(length) or b"{}")
                except ValueError:
                    body = {}
                fake.requests.append(body)
                messages = body.get("messages")
                if not isinstance(messages, list) or not messages or messages[-1].get("role") != "user":
                    self.fail(400, "messages must end with a user turn")
                    return
                t0 = now()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream; charset=utf-8")
                self.send_header("Cache-Control", "no-store")
                self.send_header("Connection", "close")
                self.end_headers()
                self.close_connection = True
                try:
                    self.send_event("status", {"phase": "thinking"})
                    tools = [{"type": "function", "function": {"name": "lookup_word", "parameters": {}}}]
                    status, first = self.provider_call(
                        {
                            "model": "stub",
                            "messages": messages,
                            "tools": tools,
                            "tool_choice": "auto",
                            "stream": False,
                            "max_tokens": 900,
                        }
                    )
                    if status != 200:
                        self.send_event("error", {"message": f"provider returned status {status}", "partial": False})
                        return
                    choice = first["choices"][0]["message"]
                    calls = choice.get("tool_calls") or []
                    if not calls:
                        text = choice.get("content") or ""
                        self.send_event("delta", {"text": text})
                        self.send_event(
                            "done",
                            {"rounds": 1, "tool_calls": 0, "ttft_ms": int((now() - t0) * 1000),
                             "total_ms": int((now() - t0) * 1000)},
                        )
                        return
                    tool_messages = []
                    for call in calls:
                        result = fake_tool_result(call)
                        args = json.loads(call["function"].get("arguments") or "{}")
                        summary = (result.get("data") or {}).get("word") or "ok"
                        self.send_event(
                            "tool",
                            {"name": call["function"]["name"], "args": args,
                             "status": "ok" if result.get("ok") else "error", "summary": summary},
                        )
                        tool_messages.append(
                            {"role": "tool", "tool_call_id": call["id"], "content": json.dumps(result, ensure_ascii=False)}
                        )
                        data = result.get("data") or {}
                        if data.get("dict") is not None and data.get("k_id") is not None:
                            self.send_event(
                                "citation",
                                {"dict": data["dict"], "k_id": data["k_id"], "word": data["word"],
                                 "name": data["name"]},
                            )
                    if fake.partial:
                        self.send_event("error", {"message": "provider timeout", "partial": True})
                        return
                    second_messages = list(messages) + [
                        {"role": "assistant", "content": None, "tool_calls": calls}
                    ] + tool_messages
                    first_delta_at = None
                    for text in self.provider_stream(
                        {
                            "model": "stub",
                            "messages": second_messages,
                            "tools": tools,
                            "tool_choice": "none",
                            "stream": True,
                            "max_tokens": 900,
                        }
                    ):
                        if first_delta_at is None:
                            first_delta_at = now()
                        self.send_event("delta", {"text": text})
                    self.send_event(
                        "done",
                        {"rounds": 2, "tool_calls": len(calls),
                         "ttft_ms": int(((first_delta_at or now()) - t0) * 1000),
                         "total_ms": int((now() - t0) * 1000)},
                    )
                except (BrokenPipeError, ConnectionResetError):
                    pass
                except (OSError, ValueError, KeyError) as e:
                    try:
                        self.send_event("error", {"message": f"{type(e).__name__}: {e}", "partial": True})
                    except OSError:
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

    print("selftest: stub provider -> fake prev -> harness client (no-tool fast path)")
    stub = StubProvider(first_delay=0.03, gap=0.02)
    fake = FakePrev(stub)
    try:
        result = chat_iteration(fake.base, QUESTIONS[0], stub)
        expect(result["status"] == 200, f"status 200 (got {result['status']})")
        expect(result["deltas"] == [FAST_TEXT], f"one fast-path delta (got {result['deltas']!r})")
        expect(result["first_ms"] is not None and result["first_ms"] > 0, "first answer delta recorded")
        expect(result["overhead_ms"] is not None and result["overhead_ms"] < 100, "server overhead computed")
        expect(result["total_ms"] is not None and result["total_ms"] >= result["first_ms"], "total after first delta")
        expect(result["done"] and result["done"]["rounds"] == 1, "done rounds == 1")
        expect(result["done"] and result["done"]["tool_calls"] == 0, "done tool_calls == 0")
        expect(result["bytes"] > 0, "response bytes counted")
        expect(not result["errors"] and not result["failure"], "no error events")
        expect(len(stub.requests) == 1, f"one provider call (got {len(stub.requests)})")
        expect(fake.requests and fake.requests[0]["messages"][-1]["content"] == QUESTIONS[0], "client body reaches the route")
        first = stub.requests[0]["body"]
        expect(first.get("stream") is False and first.get("tool_choice") == "auto", "round 1 is non-streaming with tool_choice auto")
        expect(isinstance(first.get("tools"), list) and first["tools"], "round 1 carries tool schemas")
    finally:
        fake.stop()
        stub.stop()

    print("selftest: one tool round")
    stub = StubProvider(tool_calls=[{"name": "lookup_word", "args": {"word": "Dutch oven"}}], first_delay=0.03)
    fake = FakePrev(stub)
    try:
        stub.requests.clear()
        result = chat_iteration(fake.base, QUESTIONS[0], stub)
        expect(result["status"] == 200, f"status 200 (got {result['status']})")
        expect([t["name"] for t in result["tools"]] == ["lookup_word"], f"one tool event (got {result['tools']})")
        expect(result["citations"] and result["citations"][0]["k_id"] == 1, "citation from the tool result")
        expect("".join(result["deltas"]) == "".join(ANSWER_DELTAS), "streamed answer reassembled")
        expect(result["done"] and result["done"]["rounds"] == 2, "done rounds == 2")
        expect(result["done"] and result["done"]["tool_calls"] == 1, "done tool_calls == 1")
        expect(len(stub.requests) == 2, f"two provider calls (got {len(stub.requests)})")
        expect(stub.requests[0]["body"].get("stream") is False, "round 1 non-streaming")
        expect(stub.requests[1]["body"].get("stream") is True, "round 2 streaming")
        expect(stub.requests[1]["body"].get("tool_choice") == "none", "round 2 tool_choice none")
        msgs = stub.requests[1]["body"]["messages"]
        tool_msgs = [m for m in msgs if m.get("role") == "tool"]
        expect(len(tool_msgs) == 1, f"one role:tool message (got {len(tool_msgs)})")
        expect(isinstance(tool_msgs[0].get("content"), str) and json.loads(tool_msgs[0]["content"])["ok"], "tool content is a JSON string")
        expect(result["first_ms"] >= result["overhead_ms"], "first delta after the provider wrote")
        expect(result["overhead_ms"] is not None and result["overhead_ms"] < 100, "tool-round overhead computed")
        expect(result["total_ms"] >= result["first_ms"], "total after the first delta")
    finally:
        fake.stop()
        stub.stop()

    print("selftest: parser surfaces error events and partial streams")
    canned = (
        b'event: status\ndata: {"phase":"thinking"}\n\n'
        b'event: delta\ndata: {"text":"half an answer"}\n\n'
        b'event: error\ndata: {"message":"provider timeout","partial":true}\n\n'
    )
    reader = SseReader(io.BytesIO(canned))
    events = list(reader.events())
    expect([e.event for e in events] == ["status", "delta", "error"], "event names")
    expect(json.loads(events[2].data)["partial"] is True, "error partial flag")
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
        conn, resp = open_post(stub.url, {"stream": True, "messages": []}, timeout=0.3)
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
    ap = argparse.ArgumentParser(description="prev AI chat latency harness")
    ap.add_argument("--selftest", action="store_true", help="check the stub and parser, no prev needed")
    sub = ap.add_subparsers(dest="mode")
    common = dict(
        binary=dict(default="", help="prev binary; used when --prev-url is absent"),
        prev_url=dict(default="", help="base URL of a running prev with a provider configured"),
        dict=dict(default=None, action="append", help="dictionary path for a spawned prev (repeatable)"),
        port=dict(type=int, default=0, help="port for a spawned prev"),
        runs=dict(type=int, default=30),
        json=dict(default=""),
        max_overhead_ms=dict(type=float, default=50),
        max_first_ms=dict(type=float, default=0, help="p95 gate; 0 = the plan's budget for the mode"),
        max_total_ms=dict(type=float, default=3000),
        questions=dict(default=None, help="file with one question per line"),
        timeout=dict(type=float, default=25),
        first_delay_ms=dict(type=float, default=30),
        gap_ms=dict(type=float, default=20),
        warmup=dict(type=int, default=3),
    )

    def add(name, **extra):
        p = sub.add_parser(name)
        opts = dict(common)
        opts.update(extra)
        for key, kwargs in opts.items():
            p.add_argument("--" + key.replace("_", "-"), **kwargs)
        return p

    add("no-tool")
    add("one-tool", tool=dict(default="list_dictionaries", choices=["list_dictionaries", "lookup_word"]),
        tool_word=dict(default="a"))
    add("provider", url=dict(default=""), model=dict(default=""), key_env=dict(default="PREV_AI_KEY"))
    sub.add_parser("selftest")

    args = ap.parse_args(argv)
    if args.selftest or args.mode == "selftest":
        return mode_selftest(args)
    if not args.mode:
        ap.print_help()
        return 2
    if getattr(args, "questions", None):
        args.questions = [line.strip() for line in Path(args.questions).read_text().splitlines() if line.strip()]
    return {
        "no-tool": mode_no_tool,
        "one-tool": mode_one_tool,
        "provider": mode_provider,
    }[args.mode](args)


if __name__ == "__main__":
    sys.exit(main())
