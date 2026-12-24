#!/usr/bin/env python3
"""Fix-forward loop and outline measurements. No model in the loop: scripted agents, real batchx runs.

Two questions, both about what the agent has to read:

1. loop: apply -> red check -> fix the lines just edited -> red check -> fix -> green. How many tool
   calls and tokens does each tool need? The scripted agent parses the tool's real output for the
   tags and `if_match` it uses next, so a wrong tag or a stale `if_match` fails the run.
2. locate: an agent that must edit inside a function of a large file. Tokens and calls to find it
   with line windows, a full read, `outline`, and (when the name is known) a search.

Tokens are tiktoken o200k_base over what the agent sends (call arguments) plus what it receives. They
exclude the model's own reasoning and the context each extra turn re-sends, so `calls` matters too.

    uv run --with tiktoken python bench/loop_bench.py --repo /path/to/vite --out bench/loop
    ... --binary target/release/batchx   # default: batchx on PATH
"""
import argparse
import hashlib
import json
import os
import random
import re
import shutil
import statistics
import subprocess
import tempfile
from pathlib import Path

os.environ.setdefault("BATCHX_TELEMETRY", "0")  # bench calls stay out of `batchx stats`

try:
    import tiktoken

    _enc = tiktoken.get_encoding("o200k_base")

    def tok(s: str) -> int:
        return len(_enc.encode(s))
except Exception:  # token columns become byte/4 estimates
    def tok(s: str) -> int:
        return len(s) // 4

HERE = Path(__file__).resolve().parent
VERIFY = "printf 'error TS2322: type mismatch\\n  at the edited lines\\n' >&2; exit 1"
GREEN = "true"
ROWS = re.compile(r"^(\d+:[0-9a-f]{16})\|(.*)$")
KEYWORDS = {"const", "return", "function", "async", "await", "import", "from", "export", "default", "else",
            "true", "false", "null", "undefined", "typeof", "this", "class", "interface", "string", "number",
            "boolean", "type", "void", "new", "throw", "catch", "while", "for"}


def compact(o) -> str:
    return json.dumps(o, ensure_ascii=False, separators=(",", ":"))


def mutate(line: str, rng: random.Random, tag: str) -> str:
    ind = line[: len(line) - len(line.lstrip())]
    s = line.strip()
    ids = [m for m in re.finditer(r"\b[A-Za-z_][A-Za-z0-9_]{3,}\b", s) if m.group() not in KEYWORDS]
    if ids:
        m = rng.choice(ids)
        return ind + s[: m.end()] + tag + s[m.end():]
    return ind + s + " // " + tag


def good(l: str) -> bool:
    s = l.strip()
    return 20 <= len(s) <= 110 and bool(re.search(r"[A-Za-z]{4}", s)) and not s.startswith(("//", "*", "/*", "import ", "export {", "} from"))


class Tool:
    def __init__(self, binary: str):
        self.binary = binary

    def run(self, sub: str, req: dict, cwd: Path):
        text = compact(req)
        r = subprocess.run([self.binary, sub], input=text, capture_output=True, text=True, cwd=cwd, timeout=60)
        return text, r.stdout.strip(), r.returncode


class Meter:
    """Calls and tokens one scripted agent spends."""

    def __init__(self):
        self.calls = 0
        self.tokens = 0

    def spend(self, sent: str, got: str):
        self.calls += 1
        self.tokens += tok(sent) + tok(got)


def window(lo: int, hi: int, name: str):
    return {"file": name, "start": max(1, lo), "end": hi}


def parse_rows(out: str):
    """{line number: (tag, text)} and the file's if_match from a probe or after_lines text."""
    rows = {}
    for l in out.splitlines():
        m = ROWS.match(l)
        if m:
            rows[int(m.group(1).split(":")[0])] = (m.group(1), m.group(2))
    im = re.search(r"if_match=([0-9a-f]{16})", out)
    return rows, (im.group(1) if im else None)


