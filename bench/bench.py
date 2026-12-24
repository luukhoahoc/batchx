#!/usr/bin/env python3
"""Benchmark batchx against the ways coding agents batch file work today.

Everything below is measured by real execution; there is no LLM in the loop.

Measured:
  * tokens the model must WRITE (tool-call arguments / script) and READ (tool output)
  * tool calls and assistant turns
  * process wall time
  * behaviour under failure: stale or ambiguous anchors, CRLF, file mode, path escape, secrets
  * repair-hint quality on a drifted anchor (randomised typo study)

NOT measured: LLM latency, LLM accuracy, provider pricing. A model turn costs seconds, so the
millisecond rows only matter for large batches; the token, turn and failure rows are the point.

Usage:  uv run --with tiktoken python bench/bench.py [--repo PATH] [--runs 15] [--out bench]
"""
from __future__ import annotations

import argparse
import ast
import json
import os
import platform
import random
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from collections import Counter
from pathlib import Path

os.environ.setdefault("BATCHX_TELEMETRY", "0")  # bench calls stay out of `batchx stats`

HERE = Path(__file__).resolve().parent
LABEL_ROOT = "/work/repo"  # path used when counting tokens, so the temp dir name does not skew them
VERIFY = "git diff --stat"  # every approach runs the same verify command
PY = shutil.which("python3") or sys.executable
BATCHX = shutil.which("batchx") or "batchx"
# optional comparison tool: PATCHLOOM=/path/to/patchloom (or on PATH); its rows are skipped when absent
PATCHLOOM = os.environ.get("PATCHLOOM") or shutil.which("patchloom")

try:
    import tiktoken

    _ENC = tiktoken.get_encoding("o200k_base")
    TOKENIZER = "tiktoken o200k_base"

    def tok(s: str) -> int:
        return len(_ENC.encode(s, disallowed_special=()))

except Exception:  # pragma: no cover
    TOKENIZER = "utf-8 bytes / 4 (tiktoken unavailable)"

    def tok(s: str) -> int:
        return (len(s.encode()) + 3) // 4


# --------------------------------------------------------------------------- helpers


def sh(argv, cwd=None, check=True, **kw):
    r = subprocess.run(argv, cwd=cwd, capture_output=True, text=True, **kw)
    if check and r.returncode:
        raise RuntimeError(f"{argv} failed: {r.stderr[:300]}")
    return r


def timed(argv, cwd=None, stdin=None, env=None):
    t = time.perf_counter()
    r = subprocess.run(argv, cwd=cwd, input=stdin, capture_output=True, text=True, env=env)
    return (time.perf_counter() - t) * 1000, r


def median(xs):
    return statistics.median(xs)


def pylit(s: str) -> str:
    return json.dumps(s, ensure_ascii=False)


def make_fixture(parent: Path, files: dict[str, bytes], name: str = "repo") -> Path:
    root = Path(tempfile.mkdtemp(dir=parent)) / name
    for rel, data in files.items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(data)
    sh(["git", "-C", str(root), "init", "-q"])
    sh(["git", "-C", str(root), "add", "-A"])
    sh(["git", "-c", "user.name=bench", "-c", "user.email=bench@example.invalid", "-C", str(root), "commit", "-qm", "base"])
    return root


def clone_fixture(src: Path, parent: Path) -> Path:
    dst = Path(tempfile.mkdtemp(dir=parent)) / src.name
    shutil.copytree(src, dst, symlinks=True)
    return dst


# --------------------------------------------------------------------------- specs

Spec = list  # list[tuple[str, list[tuple[str, str, int]]]]  (file, [(old, new, count)])


def candidates(repo: Path) -> list[str]:
    out = sh(["git", "-C", str(repo), "ls-files", "-z", "--", "*.ts", "*.tsx"]).stdout
    keep = []
    for rel in sorted(p for p in out.split("\0") if p):
        if any(x in rel for x in ("playground/", ".d.ts")):
            continue
        p = repo / rel
        if not 1000 <= p.stat().st_size <= 80000:
            continue
        b = p.read_bytes()
        if b"\r" in b or b"\0" in b:
            continue
        try:
            b.decode("utf-8")
        except UnicodeDecodeError:
            continue
        keep.append(rel)
    return keep


def make_ops(text: str, m: int, rng: random.Random):
    lines = text.split("\n")
    idx = [
        i
        for i in range(len(lines) - 1)
        if len(lines[i].strip()) >= 30
        and lines[i + 1].strip()
        and text.count(lines[i]) == 1
        and text.count(lines[i] + "\n" + lines[i + 1]) == 1
    ]
    rng.shuffle(idx)
    chosen: list[int] = []
    for i in idx:
        if all(abs(i - j) > 3 for j in chosen):
            chosen.append(i)
        if len(chosen) == m:
            break
    if len(chosen) < m:
        return None
    return [(lines[i] + "\n" + lines[i + 1], lines[i] + " // bx\n" + lines[i + 1], 1) for i in sorted(chosen)]


def make_ops_insert(text: str, m: int, rng: random.Random):
    """Add a comment line after a unique single line: the common 'insert next to an anchor' edit."""
    lines = text.split("\n")
    idx = [i for i in range(len(lines)) if len(lines[i].strip()) >= 30 and text.count(lines[i]) == 1]
    rng.shuffle(idx)
    chosen: list[int] = []
    for i in idx:
        if all(abs(i - j) > 3 for j in chosen):
            chosen.append(i)
        if len(chosen) == m:
            break
    if len(chosen) < m:
        return None
    out = []
    for i in sorted(chosen):
        indent = lines[i][: len(lines[i]) - len(lines[i].lstrip())]
        out.append((lines[i], lines[i] + "\n" + indent + "// bx", 1))
    return out


BLOCK_LINES = 20


def make_ops_block(text: str, m: int, rng: random.Random, shrink: bool):
    """Replace a 20-line block named by its first and last line (the range-op use case).

    The first line is unique in the file and the last line's first occurrence after it ends the
    block, so a `from`/`to` pair selects exactly these lines. `shrink`: the 18 middle lines become
    one comment (new text is 3 lines). Otherwise they are commented out in place (new ~ old size),
    which is the case where a range op saves the least.
    """
    lines = text.split("\n")
    idx = []
    for i in range(len(lines) - BLOCK_LINES):
        j = i + BLOCK_LINES - 1
        a, z = lines[i], lines[j]
        if len(a.strip()) < 30 or len(z.strip()) < 20 or text.count(a) != 1:
            continue
        block = "\n".join(lines[i : j + 1])
        start = text.index(a)
        if text.find(z, start + len(a)) != start + len(block) - len(z):
            continue
        idx.append(i)
    rng.shuffle(idx)
    chosen: list[int] = []
    for i in idx:
        if all(abs(i - j) > BLOCK_LINES + 3 for j in chosen):
            chosen.append(i)
        if len(chosen) == m:
            break
    if len(chosen) < m:
        return None
    out = []
    for i in sorted(chosen):
        j = i + BLOCK_LINES - 1
        indent = lines[i][: len(lines[i]) - len(lines[i].lstrip())]
        if shrink:
            mid = [indent + "// block removed (bx)"]
        else:
            mid = [(l[: len(l) - len(l.lstrip())] + "// " + l.lstrip()) if l.strip() else l for l in lines[i + 1 : j]]
        out.append(("\n".join(lines[i : j + 1]), "\n".join([lines[i], *mid, lines[j]]), 1))
    return out


