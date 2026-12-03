#!/usr/bin/env python3
"""Live AI evaluation over the idiom, profanity, and SWIFT dictionaries.

Starts a private prev, asks a fixed matrix through /api/ai/chat, and checks the
answer text and citations. Requires an OpenAI-compatible provider; no key is
printed or stored.

Example:
  MOXUNA_API_KEY=... python3 tools/dict_ai_eval.py \
    --binary /data/work/work-rev/target/release/prev \
    --dicts /data/corpus/dicts/idiom \
            /data/corpus/dicts/machine-translate \
    --url https://jpn.cdn.moxuna.com/v1/chat/completions \
    --model deepseek-v4.1-flash --key-env MOXUNA_API_KEY
"""

import argparse
import http.client
import json
import os
import socket
import subprocess
import sys
import time
from pathlib import Path

CASES = [
    {
        "q": "画蛇添足是什么意思",
        "cite": "成语词典",
        "contains": ["多余"],
    },
    {
        "q": "形容多此一举的成语",
        "cite": "成语词典",
        "contains": ["多此一举"],
    },
    {
        "q": "掩耳盗铃的出处",
        "cite": "成语词典",
        "contains": ["吕氏春秋"],
    },
    {
        "q": "杯弓蛇影比喻什么",
        "cite": "成语词典",
        "contains": ["疑神疑鬼"],
    },
    {
        "q": "一鸣惊人怎么用",
        "cite": "成语词典",
        "contains": ["惊人"],
    },
    {
        "q": "贫穷的诗人会写得更好",
        "contains": ["穷而后工"],
    },
    {
        "q": "一个人再能干，没人配合也办不成事",
        "contains": ["孤掌难鸣"],
    },
    {
        "q": "亡羊补牢的英文",
        "cite": "成语词典",
        "contains": ["牢"],
    },
    {
        "q": "画蛇添足和掩耳盗铃有什么区别",
        "cite": "成语词典",
        "contains": ["画蛇添足", "掩耳盗铃"],
    },
    {
        "q": "fuck 这个词在粗话词典里怎么解释",
        "cite": "俚语词典",
        "contains": ["性交", "粗"],
    },
    {
        "q": "用英语骂人笨蛋怎么说",
        "cite": "俚语词典",
        "contains": ["idiot"],
    },
    {
        "q": "俚语词典里和 shit 有关的说法",
        "cite": "俚语词典",
        "contains": ["shit"],
        "min_cites": 5,
    },
    {
        "q": "只显示和现金有关的10个MT报文",
        "cite": "machine-translate",
        "contains": ["MT 400"],
        "min_cites": 10,
    },
    {
        "q": "只显示和放屁有关的粗话",
        "contains_any": ["没有", "未", "无法", "不算"],
    },
]


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def wait_port(port, timeout=20):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=0.3)
            c.request("GET", "/api/parser")
            r = c.getresponse()
            r.read()
            c.close()
            return True
        except OSError:
            time.sleep(0.05)
    return False


def ask(port, q, timeout=60):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    body = json.dumps({"messages": [{"role": "user", "content": q}]}).encode()
    start = time.perf_counter()
    c.request(
        "POST",
        "/api/ai/chat",
        body=body,
        headers={"Content-Type": "application/json", "Accept": "text/event-stream"},
    )
    r = c.getresponse()
    if r.status != 200:
        raw = r.read().decode("utf-8", "replace")
        c.close()
        raise RuntimeError(f"HTTP {r.status}: {raw[:200]}")
    buf = b""
    text = []
    tools = []
    cites = []
    first = None
    done = None
    error = None
    while True:
        chunk = r.read(1)
        if not chunk:
            break
        buf += chunk
        if not buf.endswith(b"\n\n"):
            continue
        block = buf.decode("utf-8", "replace")
        buf = b""
        event = None
        data = []
        for line in block.split("\n"):
            if line.startswith("event:"):
                event = line[6:].strip()
            elif line.startswith("data:"):
                data.append(line[5:].strip())
        if not data:
            continue
        obj = json.loads("\n".join(data))
        if event == "tool":
            tools.append(obj)
        elif event == "delta":
            if first is None:
                first = time.perf_counter() - start
            text.append(obj.get("text", ""))
        elif event == "citation":
            cites.append(obj)
        elif event == "done":
            done = obj
            break
        elif event == "error":
            error = obj
            break
    c.close()
    return {
        "q": q,
        "text": "".join(text),
        "tools": tools,
        "cites": cites,
        "done": done,
        "error": error,
        "first_ms": round((first or 0) * 1000),
        "total_ms": round((time.perf_counter() - start) * 1000),
    }


def check(case, result):
    problems = []
    answer = result["text"]
    if result["error"]:
        problems.append(f"error event: {result['error']}")
    for word in case.get("contains", []):
        if word.lower() not in answer.lower():
            problems.append(f"missing {word!r}")
    any_words = case.get("contains_any", [])
    if any_words and not any(word.lower() in answer.lower() for word in any_words):
        problems.append(f"missing any of {any_words!r}")
    cites = result["cites"]
    if case.get("cite") and not any(c.get("name") == case["cite"] for c in cites):
        problems.append(f"no citation from {case['cite']}")
    if len(cites) < case.get("min_cites", 0):
        problems.append(f"cites {len(cites)} < {case['min_cites']}")
    if len(cites) > case.get("max_cites", 10**9):
        problems.append(f"cites {len(cites)} > {case['max_cites']}")
    return problems


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", required=True)
    ap.add_argument("--dicts", nargs="+", required=True)
    ap.add_argument("--url", required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--key-env", default="MOXUNA_API_KEY")
    ap.add_argument("--reasoning", default="none")
    ap.add_argument("--json", default="")
    ap.add_argument("--case", default="", help="only run cases whose query contains this")
    args = ap.parse_args()

    key = os.environ.get(args.key_env)
    if not key:
        raise SystemExit(f"missing {args.key_env}")
    port = free_port()
    env = dict(os.environ)
    env.update(
        {
            "PREV_AI_URL": args.url,
            "PREV_AI_MODEL": args.model,
            "PREV_AI_REASONING": args.reasoning,
            "PREV_AI_KEY": key,
        }
    )
    proc = subprocess.Popen(
        [args.binary] + args.dicts + ["--port", str(port), "--base", ""],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        if not wait_port(port):
            raise SystemExit("prev did not start")
        cases = [c for c in CASES if args.case in c["q"]] if args.case else CASES
        results = []
        failed = 0
        for case in cases:
            result = ask(port, case["q"])
            problems = check(case, result)
            results.append({"case": case, "result": result, "problems": problems})
            status = "PASS" if not problems else "FAIL"
            if problems:
                failed += 1
            cites = [f"{c.get('name')}:{c.get('word')}" for c in result["cites"][:3]]
            print(
                f"[{status}] {case['q']}  first={result['first_ms']}ms "
                f"total={result['total_ms']}ms tools={len(result['tools'])} cites={len(result['cites'])}"
            )
            if problems:
                for p in problems:
                    print(f"       {p}")
            if cites:
                print(f"       {cites}")
            preview = result["text"].replace("\n", " | ")[:180]
            print(f"       {preview}")
        print(f"summary: {len(cases) - failed} passed, {failed} failed, {len(cases)} total")
        if args.json:
            Path(args.json).write_text(json.dumps(results, ensure_ascii=False, indent=2))
            print(f"raw: {args.json}")
        return 1 if failed else 0
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()


if __name__ == "__main__":
    sys.exit(main())
