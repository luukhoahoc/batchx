#!/usr/bin/env python3
"""JSON edits by key: batchx `set`/`delete` vs the default `json.load`/`json.dump` script vs patchloom.

Question: when an agent changes a few keys in a JSON file (i18n catalogs, package.json), how big is
the request it writes, how big is the diff the repo gets, and is the result right?

Fixtures are cloned per run into a throwaway git repo. Correctness is judged on the parsed result
(a Python reference applies the same ops to the parsed document); diff size is `git diff --numstat`
(lines added + deleted), the number a reviewer sees. Tokens are o200k_base, a proxy.

    uv run --with tiktoken python bench/json_bench.py --repo ~/path/to/vite --out bench/json
    PATCHLOOM=/path/to/patchloom ...     # adds patchloom's `doc.set` / `doc.delete` rows
"""
import argparse
import copy
import json
import os
import random
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

os.environ.setdefault("BATCHX_TELEMETRY", "0")  # bench calls stay out of `batchx stats`

try:
    import tiktoken

    _enc = tiktoken.get_encoding("o200k_base")

    def tok(s):
        return len(_enc.encode(s))
except Exception:
    def tok(s):
        return len(s) // 4

RUNS = 15
HERE = Path(__file__).resolve().parent


# ---------------------------------------------------------------- reference semantics

def ref_apply(doc, ops):
    doc = copy.deepcopy(doc)
    for op in ops:
        path = op["path"]
        if op["op"] == "delete":
            parent = doc
            for t in path[:-1]:
                parent = parent[t]
            del parent[path[-1]]
        else:
            cur = doc
            for t in path[:-1]:
                if t not in cur:
                    cur[t] = {}
                cur = cur[t]
            cur[path[-1]] = op["value"]
    return doc


def pointer(path):
    return "/" + "/".join(t.replace("~", "~0").replace("/", "~1") for t in path)


def leaves(doc, prefix=()):
    for k, v in doc.items():
        if isinstance(v, dict):
            yield from leaves(v, prefix + (k,))
        elif isinstance(v, str):
            yield prefix + (k,)


# ---------------------------------------------------------------- fixtures

WORDS = "lương thưởng nhân viên phòng ban hợp đồng chấm công báo cáo duyệt từ chối ngày tháng năm tổng cộng chi tiết".split()


def phrase(rng, n=4):
    return " ".join(rng.choice(WORDS) for _ in range(n)).capitalize()


def nested_locale(rng, modules=8, groups=6, keys=7):
    return {f"mod{m}": {f"group{g}": {f"key{k}": phrase(rng) for k in range(keys)} for g in range(groups)} for m in range(modules)}


def flat_locale(rng, n=336):
    return {f"mod{i % 8}.group{(i // 8) % 6}.key{i % 7}.{i}": phrase(rng) for i in range(n)}


def dump(doc, indent=2):
    return json.dumps(doc, indent=indent, ensure_ascii=False) + "\n"


def specs(repo: Path, seed: int):
    rng = random.Random(seed)
    out = []

    # J1: nested i18n catalog, 24 edits: 12 changed values, 6 new keys, 2 new branches, 4 deletes
    doc = nested_locale(rng)
    paths = list(leaves(doc))
    pick = rng.sample(paths, 18)
    ops = [dict(op="set", path=list(p), value=phrase(rng)) for p in pick[:12]]
    ops += [dict(op="set", path=list(pick[i][:-1]) + [f"added{i}"], value=phrase(rng)) for i in range(12, 14)]
    ops += [dict(op="set", path=["mod0", "group0", f"fresh{i}"], value=phrase(rng)) for i in range(4)]
    ops += [dict(op="set", path=["mod9", "group0", "title"], value="Mới"), dict(op="set", path=["mod9", "group0", "note"], value="Ghi chú")]
    ops += [dict(op="delete", path=list(p)) for p in pick[14:18]]
    out.append(dict(id="J1", title="nested i18n catalog (336 keys, 2-space), 24 edits", text=dump(doc), name="locale.json", ops=ops, synthetic=True))

    # J2: flat catalog whose KEYS CONTAIN DOTS (react-i18next keySeparator=false), 12 edits
    doc = flat_locale(rng)
    ks = rng.sample(list(doc), 10)
    ops = [dict(op="set", path=[k], value=phrase(rng)) for k in ks[:8]] + [dict(op="set", path=["new.dotted.key"], value="Mới")] + [dict(op="delete", path=[k]) for k in ks[8:10]]
    out.append(dict(id="J2", title="flat i18n catalog with dotted keys (336 keys), 11 edits", text=dump(doc), name="flat.json", ops=ops, synthetic=True))

    # J3: real package.json from the pinned checkout
    pkg = repo / "packages/vite/package.json"
    text = pkg.read_text(encoding="utf-8")
    doc = json.loads(text)
    dev = list(doc["devDependencies"]) if "devDependencies" in doc else list(doc["dependencies"])
    group = "devDependencies" if "devDependencies" in doc else "dependencies"
    ops = [dict(op="set", path=["scripts", "lint"], value="eslint ."), dict(op="set", path=["scripts", "check"], value="tsc --noEmit")]
    ops += [dict(op="set", path=[group, d], value="^99.0.0") for d in dev[:3]]
    ops += [dict(op="delete", path=["engines"]), dict(op="set", path=["sideEffects"], value=False)]
    out.append(dict(id="J3", title="real packages/vite/package.json, 7 edits", text=text, name="package.json", ops=ops, synthetic=False))
    return out