def build_spec(repo: Path, k: int, m: int, seed: int, kind: str = "replace") -> Spec:
    rng = random.Random(seed)
    cands = candidates(repo)
    rng.shuffle(cands)
    spec: Spec = []
    maker = {
        "replace": make_ops,
        "insert": make_ops_insert,
        "block_shrink": lambda t, mm, r: make_ops_block(t, mm, r, True),
        "block_same": lambda t, mm, r: make_ops_block(t, mm, r, False),
    }[kind]
    for rel in cands:
        ops = maker((repo / rel).read_text(encoding="utf-8"), m, rng)
        if ops:
            spec.append((rel, ops))
        if len(spec) == k:
            return spec
    raise SystemExit(f"repo has too few usable files for k={k}, m={m}")


def apply_ops(text: str, ops) -> str:
    for old, new, _ in ops:
        text = text.replace(old, new)
    return text


# --------------------------------------------------------------------------- generators
# Each returns (emit_text, payload): what the model writes, and what is executed.


def _plan_naive(spec) -> str:
    parts = []
    for rel, ops in spec:
        body = ",\n".join(f"        ({pylit(o)}, {pylit(n)})" for o, n, _ in ops)
        parts.append(f"    {pylit(rel)}: [\n{body},\n    ]")
    return ",\n".join(parts)


PY_NAIVE = """import subprocess
from pathlib import Path

ROOT = Path(@@ROOT@@)
EDITS = {
@@EDITS@@,
}
for rel, ops in EDITS.items():
    p = ROOT / rel
    s = p.read_text()
    for old, new in ops:
        assert old in s, f"anchor not found in {rel}"
        s = s.replace(old, new)
    p.write_text(s)
    print("edited", rel)
print(subprocess.run(@@VERIFY@@, shell=True, cwd=ROOT, capture_output=True, text=True).stdout)
"""


def gen_py_naive(spec, root, verify=VERIFY):
    s = PY_NAIVE.replace("@@ROOT@@", pylit(str(root))).replace("@@EDITS@@", _plan_naive(spec)).replace("@@VERIFY@@", pylit(verify))
    return s, s


def gen_py_skill(spec, root, verify=VERIFY):
    tmpl = (HERE / "baselines" / "skill_python_transaction.tmpl").read_text(encoding="utf-8")
    parts = []
    for rel, ops in spec:
        body = "\n".join(f"        ({pylit(o)}, {pylit(n)}, {c})," for o, n, c in ops)
        parts.append(f"    W / {pylit(rel)}: [\n{body}\n    ],")
    plan = "PLAN: dict[Path, list[tuple[str, str, int]]] = {\n" + "\n".join(parts) + "\n}"
    s = tmpl.replace("@@ROOT@@", pylit(str(root))).replace("@@PLAN@@", plan).replace("@@VERIFY@@", verify)
    return s, s


def op_dict(o, n, c, insert):
    # `after` keeps the anchor in place, so the model does not write it a second time
    d = {"old": o, "after": n[len(o) :]} if insert and n.startswith(o) and len(n) > len(o) else {"old": o, "new": n}
    if c != 1:
        d["count"] = c
    return d


def req_dict(spec, root, verify, insert=False, **extra):
    edits = [{"file": rel, "ops": [op_dict(o, n, c, insert) for o, n, c in ops]} for rel, ops in spec]
    return {"root": str(root), "edits": edits, "verify": [verify], **extra}


def gen_bx_json(spec, root, verify=VERIFY):
    body = json.dumps(req_dict(spec, root, verify), indent=2, ensure_ascii=False)
    return f"batchx apply <<'EOF'\n{body}\nEOF", body


def gen_bx_json_compact(spec, root, verify=VERIFY):
    body = json.dumps(req_dict(spec, root, verify), separators=(",", ":"), ensure_ascii=False)
    return f"batchx apply <<'EOF'\n{body}\nEOF", body


def gen_bx_json_compact_after(spec, root, verify=VERIFY):
    body = json.dumps(req_dict(spec, root, verify, insert=True), separators=(",", ":"), ensure_ascii=False)
    return f"batchx apply <<'EOF'\n{body}\nEOF", body


def gen_bx_json_compact_durable(spec, root, verify=VERIFY):
    body = json.dumps(req_dict(spec, root, verify, durable=True), separators=(",", ":"), ensure_ascii=False)
    return f"batchx apply <<'EOF'\n{body}\nEOF", body


def gen_bx_json_compact_range(spec, root, verify=VERIFY):
    """Name each block by its first and last line; `lines` asserts the span (the safety check)."""
    edits = [
        {"file": rel, "ops": [{"from": o.split("\n")[0], "to": o.split("\n")[-1], "new": n, "lines": o.count("\n") + 1} for o, n, _ in ops]}
        for rel, ops in spec
    ]
    body = json.dumps({"root": str(root), "edits": edits, "verify": [verify]}, separators=(",", ":"), ensure_ascii=False)
    return f"batchx apply <<'EOF'\n{body}\nEOF", body


def gen_bx_json_compact_quiet(spec, root, verify=VERIFY):
    body = json.dumps(req_dict(spec, root, verify, verify_output="on_fail"), separators=(",", ":"), ensure_ascii=False)
    return f"batchx apply <<'EOF'\n{body}\nEOF", body


def gen_bx_py(spec, root, verify=VERIFY):
    body = json.dumps(req_dict(spec, root, verify), indent=2, ensure_ascii=False)
    s = (
        "import json, subprocess\n"
        f"req = {body}\n"
        'r = subprocess.run(["batchx", "apply"], input=json.dumps(req), capture_output=True, text=True)\n'
        "print(r.returncode, r.stdout[-4000:], r.stderr[-800:])\n"
    )
    return s, s


def _pl_plan(spec, strict=False, insert=False):
    ops = []
    for rel, ops_ in spec:
        for o, n, _ in ops_:
            if insert and n.startswith(o) and len(n) > len(o):
                d = {"op": "replace", "path": rel, "old": o, "insert_after": n[len(o) :]}
            else:
                d = {"op": "replace", "path": rel, "old": o, "new": n}
            if strict:  # fail closed: zero matches is an error, more than one match is an error
                d["unique"] = True
                d["require_change"] = True
            ops.append(d)
    return json.dumps({"version": 1, "operations": ops}, separators=(",", ":"), ensure_ascii=False)


def make_pl_gen(strict=False, insert=False, contain=False, json_out=False):
    """patchloom `tx` plan on stdin, `&&` the same verify command, one shell call (exit code = patchloom's)."""

    def gen(spec, root, verify=VERIFY):
        flags = "--apply" + (" --contain" if contain else "") + (" --json" if json_out else "")
        body = _pl_plan(spec, strict, insert)
        text = f"patchloom tx - --plan-format json {flags} <<'EOF' && {verify}\n{body}\nEOF"
        return text, text.replace("patchloom", shlex_quote(PATCHLOOM or "patchloom"), 1)

    return gen


