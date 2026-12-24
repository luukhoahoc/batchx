#!/usr/bin/env python3
"""After a failing verify command: what is left on disk, and what does it take to get back?

Fixture: 3 small files, an edit to each, then a verify command that fails (exit 1). Measured by
`git status` after the tool has finished: files still modified, untracked files left behind, and
the number of tool calls the agent needs to be back at the original tree.

    python3 bench/revert_bench.py --out bench/revert
    PATCHLOOM=/path/to/patchloom python3 ...     # adds patchloom's `undo`
"""
import argparse
import json
import os
import shutil
import statistics
import subprocess
import time
from pathlib import Path

os.environ.setdefault("BATCHX_TELEMETRY", "0")  # bench calls stay out of `batchx stats`

HERE = Path(__file__).resolve().parent
FILES = {"a.ts": "const a = 1;\n", "b.ts": "const b = 2;\n", "c.ts": "const c = 3;\n"}


def fixture(base: Path) -> Path:
    root = base / "repo"
    if root.exists():
        shutil.rmtree(root)
    root.mkdir(parents=True)
    for k, v in FILES.items():
        (root / k).write_text(v, encoding="utf-8")
    subprocess.run(["git", "init", "-q", "."], cwd=root, check=True)
    subprocess.run(["git", "add", "-A"], cwd=root, check=True)
    subprocess.run(["git", "-c", "user.name=b", "-c", "user.email=b@b", "commit", "-qm", "f"], cwd=root, check=True)
    return root


def batchx(mode):
    req = {"root": ".", "edits": [{"file": k, "ops": [{"old": v.split(" = ")[1].strip(";\n"), "new": "9"}]} for k, v in FILES.items()], "verify": ["exit 1"]}
    if mode:
        req["on_verify_fail"] = mode
    return [("apply", f"batchx apply <<'EOF'\n{json.dumps(req)}\nEOF")]


def skill_template():
    plan = {k: [(v.split(" = ")[1].strip(";\n"), "9", 1)] for k, v in FILES.items()}
    script = (
        "import subprocess, sys\nfrom pathlib import Path\n"
        f"PLAN = {plan!r}\n"
        "staged = {}\nfor name, ops in PLAN.items():\n    t = Path(name).read_text()\n    for old, new, n in ops:\n        assert t.count(old) == n, name\n        t = t.replace(old, new)\n    staged[name] = t\n"
        "for name, t in staged.items():\n    Path(name).write_text(t)\n"
        "sys.exit(subprocess.run('exit 1', shell=True).returncode)  # verify step: constant command\n"
    )
    return [("apply", "python3 - <<'EOF'\n" + script + "EOF")]


def patchloom(undo):
    ops = [{"op": "replace", "path": k, "old": v.split(" = ")[1].strip(";\n"), "new": "9", "unique": True, "require_change": True} for k, v in FILES.items()]
    cmds = [("apply", "patchloom tx - --plan-format json --apply <<'EOF'\n" + json.dumps({"version": 1, "operations": ops}) + "\nEOF\nexit 0")]
    cmds.append(("verify", "exit 1"))
    if undo:
        cmds.append(("undo", "patchloom undo --apply"))
    return cmds


def state(root):
    mod = subprocess.run(["git", "diff", "--name-only"], cwd=root, capture_output=True, text=True).stdout.split()
    untracked = subprocess.run(["git", "ls-files", "--others", "--exclude-standard"], cwd=root, capture_output=True, text=True).stdout.split()
    return mod, untracked


def run(label, cmds, env, base, runs):
    times, last = [], None
    for _ in range(runs):
        root = fixture(base)
        t0 = time.perf_counter()
        results = []
        for name, cmd in cmds:
            r = subprocess.run(["bash", "-c", cmd], cwd=root, env=env, capture_output=True, text=True)
            results.append((name, r.returncode, (r.stdout + r.stderr).strip()))
        times.append((time.perf_counter() - t0) * 1000)
        last = (root, results)
    root, results = last
    mod, untracked = state(root)
    contents_ok = all((root / k).read_text() == v for k, v in FILES.items())
    msg = next((o for n, c, o in results if n == "apply"), "")
    return dict(approach=label, tool_calls=len(cmds) - (1 if any(n == "verify" for n, _ in cmds) else 0), modified_after=len(mod), untracked_left=untracked, tree_restored=contents_ok, ms=round(statistics.median(times), 1), apply_output=msg[:300])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=str(HERE / "revert"))
    ap.add_argument("--runs", type=int, default=15)
    args = ap.parse_args()
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    base = Path(os.environ.get("TMPDIR", "/tmp")) / "bx-revert"
    bindir = base / "bin"
    bindir.mkdir(parents=True, exist_ok=True)
    for name, target in (("batchx", shutil.which("batchx")), ("patchloom", os.environ.get("PATCHLOOM"))):
        link = bindir / name
        if link.is_symlink() or link.exists():
            link.unlink()
        if target:
            link.symlink_to(target)
    env = {"PATH": f"{bindir}:/usr/bin:/bin", "HOME": str(base), "LANG": "C.UTF-8"}
    rows = [
        run("batchx (default: keep)", batchx(None), env, base, args.runs),
        run("batchx (on_verify_fail: revert)", batchx("revert"), env, base, args.runs),
        run("python-skill template", skill_template(), env, base, args.runs),
    ]
    if os.environ.get("PATCHLOOM"):
        rows.append(run("patchloom tx, then failed verify", patchloom(False), env, base, args.runs))
        rows.append(run("patchloom tx, failed verify, `undo --apply`", patchloom(True), env, base, args.runs))
    res = dict(env=dict(date=time.strftime("%Y-%m-%d"), runs=args.runs, load_1min_at_start=round(os.getloadavg()[0], 1), threads=os.cpu_count(), batchx=subprocess.run(["batchx", "--version"], capture_output=True, text=True).stdout.strip(),
                        patchloom=(subprocess.run([os.environ["PATCHLOOM"], "--version"], capture_output=True, text=True).stdout.strip() if os.environ.get("PATCHLOOM") else None)), rows=rows)
    (out / "revert_results.json").write_text(json.dumps(res, indent=1), encoding="utf-8")
    for r in rows:
        print(f"{r['approach']:46} calls={r['tool_calls']} modified_after={r['modified_after']} untracked={r['untracked_left']} restored={r['tree_restored']} {r['ms']} ms")


if __name__ == "__main__":
    main()