# ---------------------------------------------------------------- generators: the text the agent writes

def gen_batchx(spec, root):
    edits = []
    for o in spec["ops"]:
        edits.append({"set": pointer(o["path"]), "value": o["value"]} if o["op"] == "set" else {"delete": pointer(o["path"])})
    req = {"root": str(root), "edits": [{"file": spec["name"], "ops": edits}]}
    return "batchx apply <<'EOF'\n" + json.dumps(req, ensure_ascii=False, separators=(",", ":")) + "\nEOF"


def pyval(v):
    return repr(v)


def gen_python(spec, root):
    lines = ["import json", "from pathlib import Path", f"p = Path({str(root / spec['name'])!r})", "d = json.loads(p.read_text(encoding='utf-8'))"]
    for o in spec["ops"]:
        path = o["path"]
        if o["op"] == "set":
            lines.append("c = d")
            for t in path[:-1]:
                lines.append(f"c = c.setdefault({t!r}, {{}})")
            lines.append(f"c[{path[-1]!r}] = {pyval(o['value'])}")
        else:
            lines.append("c = d")
            for t in path[:-1]:
                lines.append(f"c = c[{t!r}]")
            lines.append(f"del c[{path[-1]!r}]")
    lines.append("p.write_text(json.dumps(d, indent=2, ensure_ascii=False) + '\\n', encoding='utf-8')")
    return "\n".join(lines) + "\n"


def gen_patchloom(spec, root):
    ops = []
    for o in spec["ops"]:
        sel = ".".join(o["path"])
        if o["op"] == "set":
            ops.append({"op": "doc.set", "path": spec["name"], "selector": sel, "value": o["value"]})
        else:
            ops.append({"op": "doc.delete", "path": spec["name"], "selector": sel})
    return "patchloom tx - --plan-format json --apply <<'EOF'\n" + json.dumps({"version": 1, "operations": ops}, ensure_ascii=False, separators=(",", ":")) + "\nEOF"


APPROACHES = {"batchx-json": gen_batchx, "python-json": gen_python, "patchloom-doc": gen_patchloom}


# ---------------------------------------------------------------- run

def fixture(base: Path, spec):
    root = base / "repo"
    if root.exists():
        shutil.rmtree(root)
    root.mkdir(parents=True)
    (root / spec["name"]).write_bytes(spec["text"].encode("utf-8"))
    subprocess.run("git init -q . && git add -A && git -c user.name=b -c user.email=b@b commit -q -m f", shell=True, cwd=root, check=True, capture_output=True)  # constant command, no user input
    return root


def run_once(approach, spec, base, env):
    root = fixture(base, spec)
    text = APPROACHES[approach](spec, root)
    if approach == "python-json":
        script = base / "edit.py"
        script.write_text(text, encoding="utf-8")
        argv = ["python3", str(script)]
    else:
        argv = ["bash", "-e", "-c", text]
    t0 = time.perf_counter()
    r = subprocess.run(argv, cwd=root, env=env, capture_output=True, text=True)
    dt = (time.perf_counter() - t0) * 1000
    return root, text, r, dt


def judge(root, spec):
    expected = ref_apply(json.loads(spec["text"]), spec["ops"])
    try:
        got = json.loads((root / spec["name"]).read_text(encoding="utf-8"))
    except Exception as e:
        return "invalid_json", str(e)[:80]
    if got == expected:
        return "ok", ""
    missing = [k for k in expected if k not in got][:3]
    extra = [k for k in got if k not in expected][:3]
    return "wrong", f"missing {missing} extra {extra}"[:160]


def diff_lines(root):
    out = subprocess.run(["git", "diff", "--numstat"], cwd=root, capture_output=True, text=True).stdout.split()
    return (int(out[0]) + int(out[1])) if len(out) >= 2 and out[0].isdigit() else 0