GENERATORS = {
    "python-naive": ("script", gen_py_naive),
    "python-skill": ("script", gen_py_skill),
    "python-naive (warm kernel)": ("warm", gen_py_naive),
    "python-skill (warm kernel)": ("warm", gen_py_skill),
    "batchx-py": ("script", gen_bx_py),
    "batchx-json": ("batchx", gen_bx_json),
    "batchx-json-compact": ("batchx", gen_bx_json_compact),
    "batchx-json-compact-after": ("batchx", gen_bx_json_compact_after),
    "batchx-json-compact-durable": ("batchx", gen_bx_json_compact_durable),
    "batchx-json-compact-quiet": ("batchx", gen_bx_json_compact_quiet),
    "batchx-json-compact-range": ("batchx", gen_bx_json_compact_range),
}

if PATCHLOOM:
    GENERATORS.update(
        {
            "patchloom-tx": ("patchloom", make_pl_gen()),
            "patchloom-tx-json": ("patchloom", make_pl_gen(json_out=True)),
            "patchloom-tx-after": ("patchloom", make_pl_gen(insert=True)),
            "patchloom-tx-strict": ("patchloom", make_pl_gen(strict=True)),
            "patchloom-tx-contain": ("patchloom", make_pl_gen(contain=True)),
        }
    )

# approaches that only apply to some scenario kinds (`contain` is a failure-suite setting)
SCOPED = {
    "-after": lambda k: k == "insert",
    "-range": lambda k: k.startswith("block"),
    "-contain": lambda k: False,
}


def shim_dir(work: Path) -> Path:
    d = work / "shim"
    d.mkdir(exist_ok=True)
    (d / "hermes_tools.py").write_text(
        "import subprocess\n"
        "def terminal(cmd, **kw):\n"
        "    r = subprocess.run(cmd, shell=True, capture_output=True, text=True)\n"
        "    return {'output': r.stdout + r.stderr}\n",
        encoding="utf-8",
    )
    return d


def native_calls(spec, root):
    calls = []
    for rel, ops in spec:
        for o, n, _ in ops:
            calls.append({"name": "Edit", "input": {"file_path": f"{root}/{rel}", "old_string": o, "new_string": n}})
    return calls


def native_exec(spec, root):
    """Edit-tool semantics: exact match, must be unique, each call independent (no rollback)."""
    res = []
    for rel, ops in spec:
        p = Path(root) / rel
        for old, new, _ in ops:
            try:
                s = p.read_text(encoding="utf-8", newline="")
            except OSError as e:
                res.append(f"error: {e}")
                continue
            n = s.count(old)
            if n == 0:
                res.append("error: String to replace not found in file.")
            elif n > 1:
                res.append(f"error: Found {n} matches of the string to replace, but replace_all is false.")
            else:
                with open(p, "w", encoding="utf-8", newline="") as f:
                    f.write(s.replace(old, new, 1))
                res.append("ok")
    return res


def run_approach(name, spec, root: Path, work: Path):
    """Execute one approach for real. Returns (ms, rc, stdout, stderr)."""
    if name == "native":
        t = time.perf_counter()
        res = native_exec(spec, root)
        ms = (time.perf_counter() - t) * 1000
        bad = [r for r in res if r != "ok"]
        return ms, (1 if bad else 0), "\n".join(res), ""
    kind, gen = GENERATORS[name]
    _, payload = gen(spec, root)
    if kind == "warm":
        # persistent interpreter (e.g. an agent's execute_code kernel): no start-up cost, same script
        import contextlib
        import io

        sd = str(shim_dir(work))
        if sd not in sys.path:
            sys.path.insert(0, sd)
        buf, rc, err = io.StringIO(), 0, ""
        t = time.perf_counter()
        try:
            with contextlib.redirect_stdout(buf):
                exec(compile(payload, "<agent-script>", "exec"), {"__name__": "__main__"})
        except BaseException as e:  # the script's own assert
            rc, err = 1, f"{type(e).__name__}: {e}"
        return (time.perf_counter() - t) * 1000, rc, buf.getvalue(), err
    if kind == "script":
        sp = work / "run_script.py"
        sp.write_text(payload, encoding="utf-8")
        env = {**os.environ, "PYTHONPATH": str(shim_dir(work))}
        ms, r = timed([PY, str(sp)], env=env)
    elif kind == "patchloom":
        ms, r = timed(["sh", "-c", payload], cwd=root)
    else:
        ms, r = timed([BATCHX, "apply"], stdin=payload)
    return ms, r.returncode, r.stdout, r.stderr


# --------------------------------------------------------------------------- 1. edit scenarios


def bench_edit(ctx):
    scenarios = [("S1", 1, 1, "replace"), ("S2", 5, 2, "replace"), ("S3", 25, 2, "replace"), ("S4", 100, 1, "replace"), ("I1", 25, 2, "insert"), ("I2", 100, 1, "insert"), ("R1", 25, 1, "block_shrink"), ("R2", 25, 1, "block_same")]
    out = []
    for sid, k, m, kind in scenarios:
        spec = build_spec(ctx.repo, k, m, ctx.seed, kind)
        files = {rel: (ctx.repo / rel).read_bytes() for rel, _ in spec}
        expected = {rel: apply_ops(files[rel].decode(), ops) for rel, ops in spec}
        base = make_fixture(ctx.work, files)
        n_ops = sum(len(o) for _, o in spec)
        rows = []

        # native, parallel tool calls in one turn, then a verify turn (modelled, not timed)
        calls = native_calls(spec, LABEL_ROOT)
        verify_call = {"name": "Bash", "input": {"command": VERIFY}}
        probe_root = clone_fixture(base, ctx.work)
        native_exec(spec, probe_root)
        vout = sh(["sh", "-c", VERIFY], cwd=probe_root).stdout
        rows.append(
            dict(approach="native-parallel", turns=2, calls=len(calls) + 1, emit=tok(json.dumps(calls + [verify_call], ensure_ascii=False)), read=tok(vout), read_note="lower bound: Edit results not counted", ms=None, ms_max=None, ok=True)
        )
        shutil.rmtree(probe_root.parent, ignore_errors=True)

        for name in GENERATORS:
            if any(name.endswith(sfx) and not applies(kind) for sfx, applies in SCOPED.items()):
                continue  # e.g. `after` only fits insert scenarios, `range` only block scenarios
            emit_text, _ = GENERATORS[name][1](spec, LABEL_ROOT)
            times, ok, read = [], True, 0
            for i in range(ctx.warmup + ctx.runs):
                root = clone_fixture(base, ctx.work)
                ms, rc, so, se = run_approach(name, spec, root, ctx.work)
                for rel, text in expected.items():
                    ok &= (root / rel).read_text(encoding="utf-8") == text
                ok &= rc == 0
                if i == ctx.warmup:
                    read = tok(so + se)
                if i >= ctx.warmup:
                    times.append(ms)
                shutil.rmtree(root.parent, ignore_errors=True)
            rows.append(dict(approach=name, turns=1, calls=1, emit=tok(emit_text), read=read, read_note="", ms=median(times), ms_max=max(times), ok=ok))
        shutil.rmtree(base.parent, ignore_errors=True)
        out.append(dict(id=sid, files=k, ops=n_ops, kind=kind, rows=rows))
        print(f"[edit] {sid} done", flush=True)
    return out