def rounds(lines, i, j, rng):
    """Three fix-forward states for lines i and j: wrong, still wrong, right (+ a new line)."""
    w1 = [mutate(lines[i], rng, "Bad"), mutate(lines[j], rng, "Bad")]
    w2 = [mutate(lines[i], rng, "Worse"), mutate(lines[j], rng, "Worse")]
    final = [mutate(lines[i], rng, "Next"), mutate(lines[j], rng, "Next") + "\n" + re.match(r"\s*", lines[j]).group() + "// bx: reviewed"]
    return [w1, w2, final]


def scenario(rel, text, rng):
    lines = text.split("\n")
    idx = [k for k, l in enumerate(lines) if good(l) and lines.count(l) == 1 and text.count(l.strip()) == 1]
    for _ in range(50):
        i = rng.choice(idx)
        near = [k for k in idx if 4 <= k - i <= 9]
        if near:
            j = rng.choice(near)
            rs = rounds(lines, i, j, rng)
            exp = list(lines)
            exp[i], exp[j] = rs[2]
            return dict(rel=rel, lines=lines, i=i, j=j, rounds=rs, expected="\n".join(exp))
    return None


def listing_out(lines, lo, hi):
    return "\n".join(f"{n:>6}\t{lines[n - 1]}" for n in range(max(1, lo), min(len(lines), hi) + 1))


def flow_native(sc, root, tool):
    m = Meter()
    rel, (i, j) = sc["rel"], (sc["i"], sc["j"])
    path = str(root / rel)
    m.spend(compact({"file_path": path, "offset": max(1, i - 3), "limit": j - i + 8}), listing_out(sc["lines"], i - 2, j + 5))
    prev = [sc["lines"][i], sc["lines"][j]]
    for r, cur in enumerate(sc["rounds"]):
        for k in (0, 1):
            call = {"file_path": path, "old_string": prev[k], "new_string": cur[k]}
            m.spend(compact(call), f"The file {path} has been updated.")
            _apply_literal(root / rel, prev[k], cur[k])
        m.spend(compact({"command": "pnpm test"}), (VERIFY_OUT if r < 2 else "ok"))
        prev = cur
    return m


VERIFY_OUT = "error TS2322: type mismatch\n  at the edited lines"


def _apply_literal(p: Path, old: str, new: str):
    t = p.read_text(encoding="utf-8")
    assert t.count(old) == 1, "native old_string must be unique"
    p.write_text(t.replace(old, new, 1), encoding="utf-8")


def flow_literal(sc, root, tool):
    m = Meter()
    i, j = sc["i"], sc["j"]
    text, out, _ = tool.run("probe", {"root": str(root), "reads": [window(i - 1, j + 5, sc["rel"])]}, root)
    m.spend(text, out)
    prev = [sc["lines"][i], sc["lines"][j]]
    for r, cur in enumerate(sc["rounds"]):
        req = {"root": str(root), "edits": [{"file": sc["rel"], "ops": [{"old": prev[0], "new": cur[0]}, {"old": prev[1], "new": cur[1]}]}],
               "verify": [VERIFY if r < 2 else GREEN]}
        text, out, code = tool.run("apply", req, root)
        m.spend(text, out)
        assert code == (3 if r < 2 else 0), (code, out)
        prev = cur
    return m


def hashline_req(root, rel, im, tags, cur, r, ret):
    ops = [{"at_hash": tags[0], "new": cur[0]}, {"at_hash": tags[1], "new": cur[1]}]
    req = {"root": str(root), "edits": [{"file": rel, "if_match": im, "ops": ops}], "verify": [VERIFY if r < 2 else GREEN]}
    if ret:
        req["return_hashlines"] = True
    return req


def flow_reprobe(sc, root, tool):
    """batchx hashlines without the after-state: probe the lines again before every follow-up."""
    m = Meter()
    i, j = sc["i"], sc["j"]
    for r, cur in enumerate(sc["rounds"]):
        text, out, _ = tool.run("probe", {"root": str(root), "hashlines": True, "reads": [window(i - 1, j + 4 + r, sc["rel"])]}, root)
        m.spend(text, out)
        rows, im = parse_rows(out)
        tags = [rows[i + 1][0], rows[j + 1][0]]
        text, out, code = tool.run("apply", hashline_req(root, sc["rel"], im, tags, cur, r, False), root)
        m.spend(text, out)
        assert code == (3 if r < 2 else 0), (code, out)
    return m