def corpus(repo: Path, approaches, base: Path, env):
    """One tiny edit (append `x` to the first top-level string, or add a key) on every strict-JSON
    file tracked in the repo: how many lines does each approach change, and is it right?"""
    files = [f for f in subprocess.run(["git", "ls-files", "-z", "*.json"], cwd=repo, capture_output=True, text=True, check=True).stdout.split("\0") if f]
    stats = {a: dict(diffs=[], ok=0, wrong=[], n=0, by_file={}) for a in approaches}
    skipped = 0
    for rel in files:
        raw = (repo / rel).read_bytes()
        if len(raw) > 200_000 or b"\r" in raw:
            skipped += 1
            continue
        try:
            text = raw.decode("utf-8")
            doc = json.loads(text)
        except Exception:
            skipped += 1  # JSONC, comments, BOM: not strict JSON
            continue
        if not isinstance(doc, dict) or not doc:
            skipped += 1
            continue
        key = next((k for k, v in doc.items() if isinstance(v, str) and "." not in k), None)
        ops = ([dict(op="set", path=[key], value=doc[key] + "x")] if key else []) + [dict(op="set", path=["zzNew"], value="1")]
        spec = dict(text=text, name="f.json", ops=ops)
        for a in approaches:
            root, _, r, _ = run_once(a, spec, base, env)
            verdict, note = judge(root, spec)
            st = stats[a]
            st["n"] += 1
            dl = diff_lines(root)
            st["diffs"].append(dl)
            st["by_file"][rel] = dl
            if verdict == "ok":
                st["ok"] += 1
            else:
                st["wrong"].append(f"{rel}: {verdict} ({note})")
    out = dict(files_used=stats[approaches[0]]["n"], skipped_not_strict_or_large=skipped, rows=[])
    for a, st in stats.items():
        d = sorted(st["diffs"])
        ref = stats["batchx-json"]["by_file"]
        out["rows"].append(dict(approach=a, ok=st["ok"], n=st["n"], median_diff=statistics.median(d), max_diff=d[-1], total_diff_lines=sum(d),
                                files_with_extra_lines=sum(st["by_file"][f] > ref[f] for f in st["by_file"]), worst_extra=max(st["by_file"][f] - ref[f] for f in st["by_file"]), wrong=st["wrong"][:5]))
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", required=True)
    ap.add_argument("--out", default=str(HERE / "json"))
    ap.add_argument("--seed", type=int, default=7)
    ap.add_argument("--runs", type=int, default=RUNS)
    args = ap.parse_args()
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    base = Path(os.environ.get("TMPDIR", "/tmp")) / "bx-json"
    bindir = base / "bin"
    bindir.mkdir(parents=True, exist_ok=True)
    for name, target in (("batchx", shutil.which("batchx")), ("patchloom", os.environ.get("PATCHLOOM"))):
        link = bindir / name
        if link.is_symlink() or link.exists():
            link.unlink()
        if target:
            link.symlink_to(target)
    env = {"PATH": f"{bindir}:/usr/bin:/bin", "HOME": str(base), "LANG": "C.UTF-8"}
    approaches = [a for a in APPROACHES if a != "patchloom-doc" or os.environ.get("PATCHLOOM")]
    res = dict(env=dict(date=time.strftime("%Y-%m-%d"), runs=args.runs, tokenizer="o200k_base (proxy)", load_1min_at_start=round(os.getloadavg()[0], 1), threads=os.cpu_count(), batchx=subprocess.run(["batchx", "--version"], capture_output=True, text=True).stdout.strip(),
                        patchloom=(subprocess.run([os.environ["PATCHLOOM"], "--version"], capture_output=True, text=True).stdout.strip() if os.environ.get("PATCHLOOM") else None), seed=args.seed), scenarios=[])
    for spec in specs(Path(args.repo), args.seed):
        sc = dict(id=spec["id"], title=spec["title"], synthetic=spec["synthetic"], edits=len(spec["ops"]), file_lines=spec["text"].count("\n"), rows=[])
        for a in approaches:
            times, verdict, note, dl, emit, rc, msg = [], None, "", 0, 0, 0, ""
            for i in range(args.runs):
                root, text, r, dt = run_once(a, spec, base, env)
                times.append(dt)
                if i == 0:
                    verdict, note = judge(root, spec)
                    dl, emit, rc = diff_lines(root), tok(text), r.returncode
                    msg = (r.stdout + r.stderr).strip()[:200]
            sc["rows"].append(dict(approach=a, outcome=verdict, note=note, exit=rc, emit_tokens=emit, diff_lines=dl, ms=round(statistics.median(times), 1), tool_message=msg if verdict != "ok" else ""))
            print(f"{spec['id']} {a:14} {verdict:12} diff={dl:4} emit={emit:5} {statistics.median(times):6.1f} ms  {note}", flush=True)
        res["scenarios"].append(sc)
    res["corpus"] = corpus(Path(args.repo), approaches, base, env)
    for r in res["corpus"]["rows"]:
        print(f"CORPUS {r['approach']:14} ok={r['ok']}/{r['n']} median_diff={r['median_diff']} total={r['total_diff_lines']} max={r['max_diff']} extra_files={r['files_with_extra_lines']} worst_extra={r['worst_extra']} {r['wrong'][:2]}", flush=True)
    (out / "json_results.json").write_text(json.dumps(res, indent=1, ensure_ascii=False), encoding="utf-8")
    print("wrote", out / "json_results.json")


if __name__ == "__main__":
    sys.exit(main())