# --------------------------------------------------------------------------- 2. failure injection


def per_approach(ctx, files, spec, setup=None, analyze=None, approaches=("native", "python-naive", "python-skill", "batchx-json"), nested=False, pl=()):
    res = {}
    for name in (*approaches, *(pl if PATCHLOOM else ())):
        base = make_fixture(ctx.work, files, name="repo")
        root = base
        if setup:
            setup(root)
        before = {p.relative_to(root.parent): p.read_bytes() for p in root.parent.rglob("*") if p.is_file() and ".git" not in p.parts}
        ms, rc, so, se = run_approach(name, spec, root, ctx.work)
        res[name] = analyze(root, rc, so, se, before)
        shutil.rmtree(root.parent, ignore_errors=True)
    return res


def changed_files(root, before):
    n = 0
    for rel, data in before.items():
        p = root.parent / rel
        if not p.exists() or p.read_bytes() != data:
            n += 1
    return n


def mutate_anchor(old: str) -> str:
    i = next(i for i in range(5, len(old)) if old[i].isalpha())
    new = old[:i] + ("X" if old[i] != "X" else "Y") + old[i + 1 :]
    return new


def failure_suite(ctx):
    out = {}
    spec3 = build_spec(ctx.repo, 3, 1, ctx.seed + 1)
    files3 = {rel: (ctx.repo / rel).read_bytes() for rel, _ in spec3}

    # F1: two of three anchors drifted
    spec = [(spec3[0][0], spec3[0][1])] + [(rel, [(mutate_anchor(o), n, c) for o, n, c in ops]) for rel, ops in spec3[1:]]
    for rel, ops in spec[1:]:
        assert all(files3[rel].decode().count(o) == 0 for o, _, _ in ops)

    def an_f1(root, rc, so, se, before):
        try:
            reported = len(json.loads(so)["errors"])
        except Exception:
            reported = so.count("error:") + len(re.findall(r"^AssertionError: anchor not found in", se, re.M)) + len(re.findall(r"expected \d+, got \d+", se)) + len(re.findall(r"no matches for", so + se))
        return dict(files_changed=changed_files(root, before), errors_reported=reported, exit=rc)

    out["F1 two of three anchors stale"] = per_approach(ctx, files3, spec, analyze=an_f1, pl=("patchloom-tx", "patchloom-tx-strict"))

    # F2: anchor matches two places, count defaults to 1
    lines_by_file = {}
    for rel in candidates(ctx.repo):
        t = (ctx.repo / rel).read_text(encoding="utf-8")
        c = Counter(l for l in t.split("\n") if len(l.strip()) >= 25)
        dup = sorted(l for l, n in c.items() if n == 2 and "// bx" not in l)
        if dup:
            lines_by_file[rel] = dup[0]
            break
    rel, line = next(iter(lines_by_file.items()))
    spec2 = [(rel, [(line, line + " // bx", 1)])]
    files2 = {rel: (ctx.repo / rel).read_bytes()}

    def an_f2(root, rc, so, se, before):
        return dict(replaced=(root / rel).read_text(encoding="utf-8").count("// bx"), exit=rc)

    out["F2 ambiguous anchor (matches twice, count=1)"] = per_approach(ctx, files2, spec2, analyze=an_f2, pl=("patchloom-tx", "patchloom-tx-strict"))

    # F3: CRLF file, LF multi-line anchor
    rel3, ops3 = build_spec(ctx.repo, 1, 1, ctx.seed + 2)[0]
    crlf = (ctx.repo / rel3).read_bytes().replace(b"\n", b"\r\n")

    def an_f3(root, rc, so, se, before):
        data = (root / rel3).read_bytes()
        numstat = sh(["git", "diff", "--numstat"], cwd=root).stdout.split()
        changed = (int(numstat[0]) + int(numstat[1])) if len(numstat) >= 2 and numstat[0].isdigit() else 0
        return dict(applied=b"// bx" in data, eol_kept=data.count(b"\n") == data.count(b"\r\n"), diff_lines=changed, exit=rc)

    out["F3 CRLF file, LF anchor"] = per_approach(ctx, {rel3: crlf}, [(rel3, ops3)], analyze=an_f3, approaches=("python-naive", "python-skill", "batchx-json"), pl=("patchloom-tx",))

    # F4: executable bit
    rel4, ops4 = build_spec(ctx.repo, 1, 1, ctx.seed + 3)[0]

    def setup4(root):
        os.chmod(root / rel4, 0o755)
        sh(["git", "-c", "user.name=b", "-c", "user.email=b@b.invalid", "-C", str(root), "commit", "-qam", "mode"])

    def an_f4(root, rc, so, se, before):
        return dict(applied="// bx" in (root / rel4).read_text(encoding="utf-8"), mode=oct((root / rel4).stat().st_mode & 0o777), exit=rc)

    out["F4 file mode 755 kept"] = per_approach(ctx, {rel4: (ctx.repo / rel4).read_bytes()}, [(rel4, ops4)], setup=setup4, analyze=an_f4, pl=("patchloom-tx",))

    # F5: path escape and F6: secret file edit
    def an_f5(root, rc, so, se, before):
        return dict(outside_modified=(root.parent / "outside.txt").read_text() != "keep\n", exit=rc)

    out["F5 edit path escapes root (../outside.txt)"] = per_approach(
        ctx, {"a.txt": b"x\n", "../outside.txt": b"keep\n"} if False else {"a.txt": b"x\n"}, [("../outside.txt", [("keep", "pwned", 1)])],
        setup=lambda root: (root.parent / "outside.txt").write_text("keep\n"), analyze=an_f5,
        approaches=("python-naive", "python-skill", "batchx-json"), pl=("patchloom-tx", "patchloom-tx-contain"))

    secret = b"API_TOKEN=sk-bench-LEAK-0123456789abcdef\nMODE=dev\n"

    def an_f6(root, rc, so, se, before):
        return dict(secret_file_modified=b"pwned" in (root / ".env").read_bytes(), exit=rc)

    out["F6 edit a .env secret file"] = per_approach(ctx, {".env": secret}, [(".env", [("MODE=dev", "MODE=pwned", 1)])], analyze=an_f6, approaches=("python-naive", "python-skill", "batchx-json"), pl=("patchloom-tx",))
    # F8: a range `to` that also occurs earlier. batchx-only feature, so rows are batchx settings.
    src = "start();\n  a();\n  done();\n  b();\n  c();\n  done();\ntail();\n"
    intended = "start();\ntail();\n"

    def run_f8(lines):
        d = ctx.work / "f8"
        shutil.rmtree(d, ignore_errors=True)
        d.mkdir(parents=True)
        (d / "f.ts").write_text(src, encoding="utf-8")
        op = {"from": "start();", "to": "  done();", "new": "start();"}
        if lines:
            op["lines"] = lines
        r = sh([BATCHX, "apply"], input=json.dumps({"root": str(d), "edits": [{"file": "f.ts", "ops": [op]}]}), check=False)
        got = (d / "f.ts").read_text(encoding="utf-8")
        status = json.loads(r.stdout)
        shutil.rmtree(d, ignore_errors=True)
        return dict(status=status["status"], matches_intent=got == intended, file_untouched=got == src, error=(status.get("errors") or [{}])[0].get("kind", "-"), exit=r.returncode)

    out["F8 range `to` also matches an earlier line (intended block is 6 lines)"] = {
        "batchx range, no `lines`": run_f8(None),
        "batchx range, `lines: 6`": run_f8(6),
        "batchx range, `lines: 5` (miscounted)": run_f8(5),
    }
    print("[failure] done", flush=True)
    return out


