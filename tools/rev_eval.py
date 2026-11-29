#!/usr/bin/env python3
"""Reverse-lookup evaluation for prev.

The regression set is tools/rev-cases.json: 60 Chinese descriptions whose gold
answer is an English headword from 俚语词典. The queries were rewritten from
the entry glosses so they read like something a user would type.

Subcommands:
  bm25   score the lexical baseline against an exported corpus
  score  re-score a saved result file
  cases  rebuild a case set from an exported corpus (for a new seed)

Corpus is what `prev --export-text FILE` writes: one JSON object per line with
dict, k_id, word and text.

Examples:
  prev dicts/ --export-text corpus.jsonl
  rev_eval.py bm25 --corpus corpus.jsonl
  rev_eval.py bm25 --corpus corpus.jsonl --pool english   # smaller candidate set
"""

import argparse
import json
import math
import os
import re
import subprocess
import sys

CJK = re.compile(r"[\u4e00-\u9fff]")
LATIN = re.compile(r"[a-z0-9']+")
HEADWORD = re.compile(r"[A-Za-z][A-Za-z'’\-\. \(\)!]*")
HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_CASES = os.path.join(HERE, "rev-cases.json")

# Dictionaries that carry English headwords with Chinese explanations.
ENGLISH_POOL = ("俚语词典", "英语用法问答", "machine-translate")


def bigrams(text):
    out = []
    for run in re.findall(r"[\u4e00-\u9fff]+", text):
        out.extend(run[i : i + 2] for i in range(len(run) - 1))
        if len(run) == 1:
            out.append(run)
    out.extend(LATIN.findall(text.lower()))
    return out


def strip_headword(word, text):
    """Drop the headword and book references so the doc is not self-matching."""
    text = re.sub(r"→\s*查看.*$", "", text)
    text = re.sub(r"《[^》]*》\s*第?\s*\d*\s*章?", "", text)
    text = re.sub(re.escape(word.strip()), " ", text, flags=re.I)
    text = re.sub(r"[A-Za-z][A-Za-z'’\-\.\(\) ]{2,}", " ", text)
    return re.sub(r"\s+", " ", text).strip()


def load_docs(path, pool):
    docs, seen = [], set()
    for line in open(path, encoding="utf-8"):
        row = json.loads(line)
        word = row["word"].strip()
        if pool == "english":
            if row["dict"] not in ENGLISH_POOL or not HEADWORD.fullmatch(word):
                continue
        body = strip_headword(word, row["text"])
        if len(CJK.findall(body)) < 2 and len(body) < 20:
            continue
        key = (row["dict"], re.sub(r"[^a-z0-9]", "", word.lower()) if pool == "english" else word)
        if key in seen:
            continue
        seen.add(key)
        docs.append((word, bigrams(body)[:1200]))
    return docs


class BM25:
    def __init__(self, docs, k1=1.2, b=0.75):
        self.words = [w for w, _ in docs]
        self.k1, self.b = k1, b
        self.tfs, self.dl = [], []
        df = {}
        for _, toks in docs:
            tf = {}
            for t in toks:
                tf[t] = tf.get(t, 0) + 1
            self.tfs.append(tf)
            self.dl.append(len(toks))
            for t in tf:
                df[t] = df.get(t, 0) + 1
        n = len(docs)
        self.avg = sum(self.dl) / n
        self.idf = {t: math.log(1 + (n - d + 0.5) / (d + 0.5)) for t, d in df.items()}

    def top(self, query, k=5):
        q = [t for t in bigrams(query) if t in self.idf]
        scored = []
        for i, tf in enumerate(self.tfs):
            s = 0.0
            for t in q:
                f = tf.get(t)
                if f:
                    s += self.idf[t] * f * (self.k1 + 1) / (
                        f + self.k1 * (1 - self.b + self.b * self.dl[i] / self.avg)
                    )
            if s > 0:
                scored.append((s, self.words[i]))
        scored.sort(reverse=True)
        return [w for _, w in scored[:k]]


def norm(text):
    text = text.lower().replace("’", "'").replace("‘", "'")
    text = re.sub(r"[^a-z0-9' ]", " ", text)
    return re.sub(r"\s+", " ", text).strip()


def hit(gold, cand, lenient):
    if not cand:
        return False
    if not lenient:
        return gold == cand
    return gold in cand or (cand in gold and len(cand) >= 5)


def report(results, lenient):
    n = len(results)
    t1 = sum(1 for r in results if r["candidates"] and hit(norm(r["word"]), norm(r["candidates"][0]), lenient))
    t5 = sum(1 for r in results if any(hit(norm(r["word"]), norm(c), lenient) for c in r["candidates"]))
    label = "lenient" if lenient else "strict"
    print(f"{label}: top1 {t1}/{n} = {t1 / n:.0%}  top5 {t5}/{n} = {t5 / n:.0%}")
    return t1 / n, t5 / n


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("mode", choices=("bm25", "score", "run"))
    ap.add_argument("--corpus", help="JSONL from prev --export-text")
    ap.add_argument("--cases", default=DEFAULT_CASES)
    ap.add_argument("--results", help="result JSON to score")
    ap.add_argument("--pool", choices=("all", "english"), default="all")
    ap.add_argument("--json", help="write per-case results here")
    ap.add_argument("--binary", help="prev binary for run mode")
    ap.add_argument("--dicts", nargs="+", help="dictionary paths for run mode")
    args = ap.parse_args()

    if args.mode == "score":
        report(json.load(open(args.results)), False)
        report(json.load(open(args.results)), True)
        return

    cases = json.load(open(args.cases))

    if args.mode == "run":
        queries = "\n".join(c["query"] for c in cases) + "\n"
        p = subprocess.run(
            [args.binary, *args.dicts, "--rev-query", "-"],
            input=queries,
            capture_output=True,
            text=True,
            timeout=600,
        )
        if p.returncode != 0:
            sys.exit(f"prev failed: {p.stderr.strip()}")
        rows = [json.loads(line) for line in p.stdout.splitlines() if line.strip()]
        if len(rows) != len(cases):
            sys.exit(f"expected {len(cases)} result lines, got {len(rows)}")
        results = [
            {"word": c["word"], "query": c["query"], "candidates": [h["word"] for h in row["hits"]]}
            for c, row in zip(cases, rows)
        ]
        if args.json:
            json.dump({"results": results, "raw": rows}, open(args.json, "w"), ensure_ascii=False, indent=1)
        report(results, False)
        report(results, True)
        return

    docs = load_docs(args.corpus, args.pool)
    if not docs:
        sys.exit(f"no usable documents in {args.corpus} for pool={args.pool}")
    index = BM25(docs)
    print(f"pool={args.pool} docs={len(index.words)} cases={len(cases)}")
    results = [{"word": c["word"], "query": c["query"], "candidates": index.top(c["query"])} for c in cases]
    if args.json:
        json.dump(results, open(args.json, "w"), ensure_ascii=False, indent=1)
    report(results, False)
    report(results, True)


if __name__ == "__main__":
    sys.exit(main())
