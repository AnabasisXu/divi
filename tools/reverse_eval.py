#!/usr/bin/env python3
"""Measure `prev rev` on the idiom cases, one process per case.

Plans are the bridge words that connect each question to the entry's own
wording (穷 + 迟钝 for 穷会让人变笨). Selecting them is the model's job and is
not in this loop, so what this reports is the ranker alone.

    python3 tools/reverse_eval.py --binary ./prev.exe --dict idiom.mdx

Each run prints the headwords in order and whether the expected one came first.
The exit code is 0 when every case ran, 1 when a case could not run at all;
the numbers themselves are the result, not a pass/fail threshold.
"""
import argparse
import json
import subprocess
import sys

CASES = [
    ("P1", ["穷"], ["迟钝"], "人穷智短"),
    ("P2", ["穷"], ["啰嗦"], "人穷嘴碎"),
    ("P3", ["地位"], ["残忍"], "位极则残"),
    ("P4", ["获利"], ["灾祸"], "利深祸速"),
    ("P5", ["年纪"], ["性格"], "姜桂之性"),
    ("P6", ["害怕"], ["鬼"], "怕处有鬼"),
    ("P7", ["迁就"], ["变本加厉"], "越扶越醉"),
    ("P8", ["受阻"], ["力量"], "水激则旱"),
    ("P9", ["赏罚"], ["奖懒罚勤"], "鞭打快牛"),
    ("P10", ["产地"], ["贵重"], "物离乡贵"),
    ("P11", ["感情"], ["越深"], "老而弥笃"),
    ("P12", ["底子"], ["成就"], "泥多佛大"),
    ("P13", ["权势"], ["危险"], "势高益危"),
]


def run(binary, dictionary, groups, limit):
    command = [binary, "rev", dictionary]
    for group in groups:
        command += ["--gloss", ",".join(group)]
    command += ["-n", str(limit), "--json"]
    done = subprocess.run(command, capture_output=True, text=True, encoding="utf-8")
    if done.returncode != 0:
        raise RuntimeError(f"{' '.join(command)}: {done.stderr.strip()}")
    # The index line goes to stderr; stdout carries the one JSON object.
    payload = [line for line in done.stdout.splitlines() if line.startswith("{")]
    if not payload:
        raise RuntimeError(f"{' '.join(command)}: no JSON\n{done.stdout}")
    return json.loads(payload[-1])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="target/release/prev")
    parser.add_argument("--dict", required=True, help="idiom .mdx to search")
    parser.add_argument("--limit", type=int, default=5)
    parser.add_argument("--json", help="write the rows here")
    args = parser.parse_args()

    rows = []
    for case, first, second, target in CASES:
        answer = run(args.binary, args.dict, [first, second], args.limit)
        words = [item["word"] for item in answer["items"]]
        rows.append(
            {
                "case": case,
                "target": target,
                "words": words[: args.limit],
                "complete": answer["complete"],
                "ms": answer["ms"],
                "top1": bool(words) and words[0] == target,
                "top3": target in words[:3],
            }
        )
        print(
            f"{case:4s} {'OK  ' if rows[-1]['top1'] else 'MISS'} {target:6s} "
            f"{'complete' if answer['complete'] else 'partial ':8s} "
            f"{answer['ms']:5d}ms  {', '.join(words[:5])}",
            flush=True,
        )

    top1 = sum(1 for row in rows if row["top1"])
    top3 = sum(1 for row in rows if row["top3"])
    partial = sum(1 for row in rows if not row["complete"])
    print(f"\nTop1 {top1}/{len(rows)}  Top3 {top3}/{len(rows)}  partial {partial}/{len(rows)}")
    if args.json:
        with open(args.json, "w", encoding="utf-8") as out:
            json.dump({"top1": top1, "top3": top3, "cases": rows}, out, ensure_ascii=False, indent=2)
    return 0


if __name__ == "__main__":
    sys.exit(main())