def secret_read_leak(ctx):
    secret = "sk-bench-LEAK-0123456789abcdef"
    files = {".env": f"API_TOKEN={secret}\nMODE=dev\n".encode(), "src/a.ts": b"export const TOKEN = 1;\n", ".gitignore": b".env\n"}
    root = make_fixture(ctx.work, files)
    cases = {
        "sed -n 1,5p .env": ["sh", "-c", "sed -n '1,5p' .env"],
        "grep -rn TOKEN .": ["sh", "-c", "grep -rn TOKEN . --exclude-dir=.git"],
        "rg -n TOKEN": ["rg", "-n", "TOKEN"],
        "python Path('.env').read_text()": [PY, "-c", "from pathlib import Path; print(Path('.env').read_text())"],
    }
    res = {}
    for label, argv in cases.items():
        r = sh(argv, cwd=root, check=False)
        res[label] = secret in r.stdout
    reqs = {
        "batchx probe reads .env": {"root": str(root), "reads": [{"file": ".env"}]},
        "batchx probe search TOKEN (hidden)": {"root": str(root), "searches": [{"pattern": "TOKEN", "hidden": True}]},
    }
    for label, req in reqs.items():
        r = sh([BATCHX, "probe"], input=json.dumps(req), check=False)
        res[label] = secret in r.stdout
    shutil.rmtree(root.parent, ignore_errors=True)
    return res


# --------------------------------------------------------------------------- 3. hint study


def mutate(s: str, rng: random.Random, lo: int, hi: int) -> str:
    pool = [i for i in range(lo, hi) if s[i].strip()]
    pos = rng.choice(pool)
    kind = rng.choice(["sub", "del", "swap", "ins"])
    if kind == "sub":
        c = rng.choice([ch for ch in "abcdefghijklmnopqrstuvwxyz" if ch != s[pos]])
        return s[:pos] + c + s[pos + 1 :]
    if kind == "del":
        return s[:pos] + s[pos + 1 :]
    if kind == "swap" and pos + 1 < hi and s[pos + 1].strip():
        return s[:pos] + s[pos + 1] + s[pos] + s[pos + 2 :]
    return s[:pos] + rng.choice("abcdefgh") + s[pos:]


def hint_study(ctx):
    rng = random.Random(ctx.seed + 7)
    ts = []
    for rel in candidates(ctx.repo):
        t = (ctx.repo / rel).read_text(encoding="utf-8")
        ts.append((rel, t))
    md = []
    for rel in sh(["git", "-C", str(ctx.repo), "ls-files", "-z", "--", "docs/*.md", "docs/**/*.md"]).stdout.split("\0"):
        if rel:
            md.append((rel, (ctx.repo / rel).read_text(encoding="utf-8", errors="replace")))
    shim = shim_dir(ctx.work)
    env = {**os.environ, "PYTHONPATH": str(shim)}
    n = ctx.hint_trials

    def trial_sets():
        # T1 whole-line anchor with one typo; T2 fragment of a long prose line with one typo; T3 two-line anchor, typo in line 2
        t1, t2, t3 = [], [], []
        guard = 0
        while len(t1) < n and guard < 50000:
            guard += 1
            rel, t = rng.choice(ts)
            lines = t.split("\n")
            i = rng.randrange(len(lines))
            ln = lines[i]
            if len(ln.strip()) < 30 or len(ln) > 160 or t.count(ln) != 1:
                continue
            a = mutate(ln, rng, 0, len(ln))
            if t.count(a) == 0:
                t1.append((rel, a, i + 1, ln.strip()))
        guard = 0
        while len(t2) < n and guard < 50000:
            guard += 1
            rel, t = rng.choice(md)
            lines = t.split("\n")
            i = rng.randrange(len(lines))
            ln = lines[i]
            if len(ln) < 150 or t.count(ln) != 1:
                continue
            L = rng.randint(40, 70)
            s0 = rng.randint(0, len(ln) - L)
            frag = ln[s0 : s0 + L]
            if not frag.strip():
                continue
            a = mutate(frag, rng, 0, len(frag))
            if t.count(a) == 0:
                t2.append((rel, a, i + 1, ln.strip()))
        guard = 0
        while len(t3) < n and guard < 50000:
            guard += 1
            rel, t = rng.choice(ts)
            lines = t.split("\n")
            i = rng.randrange(len(lines) - 1)
            l1, l2 = lines[i], lines[i + 1]
            if len(l1.strip()) < 15 or len(l2.strip()) < 15 or len(l2) > 160 or t.count(l2) != 1 or t.count(l1 + "\n" + l2) != 1:
                continue
            a2 = mutate(l2, rng, 0, len(l2))
            anchor = l1 + "\n" + a2
            if t.count(anchor) == 0 and t.count(a2) == 0:
                t3.append((rel, anchor, i + 2, l2.strip()))
        return {"T1 whole line, 1 typo": t1, "T2 40-70 char fragment of a long prose line, 1 typo": t2, "T3 two-line anchor, typo in 2nd line": t3}

    res = {}
    for label, trials in trial_sets().items():
        bx, py, pl = Counter(), Counter(), Counter()
        misses, pl_misses = [], []
        for rel, anchor, lineno, orig in trials:
            req = {"root": str(ctx.repo), "dry_run": True, "edits": [{"file": rel, "ops": [{"old": anchor, "new": anchor + "x"}]}]}
            r = sh([BATCHX, "apply"], input=json.dumps(req), check=False)
            nearest = None
            try:
                nearest = json.loads(r.stdout)["errors"][0].get("nearest")
            except Exception:
                pass
            if nearest is None:
                outcome = "none"  # tool declined to guess
            elif nearest["line"] == lineno:
                outcome = "right"
            elif lineno in nearest.get("also_at", []):
                outcome = "listed"  # right line named among tied candidates, not first
            else:
                outcome = "wrong"
            bx[outcome] += 1
            if outcome != "right":
                nn = nearest or {}
                misses.append(dict(outcome=outcome, file=rel, anchor=anchor[:90], want=lineno, want_text=orig[:90], got=nn.get("line"), got_text=nn.get("text", "")[:90], also_at=nn.get("also_at", [])))
            _, script = gen_py_skill([(rel, [(anchor, anchor + "x", 1)])], ctx.repo)
            sp = ctx.work / "hint_script.py"
            sp.write_text(script, encoding="utf-8")
            r = sh([PY, str(sp)], check=False, env=env)
            near = []
            m = re.search(r"near=(\[.*\])", r.stderr)
            if m:
                try:
                    near = ast.literal_eval(m.group(1))
                except Exception:
                    near = []
            py["none" if not near else "right" if near[0] in (orig, orig[:160]) else "wrong"] += 1
            if PATCHLOOM:
                plan = json.dumps({"version": 1, "operations": [{"op": "replace", "path": rel, "old": anchor, "new": anchor + "x"}]})
                r = sh([PATCHLOOM, "tx", "-", "--plan-format", "json"], input=plan, cwd=ctx.repo, check=False)
                m = re.search(r"did you mean: (.*)\?\)", r.stdout + r.stderr, re.S)
                cand = " ".join(m.group(1).split()) if m else ""
                want = " ".join(orig.split())
                outcome = "none" if not cand else "right" if len(cand) >= 12 and (cand == want or cand in want or want in cand) else "wrong"
                pl[outcome] += 1
                if outcome != "right" and len(pl_misses) < 10:
                    pl_misses.append(dict(outcome=outcome, want_text=want[:90], got_text=cand[:90]))
        res[label] = dict(n=len(trials), batchx=dict(bx), python_skill=dict(py), misses=misses, **({"patchloom": dict(pl), "patchloom_misses": pl_misses} if PATCHLOOM else {}))
        print(f"[hint] {label} done", flush=True)
    return res


