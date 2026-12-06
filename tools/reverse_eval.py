#!/usr/bin/env python3
"""Measure the ranked lookup on the idiom cases, one process per case.

Two modes:

  plan      `--gloss`; each case ships the bridge words that connect the question to the
            entry's own wording (穷 + 迟钝 for 穷会让人变笨). This measures the
            ranker alone, with no model in the loop.
  describe  each case ships only the question and the binary plans the terms
            itself, through the configured provider or the local split. This is
            the end-to-end path: question in, ranked headwords out.

    python3 tools/reverse_eval.py --mode plan --binary ./divi --dict idiom.mdx
    python3 tools/reverse_eval.py --mode describe --binary ./divi --dict idiom.mdx \
        --ai-config divi.yml

`describe` also runs three questions with no correct answer; they pass when the
answer is not complete, i.e. the tool does not pretend to have found one.
A provider failure shows up as a `local:` plan, which is counted separately so
transport errors are never mixed into ranking quality.
"""
import argparse
import json
import subprocess
import sys

CASES = [
    ("P1", ["穷"], ["迟钝"], "人穷智短", "关于贫穷降低智商的成语"),
    ("P2", ["穷"], ["啰嗦"], "人穷嘴碎", "穷是不是话就多"),
    ("P3", ["地位"], ["残忍"], "位极则残", "权力是不是让人变坏、变凶"),
    ("P4", ["获利"], ["灾祸"], "利深祸速", "赚钱越多是不是越容易出事"),
    ("P5", ["年纪"], ["性格"], "姜桂之性", "越老是不是脾气越倔"),
    ("P6", ["害怕"], ["鬼"], "怕处有鬼", "越担心的事是不是越会发生"),
    ("P7", ["迁就"], ["变本加厉"], "越扶越醉", "越迁就一个人他是不是越过分"),
    ("P8", ["受阻"], ["力量"], "水激则旱", "被拦住的水是不是反而更猛"),
    ("P9", ["赏罚"], ["奖懒罚勤"], "鞭打快牛", "越能干的人是不是越挨打、越吃亏"),
    ("P10", ["产地"], ["贵重"], "物离乡贵", "东西离产地越远是不是越贵"),
    ("P11", ["感情"], ["越深"], "老而弥笃", "人越老感情是不是越深"),
    ("P12", ["底子"], ["成就"], "泥多佛大", "底子越厚是不是成就越大"),
    ("P13", ["权势"], ["危险"], "势高益危", "有权势是不是更安全"),
]

NEGATIVE = [
    ("N1", "穷会让人更慷慨吗"),
    ("N2", "穷会让人更沉默吗"),
    ("N3", "饿肚子会让人去偷吗"),
]


def invoke(command):
    done = subprocess.run(command, capture_output=True, text=True, encoding="utf-8")
    if done.returncode != 0:
        raise RuntimeError(f"{' '.join(command)}: {done.stderr.strip()}")
    # The index and provider lines go to stderr; stdout carries one JSON object.
    payload = [line for line in done.stdout.splitlines() if line.startswith("{")]
    if not payload:
        raise RuntimeError(f"{' '.join(command)}: no JSON\n{done.stdout}")
    return json.loads(payload[-1])


def run_plan(args, first, second):
    # The subcommand word is gone: the flags alone select the ranked lookup.
    command = [args.binary, args.dict]
    for group in (first, second):
        command += ["--gloss", ",".join(group)]
    return invoke(command + ["-n", str(args.limit), "--json"])


def run_describe(args, question):
    command = [args.binary, args.dict, "-d", question]
    if args.ai_config:
        command += ["--ai-config", args.ai_config]
    return invoke(command + ["-n", str(args.limit), "--json"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="target/release/divi")
    parser.add_argument("--dict", required=True, help="idiom .mdx to search")
    parser.add_argument("--mode", choices=("plan", "describe"), default="plan")
    parser.add_argument("--ai-config", help="YAML config file with an ai: section")
    parser.add_argument("--limit", type=int, default=5)
    parser.add_argument("--json", help="write the rows here")
    parser.add_argument("--cases", help="JSON file with positive/negative cases")
    parser.add_argument("--max-cases", type=int, default=0, help="stop after N positives")
    args = parser.parse_args()

    cases = CASES
    negatives_def = NEGATIVE
    if args.cases:
        if args.mode != "describe":
            parser.error("--cases measures the end-to-end path; use --mode describe")
        payload = json.load(open(args.cases, encoding="utf-8"))
        cases = [
            (row["id"], [], [], row["expect"], row["prompt"])
            for row in payload["positive"]
        ]
        if args.max_cases:
            cases = cases[: args.max_cases]
            negatives_def = [("N1", row["prompt"]) for row in payload.get("negative", [])][:3]

    rows = []
    for case, first, second, target, question in cases:
        answer = (
            run_describe(args, question)
            if args.mode == "describe"
            else run_plan(args, first, second)
        )
        words = [item["word"] for item in answer["items"]]
        plan = answer.get("plan") or ""
        rows.append(
            {
                "case": case,
                "target": target,
                "words": words[: args.limit],
                "plan": plan,
                "complete": answer["complete"],
                "ms": answer["ms"],
                "top1": bool(words) and words[0] == target,
                "top3": target in words[:3],
                "local": plan.startswith("local:"),
            }
        )
        detail = f"  plan {plan}" if args.mode == "describe" else ""
        print(
            f"{case:4s} {'OK  ' if rows[-1]['top1'] else 'MISS'} {target:6s} "
            f"{'complete' if answer['complete'] else 'partial ':8s} "
            f"{answer['ms']:5d}ms  {', '.join(words[:5])}{detail}",
            flush=True,
        )

    negatives = []
    if args.mode == "describe":
        for case, question in negatives_def:
            answer = run_describe(args, question)
            passed = not answer["complete"] or not answer["items"]
            negatives.append({"case": case, "passed": passed, "plan": answer.get("plan")})
            print(
                f"{case:4s} {'REFUSED' if passed else 'FALSE   '} "
                f"{', '.join(item['word'] for item in answer['items'][:3])}",
                flush=True,
            )

    top1 = sum(1 for row in rows if row["top1"])
    top3 = sum(1 for row in rows if row["top3"])
    partial = sum(1 for row in rows if not row["complete"])
    local = sum(1 for row in rows if row["local"])
    print(
        f"\nTop1 {top1}/{len(rows)}  Top3 {top3}/{len(rows)}  "
        f"partial {partial}/{len(rows)}  local plan {local}/{len(rows)}"
    )
    if negatives:
        refused = sum(1 for row in negatives if row["passed"])
        print(f"negatives refused {refused}/{len(negatives)}")
    if args.json:
        with open(args.json, "w", encoding="utf-8") as out:
            json.dump(
                {
                    "mode": args.mode,
                    "top1": top1,
                    "top3": top3,
                    "cases": rows,
                    "negatives": negatives,
                },
                out,
                ensure_ascii=False,
                indent=2,
            )
    return 0


if __name__ == "__main__":
    sys.exit(main())