def flow_after(sc, root, tool):
    """batchx hashlines on the after-state: one probe, then each fix uses what the last apply returned."""
    m = Meter()
    i, j = sc["i"], sc["j"]
    text, out, _ = tool.run("probe", {"root": str(root), "hashlines": True, "reads": [window(i - 1, j + 4, sc["rel"])]}, root)
    m.spend(text, out)
    rows, im = parse_rows(out)
    tags = [rows[i + 1][0], rows[j + 1][0]]
    for r, cur in enumerate(sc["rounds"]):
        text, out, code = tool.run("apply", hashline_req(root, sc["rel"], im, tags, cur, r, True), root)
        m.spend(text, out)
        assert code == (3 if r < 2 else 0), (code, out)
        res = json.loads(out)
        im = res["after_tags"][sc["rel"]]
        if r < 2:
            rows, _ = parse_rows(res["after_lines"][sc["rel"]])
            # the two lines just written are the ones whose text equals this round's replacement
            by_text = {t: tag for tag, t in rows.values()}
            tags = [by_text[cur[0]], by_text[cur[1]]]
    return m


FLOWS = {"native str_replace": flow_native, "batchx literal": flow_literal,
         "batchx hashline, re-probe": flow_reprobe, "batchx hashline, after-state": flow_after}


def bench_loop(repo, tool, trials, seed):
    rng = random.Random(seed)
    pool = []
    for rel in sorted(subprocess.run(["git", "ls-files", "packages/vite/src/node"], cwd=repo, capture_output=True, text=True, check=True).stdout.split()):
        if rel.endswith(".ts") and "__tests__" not in rel and ".d.ts" not in rel:
            t = (repo / rel).read_text(encoding="utf-8")
            n = t.count("\n")
            if "\r" not in t and 80 <= n <= 450:
                pool.append((rel, t))
    rng.shuffle(pool)
    scs = []
    for rel, t in pool:
        sc = scenario(rel, t, rng)
        if sc:
            scs.append(sc)
        if len(scs) == trials:
            break
    out = {name: {"calls": [], "tokens": []} for name in FLOWS}
    for sc in scs:
        for name, flow in FLOWS.items():
            work = Path(tempfile.mkdtemp(prefix="bx-loop-", dir=None))
            try:
                dst = work / sc["rel"]
                dst.parent.mkdir(parents=True)
                dst.write_text("\n".join(sc["lines"]), encoding="utf-8", newline="")
                subprocess.run(["git", "init", "-q"], cwd=work, check=True)
                m = flow(sc, work, tool)
                assert dst.read_text(encoding="utf-8") == sc["expected"], f"{name}: wrong final bytes in {sc['rel']}"
                out[name]["calls"].append(m.calls)
                out[name]["tokens"].append(m.tokens)
            finally:
                shutil.rmtree(work, ignore_errors=True)
    return {"trials": len(scs), "flows": {n: {"calls": statistics.median(v["calls"]), "tokens_median": statistics.median(v["tokens"]),
            "tokens_mean": round(statistics.mean(v["tokens"]))} for n, v in out.items()}}


# ---------------------------------------------------------------- locate