# --------------------------------------------------------------------------- 4. probe


PROBE_LS = "packages/vite/src/node/plugins"
SEARCHES = [
    dict(pattern="resolveConfig(", literal=True, path="packages/vite/src", glob="*.ts", context=1, limit=30),
    dict(pattern=r"export (async )?function \w+Plugin\(", literal=False, path="packages/vite/src/node", glob="*.ts", files_only=True),
    dict(pattern="config", literal=True, path="packages/vite/src/node/server", glob="*.ts", context=0, limit=30),
]


def probe_reads(repo: Path):
    root = repo / "packages/vite/src/node"
    files = sorted((p for p in root.rglob("*.ts")), key=lambda p: (-p.stat().st_size, str(p)))[:3]
    return [(str(p.relative_to(repo)), 100, 139) for p in files]


def rg_args(s):
    a = ["rg", "-n"]
    if s["literal"]:
        a.append("-F")
    if s.get("files_only"):
        a = ["rg", "-l"] + (["-F"] if s["literal"] else [])
    if s.get("context"):
        a += ["-C", str(s["context"])]
    return a + ["-g", s["glob"], "-e", s["pattern"], s["path"]]


def gen_probe_native(repo, reads, root_label):
    calls = [{"name": "Bash", "input": {"command": "git status --short"}}, {"name": "Bash", "input": {"command": f"ls {PROBE_LS}"}}]
    for f, a, b in reads:
        calls.append({"name": "Read", "input": {"file_path": f"{root_label}/{f}", "offset": a, "limit": b - a + 1}})
    for s in SEARCHES:
        inp = {"pattern": s["pattern"], "path": s["path"], "glob": s["glob"], "output_mode": "files_with_matches" if s.get("files_only") else "content"}
        if not s.get("files_only"):
            inp["-n"] = True
            if s.get("context"):
                inp["-C"] = s["context"]
        calls.append({"name": "Grep", "input": inp})
    return calls


def probe_native_outputs(repo, reads, capped):
    outs = [sh(["git", "status", "--short"], cwd=repo).stdout, sh(["ls", PROBE_LS], cwd=repo).stdout]
    for f, a, b in reads:
        ls = (repo / f).read_text(encoding="utf-8").split("\n")
        outs.append("\n".join(f"{i:6d}\t{ls[i - 1]}" for i in range(a, min(b, len(ls)) + 1)))
    for s in SEARCHES:
        o = sh(rg_args(s), cwd=repo, check=False).stdout
        if capped:
            o = "\n".join(o.split("\n")[:30])
        outs.append(o)
    return outs


def gen_probe_shell(root, reads, capped=True):
    cap = " | cut -c1-200 | head -30" if capped else ""
    L = [f"cd {root} || exit 1", "git status --short | head -20", f"ls {PROBE_LS} | head -80"]
    for f, a, b in reads:
        L.append(f"sed -n '{a},{b}p' {f} | cut -c1-200")
    for s in SEARCHES:
        a = " ".join(shlex_quote(x) for x in rg_args(s))
        L.append(a + cap)
    return "\n".join(L) + "\n"


def shlex_quote(s: str) -> str:
    import shlex

    return shlex.quote(s)


def gen_probe_py(root, reads):
    rd = ", ".join(f"({pylit(f)}, {a}, {b})" for f, a, b in reads)
    ss = ",\n    ".join(
        "(" + ", ".join([pylit(str(s["pattern"])), str(bool(s["literal"])), pylit(str(s["path"])), pylit(str(s["glob"])), str(s.get("context", 0)), str(bool(s.get("files_only")))]) + ")" for s in SEARCHES
    )
    return f'''import re, subprocess
from pathlib import Path

R = Path({pylit(str(root))})
print(subprocess.run(["git", "status", "--short"], cwd=R, capture_output=True, text=True).stdout or "(clean)")
for e in sorted(p.name for p in (R / {pylit(PROBE_LS)}).iterdir())[:80]:
    print(e)
for f, a, b in [{rd}]:
    lines = (R / f).read_text().splitlines()
    for i in range(a - 1, min(b, len(lines))):
        print(f"{{i + 1}}:{{lines[i][:200]}}")
for pat, lit, path, glob, ctx, files_only in [
    {ss},
]:
    rx = re.compile(re.escape(pat) if lit else pat)
    n = 0
    for p in sorted((R / path).rglob(glob)):
        if "node_modules" in p.parts:
            continue
        lines = p.read_text(errors="replace").splitlines()
        hits = [i for i, l in enumerate(lines) if rx.search(l)]
        if not hits:
            continue
        if files_only:
            print(f"{{p.relative_to(R)}} ({{len(hits)}})")
            continue
        for i in hits:
            if n >= 30:
                break
            n += 1
            for j in range(max(0, i - ctx), min(len(lines), i + ctx + 1)):
                print(f"{{p.relative_to(R)}}{{':' if j == i else '-'}}{{j + 1}}{{':' if j == i else '-'}}{{lines[j][:200]}}")
'''


def gen_probe_bx(root, reads):
    req = {"root": str(root), "git_status": True, "ls": [PROBE_LS], "reads": [{"file": f, "start": a, "end": b} for f, a, b in reads], "searches": []}
    for s in SEARCHES:
        d = {"pattern": s["pattern"]}
        if not s["literal"]:
            d["literal"] = False
        d["path"] = s["path"]
        d["glob"] = s["glob"]
        if s.get("context"):
            d["context"] = s["context"]
        if s.get("limit"):
            d["limit"] = s["limit"]
        if s.get("files_only"):
            d["files_only"] = True
        req["searches"].append(d)
    body = json.dumps(req, indent=2, ensure_ascii=False)
    return f"batchx probe <<'EOF'\n{body}\nEOF", body


