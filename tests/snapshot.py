#!/usr/bin/env python3
"""Record endpoint bytes for a behavior-preserving refactor.

usage: snapshot.py <prev binary> <sample.mdx> <out dir>

Writes one file per request. Diff two runs with `diff -r before after`; any
change means the refactor moved observable behavior. Random entry draws are
excluded because they are not reproducible.
"""

import hashlib
import json
import os
import subprocess
import sys
import time
import urllib.parse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import smoke  # reuse the websocket framing


def fetch(url, expect=200):
    try:
        return smoke.get(url, expect)
    except AssertionError:
        return b"<missing>"


def main():
    if len(sys.argv) != 4:
        sys.exit(__doc__.strip())
    binary, sample, out = sys.argv[1], sys.argv[2], sys.argv[3]
    os.makedirs(out, exist_ok=True)
    port = smoke.free_port()
    proc = subprocess.Popen(
        [binary, sample, "--port", str(port)],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    base = f"http://127.0.0.1:{port}/mdx-preview"
    try:
        deadline = time.time() + 10
        while True:
            try:
                parser = json.loads(fetch(base + "/api/parser"))
                break
            except Exception:
                if time.time() > deadline:
                    raise
                time.sleep(0.02)
        count = parser["dicts"][0]["count"]

        def save(name, body):
            with open(os.path.join(out, name), "wb") as f:
                f.write(body)

        save("parser.json", fetch(base + "/api/parser"))
        for i in range(1, count + 1):
            save(f"item-{i}.html", fetch(f"{base}/api/d/0/item/{i}"))
        for q in ("a", "ab", "z", "穷"):
            save(f"lookup-{q}.json", fetch(f"{base}/api/d/0/lookup/{urllib.parse.quote(q)}"))
        for desc in ("0", "1"):
            save(
                f"export-{desc}.html",
                fetch(f"{base}/api/export?dict=0&q=a&regex=0&desc={desc}"),
            )

        s = smoke.ws_open(port)
        try:
            calls = [
                ("suggest-empty", "suggest_words", ["", 0, False]),
                ("suggest-a", "suggest_words", ["a", 0, False]),
                ("count-a", "count_words", ["a", False]),
                ("text-1", "load_text", [1]),
                ("initials-8", "initials", [8]),
            ]
            for i, (name, method, params) in enumerate(calls, start=1):
                smoke.ws_send(s, {"id": i, "method": method, "dict": 0, "params": params})
                save(f"ws-{name}.json", json.dumps(smoke.ws_recv(s), sort_keys=True).encode())
        finally:
            s.close()
        total = hashlib.sha256(b"".join(open(os.path.join(out, f), "rb").read() for f in sorted(os.listdir(out)))).hexdigest()
        print(f"snapshot: {len(os.listdir(out))} files, digest {total[:16]}")
    finally:
        proc.terminate()
        proc.communicate(timeout=10)


if __name__ == "__main__":
    main()