def bench_locate(repo, tool, trials, seed):
    rng = random.Random(seed)
    big = []
    for rel in sorted(subprocess.run(["git", "ls-files", "packages/vite/src/node"], cwd=repo, capture_output=True, text=True, check=True).stdout.split()):
        if rel.endswith(".ts") and "__tests__" not in rel and ".d.ts" not in rel:
            t = (repo / rel).read_text(encoding="utf-8")
            if "\r" not in t and 600 <= t.count("\n") <= 3000:
                big.append((rel, t))
    rng.shuffle(big)
    res = {k: {"calls": [], "tokens": []} for k in ("scan 150-line windows", "read the whole file", "outline + window", "search by name (name known)")}
    used = 0
    for rel, t in big:
        if used == trials:
            break
        work = Path(tempfile.mkdtemp(prefix="bx-loc-"))
        try:
            (work / rel).parent.mkdir(parents=True)
            (work / rel).write_text(t, encoding="utf-8", newline="")
            subprocess.run(["git", "init", "-q"], cwd=work, check=True)
            lines = t.split("\n")
            text, out, _ = tool.run("probe", {"root": str(work), "hashlines": True, "reads": [{"file": rel, "outline": True}]}, work)
            rows, _ = parse_rows(out)
            defs = [(n, s) for n, (_, s) in rows.items() if re.search(r"\b(function|class)\s+([A-Za-z_]\w{5,})", s)]
            if len(defs) < 4:
                continue
            n, s = rng.choice(defs)
            name = re.search(r"\b(?:function|class)\s+([A-Za-z_]\w+)", s).group(1)
            if t.count(name) < 1:
                continue
            used += 1
            # scan: sequential default windows until the definition is on screen
            m = Meter()
            pos = 1
            while True:
                text, out, _ = tool.run("probe", {"root": str(work), "reads": [window(pos, pos + 149, rel)]}, work)
                m.spend(text, out)
                if pos <= n < pos + 150:
                    break
                pos += 150
            res["scan 150-line windows"]["calls"].append(m.calls); res["scan 150-line windows"]["tokens"].append(m.tokens)
            m = Meter()
            text, out, _ = tool.run("probe", {"root": str(work), "max_total_bytes": 4_000_000, "reads": [window(1, len(lines), rel)]}, work)
            m.spend(text, out)
            res["read the whole file"]["calls"].append(m.calls); res["read the whole file"]["tokens"].append(m.tokens)
            m = Meter()
            m.spend(*out_outline(tool, work, rel))
            text, out, _ = tool.run("probe", {"root": str(work), "hashlines": True, "reads": [window(n - 1, n + 14, rel)]}, work)
            m.spend(text, out)
            res["outline + window"]["calls"].append(m.calls); res["outline + window"]["tokens"].append(m.tokens)
            m = Meter()
            text, out, _ = tool.run("probe", {"root": str(work), "hashlines": True, "searches": [{"pattern": f"function {name}", "path": rel, "context": 8, "limit": 3}]}, work)
            m.spend(text, out)
            res["search by name (name known)"]["calls"].append(m.calls); res["search by name (name known)"]["tokens"].append(m.tokens)
        finally:
            shutil.rmtree(work, ignore_errors=True)
    return {"trials": used, "approaches": {k: {"calls": statistics.median(v["calls"]), "tokens_median": statistics.median(v["tokens"]),
            "tokens_mean": round(statistics.mean(v["tokens"]))} for k, v in res.items() if v["calls"]}}


def out_outline(tool, work, rel):
    text, out, _ = tool.run("probe", {"root": str(work), "hashlines": True, "reads": [{"file": rel, "outline": True}]}, work)
    return text, out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", required=True)
    ap.add_argument("--out", default=str(HERE / "loop"))
    ap.add_argument("--binary", default="batchx")
    ap.add_argument("--trials", type=int, default=20)
    ap.add_argument("--seed", type=int, default=20261213)
    a = ap.parse_args()
    binary = shutil.which(a.binary) or a.binary
    binary = str(Path(binary).resolve())
    version = subprocess.run([binary, "--version"], capture_output=True, text=True, check=True).stdout.strip()
    repo = Path(a.repo).resolve()
    commit = subprocess.run(["git", "rev-parse", "--short", "HEAD"], cwd=repo, capture_output=True, text=True).stdout.strip()
    tool = Tool(binary)
    src = HERE.parent
    sha = subprocess.run(["git", "rev-parse", "--short", "HEAD"], cwd=src, capture_output=True, text=True).stdout.strip()
    dirty = subprocess.run(["git", "status", "--porcelain", "--", "src"], cwd=src, capture_output=True, text=True).stdout.strip()
    data = {"env": {"batchx": f"{version} @ {sha}{'-dirty' if dirty else ''}", "vite": commit, "tokenizer": "tiktoken o200k_base" if "_enc" in globals() else "bytes/4", "seed": a.seed},
            "loop": bench_loop(repo, tool, a.trials, a.seed), "locate": bench_locate(repo, tool, a.trials, a.seed)}
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    (out / "results.json").write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(json.dumps(data, indent=2))


if __name__ == "__main__":
    main()