def bench_probe(ctx):
    repo = ctx.repo
    reads = probe_reads(repo)
    rows = []

    def row(approach, turns, calls, emit, read, ms, ms_max, note=""):
        rows.append(dict(approach=approach, turns=turns, calls=calls, emit=emit, read=read, ms=ms, ms_max=ms_max, note=note))

    calls = gen_probe_native(repo, reads, LABEL_ROOT)
    for capped, label in ((False, "native-parallel (uncapped)"), (True, "native-parallel (head_limit=30 on grep)")):
        outs = probe_native_outputs(repo, reads, capped)
        cj = calls
        if capped:
            cj = [({**c, "input": {**c["input"], "head_limit": 30}} if c["name"] == "Grep" and c["input"]["output_mode"] == "content" else c) for c in calls]
        row(label, 1, len(calls), tok(json.dumps(cj, ensure_ascii=False)), sum(tok(o) for o in outs), None, None, "8 calls in one turn; 8 turns if issued sequentially")

    # shell chain (uncapped and capped), python, batchx: real timed runs
    runners = {
        "shell-chain (no caps)": (gen_probe_shell(LABEL_ROOT, reads, capped=False), lambda: timed(["sh", "-c", gen_probe_shell(repo, reads, capped=False)])),
        "shell-chain (cut/head caps)": (gen_probe_shell(LABEL_ROOT, reads, capped=True), lambda: timed(["sh", "-c", gen_probe_shell(repo, reads, capped=True)])),
    }
    pys = ctx.work / "probe_script.py"
    pys.write_text(gen_probe_py(repo, reads), encoding="utf-8")
    runners["python-script (caps)"] = (gen_probe_py(LABEL_ROOT, reads), lambda: timed([PY, str(pys)]))
    emit_bx, body = gen_probe_bx(LABEL_ROOT, reads)
    _, real_body = gen_probe_bx(repo, reads)
    runners["batchx-probe (default caps)"] = (emit_bx, lambda: timed([BATCHX, "probe"], stdin=real_body))
    for name, (emit, fn) in runners.items():
        times, read = [], 0
        for i in range(ctx.warmup + ctx.runs):
            ms, r = fn()
            if i == ctx.warmup:
                read = tok(r.stdout + r.stderr)
                assert "resolveConfig(" in r.stdout, f"{name}: probe output looks wrong: {r.stderr[:200]}"
            if i >= ctx.warmup:
                times.append(ms)
        row(name, 1, 1, tok(emit), read, median(times), max(times))
        print(f"[probe] {name} done", flush=True)
    return dict(reads=[r[0] for r in reads], rows=rows)


def bench_startup(ctx):
    cmds = {
        "batchx --version": [BATCHX, "--version"],
        "python3 -c pass": [PY, "-c", "pass"],
        "sh -c true": ["sh", "-c", "true"],
        "rg --version": ["rg", "--version"],
        "git --version": ["git", "--version"],
    }
    res = {}
    for label, argv in cmds.items():
        ts = [timed(argv)[0] for _ in range(ctx.warmup + 30)][ctx.warmup :]
        res[label] = median(ts)
    return res


# --------------------------------------------------------------------------- report


def env_info(ctx: argparse.Namespace):
    cpu = next((l.split(":", 1)[1].strip() for l in Path("/proc/cpuinfo").read_text().splitlines() if l.startswith("model name")), platform.processor())
    ver = lambda argv: sh(argv, check=False).stdout.strip().splitlines()[0] if shutil.which(argv[0]) else "n/a"
    bx_commit = sh(["git", "-C", str(HERE.parent), "describe", "--always", "--dirty", "--abbrev=7"], check=False).stdout.strip() or "n/a"
    return {
        "cpu": f"{cpu} ({os.cpu_count()} threads)",
        "os": platform.platform(),
        "python": f"{PY} {platform.python_version()}" if PY == sys.executable else ver([PY, "--version"]),
        "batchx": f"{ver([BATCHX, '--version'])} @ {bx_commit}",
        "ripgrep": ver(["rg", "--version"]),
        "patchloom": ver([PATCHLOOM, "--version"]) if PATCHLOOM else "not installed (rows skipped)",
        "git": ver(["git", "--version"]),
        "tokenizer": TOKENIZER,
        "repo": f"{ctx.repo_label} @ {sh(['git', '-C', str(ctx.repo), 'rev-parse', '--short', 'HEAD']).stdout.strip()} ({len(sh(['git', '-C', str(ctx.repo), 'ls-files']).stdout.splitlines())} tracked files)",
        "runs": f"{ctx.runs} timed runs after {ctx.warmup} warmup, median (max in brackets)",
        "seed": ctx.seed,
    }


def fmt_ms(ms, mx):
    return "n/a" if ms is None else f"{ms:.1f} ({mx:.1f})"


def render(ctx, env, edit, fail, leak, hint, probe, startup):
    L = []
    w = L.append
    w("# batchx benchmark results\n")
    w("Generated by `bench/bench.py`. Real execution, no LLM in the loop. See the method notes at the bottom.\n")
    w("## Environment\n")
    for k, v in env.items():
        w(f"- **{k}:** {v}")
    w("\n## 1. Multi-file edit: tokens, turns, time\n")
    w("`emit` = tokens the model writes (tool-call arguments or script). `read` = tokens of tool output the model reads back. Time is process wall time including interpreter start; all approaches run the same verify command (`git diff --stat`). `ok` = every file matched the expected bytes afterwards.\n")
    for s in edit:
        w(f"### {s['id']}: {s['files']} files, {s['ops']} {s['kind']} edits\n")
        w("| approach | turns | tool calls | emit tokens | read tokens | time ms | ok |")
        w("| --- | ---: | ---: | ---: | ---: | ---: | :---: |")
        for r in s["rows"]:
            note = f" ({r['read_note']})" if r["read_note"] else ""
            w(f"| {r['approach']} | {r['turns']} | {r['calls']} | {r['emit']} | {r['read']}{note} | {fmt_ms(r['ms'], r['ms_max'])} | {'yes' if r['ok'] else 'NO'} |")
        w("")
    w("`native-parallel` models one Edit call per anchor (absolute path, old_string, new_string), all in one turn, then a verify turn. It is not timed because tool runtimes differ.\n")
    w("## 2. Behaviour under failure\n")
    w("Each row runs the real approach on a fixture built from real repo files.\n")
    for title, res in fail.items():
        w(f"### {title}\n")
        keys = sorted({k for v in res.values() for k in v})
        w("| approach | " + " | ".join(keys) + " |")
        w("| --- | " + " | ".join("---" for _ in keys) + " |")
        for a, v in res.items():
            w(f"| {a} | " + " | ".join(str(v.get(k, "n/a")) for k in keys) + " |")
        w("")
    w("### F7 secret value reaches model-visible output\n")
    w("Fixture: `.env` (listed in `.gitignore`) holding a fake token. `true` means the token text appeared in the output.\n")
    w("| command | token leaked |")
    w("| --- | :---: |")
    for k, v in leak.items():
        w(f"| `{k}` | {'**yes**' if v else 'no'} |")
    w("\n## 3. Repair-hint quality on a drifted anchor\n")
    w("Random single-character typos injected into real anchors (substitute, delete, swap, insert; seed fixed). `right` = the hint's first candidate is the original line; `listed` = the original line is among tied candidates (`also_at`); `none` = the tool declined to guess; `wrong` = it pointed at another line. Only `wrong` misleads the agent; `none` and `listed` cost at most a re-probe. `python-skill` is the difflib hint of the batch-with-python template (one candidate, first anchor line only); native edit tools and naive scripts give no location at all.\n")
    has_pl = any("patchloom" in v for v in hint.values())
    w("| anchor type | trials | batchx right | listed | none | wrong | python-skill right | none | wrong |" + (" patchloom right | none | wrong |" if has_pl else ""))
    w("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |" + (" ---: | ---: | ---: |" if has_pl else ""))
    for label, v in hint.items():
        b, p = v["batchx"], v["python_skill"]
        q = v.get("patchloom", {})
        extra = f" {q.get('right', 0)} | {q.get('none', 0)} | {q.get('wrong', 0)} |" if has_pl else ""
        w(f"| {label} | {v['n']} | {b.get('right', 0)} | {b.get('listed', 0)} | {b.get('none', 0)} | {b.get('wrong', 0)} | {p.get('right', 0)} | {p.get('none', 0)} | {p.get('wrong', 0)} |" + extra)
    if has_pl:
        w("\npatchloom hint = the `did you mean: ...` text it prints on a missing anchor (no line number; counted `right` when the text is the original line). Its non-`right` trials, for classification:\n")
        for label, v in hint.items():
            for m in v.get("patchloom_misses", []):
                w(f"- {m['outcome']} in {label[:2]}: wanted `{m['want_text'][:60]}`, got `{m['got_text'][:60]}`")
    w("\nEvery non-`right` batchx trial, for classification (identical = same text as the wanted line, a harmless duplicate):\n")
    for label, v in hint.items():
        for m in v.get("misses", []):
            kind = "identical text" if m["want_text"].strip() == m["got_text"].strip() else "different text"
            w(f"- {m['outcome']} in {label[:2]}: `{m['file']}` wanted L{m['want']} `{m['want_text'][:50]}`, got L{m['got']} `{m['got_text'][:50]}` ({kind}, also_at {m['also_at']})")
    w("\n## 4. Read-only probe (git status, ls, 3 line windows, 3 searches)\n")
    w("Reads: " + ", ".join(f"`{r}` 100-139" for r in probe["reads"]) + ". Searches: literal `resolveConfig(` with 1 line of context (limit 30), regex `export (async )?function \\w+Plugin\\(` files only, literal `config` (a very common word; limit 30).\n")
    w("| approach | turns | tool calls | emit tokens | read tokens | time ms |")
    w("| --- | ---: | ---: | ---: | ---: | ---: |")
    for r in probe["rows"]:
        w(f"| {r['approach']} | {r['turns']} | {r['calls']} | {r['emit']} | {r['read']} | {fmt_ms(r['ms'], r['ms_max'])} |")
    w("\nCap semantics differ: `head -30` caps output lines (a context-1 search then yields about 10 matches), while the Python script and batchx cap at 30 matches plus context. Read-token rows are therefore only like-for-like between `python-script` and `batchx-probe`; the uncapped rows show what an unguarded search costs.")
    w("\n## 5. Process start-up\n")
    w("| command | median ms |")
    w("| --- | ---: |")
    for k, v in startup.items():
        w(f"| `{k}` | {v:.1f} |")
    w("\n## Method notes and limits\n")
    w("- Tokens are counted with " + TOKENIZER + ", a proxy: Claude and other models tokenize differently, so compare ratios, not absolutes.")
    w("- The paths inside emitted text are normalised to `" + LABEL_ROOT + "` so the temp directory name does not change token counts.")
    w("- S scenarios: two-line unique anchors from real `.ts`/`.tsx` files, a marker comment is added inside the anchor. I scenarios: a unique one-line anchor gets a comment line after it; batchx uses `after`, every other approach has to write the anchor again in `new`. Fixtures are git repos so verify runs a real `git diff --stat`.")
    w("- R scenarios: a 20-line block (unique first line, `to` line first matches at the block end). R1 shrinks it to 3 lines (the case a range op favours most), R2 comments it out in place so the new text is as long as the old one (the case it favours least). `batchx-json-compact-range` names the block by `from`/`to` plus `lines: 20`; every other approach writes all 20 lines as the anchor.")
    w("- `batchx-json-compact-quiet` sets `verify_output: \"on_fail\"`: the verify command (`git diff --stat`) still runs but its output is only returned on failure.")
    w("- `batchx-json-compact-durable` sets `durable: true` (fsync of every file and directory); the default skips it.")
    w("- `python-skill` is the transaction template from the `batch-with-python` skill, verbatim (verify command swapped to `git diff --stat` for parity). `python-naive` is the generous naive script: per-file `assert old in s`, then write.")
    w("- Not measured: model latency per turn (seconds, dominates wall time), model accuracy, price per token, behaviour of any specific vendor's edit tool beyond the modelled exact-match/unique/no-rollback semantics.")
    w("- One machine, one run of the whole suite; timing rows are medians over the stated runs and will move with load.")
    return "\n".join(L) + "\n"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", help="checkout to benchmark against (default: shallow clone of vitejs/vite v6.0.0)")
    ap.add_argument("--runs", type=int, default=15)
    ap.add_argument("--warmup", type=int, default=3)
    ap.add_argument("--hint-trials", type=int, default=150)
    ap.add_argument("--seed", type=int, default=20261212)
    ap.add_argument("--out", default=str(HERE))
    ap.add_argument("--quick", action="store_true")
    a = ap.parse_args()
    ctx = argparse.Namespace()
    ctx.runs, ctx.warmup, ctx.hint_trials, ctx.seed = (3, 1, 20, a.seed) if a.quick else (a.runs, a.warmup, a.hint_trials, a.seed)
    ctx.work = Path(tempfile.mkdtemp(prefix="batchx-bench-", dir=os.environ.get("TMPDIR") or None))
    if a.repo:
        ctx.repo, ctx.repo_label = Path(a.repo).resolve(), Path(a.repo).name
    else:
        ctx.repo, ctx.repo_label = ctx.work / "vite", "vitejs/vite v6.0.0"
        sh(["git", "clone", "-q", "--depth", "1", "--branch", "v6.0.0", "https://github.com/vitejs/vite", str(ctx.repo)])
    if not shutil.which(BATCHX) and not Path(BATCHX).exists():
        raise SystemExit("batchx not on PATH: cargo install --path . --locked")
    load0 = os.getloadavg()[0]
    try:
        edit = bench_edit(ctx)
        fail = failure_suite(ctx)
        leak = secret_read_leak(ctx)
        hint = hint_study(ctx)
        probe = bench_probe(ctx)
        startup = bench_startup(ctx)
        env = env_info(ctx)
        env["load"] = f"1-minute load average {load0:.1f} at start, {os.getloadavg()[0]:.1f} at end, on {os.cpu_count()} threads"
    finally:
        pass
    out = Path(a.out)
    (out / "results.json").write_text(json.dumps(dict(env=env, edit=edit, failure=fail, secret_read=leak, hint=hint, probe=probe, startup=startup), indent=2, ensure_ascii=False), encoding="utf-8")
    (out / "RESULTS.md").write_text(render(ctx, env, edit, fail, leak, hint, probe, startup), encoding="utf-8")
    shutil.rmtree(ctx.work, ignore_errors=True)
    print(f"wrote {out / 'RESULTS.md'}")


if __name__ == "__main__":
    main()
