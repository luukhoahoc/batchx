#!/usr/bin/env python3
"""LLM-in-the-loop edit eval: does a model write a correct edit with each tool?

bench.py measures what execution can measure (tokens, time, state after injected failures).
This measures the thing it cannot: given the same task, the same file excerpt and the tool's own
documentation, how often does a model produce an edit that is right, how often does the tool
reject it (and can the model repair it from the error), and how often does a wrong edit go
through silently.

Every task is generated from real files (a pinned vite checkout) with an expected result computed
in Python. A trial gives the model up to two attempts: after a rejected attempt it sees the
tool's real output and tries once more, on the tree as the first attempt left it. A trial is
`ok` only when every file equals its expected bytes and no other file changed.

Needs ALEAM_API_KEY (an OpenAI-compatible endpoint, ALEAM_URL optional). Never prints it.
Optional PATCHLOOM=/path/to/patchloom adds its rows. Run:

    uv run --with tiktoken python bench/llm_eval.py --repo ~/path/to/vite --out bench/llm
    ... --quick          # 6 tasks, 1 sample: harness smoke against the real API
    ... --selftest       # no API: oracle payloads prove the runners and the judge
"""
import argparse
import concurrent.futures as cf
import difflib
import json
import math
import os
import random
import re
import shlex
import shutil
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from collections import Counter, defaultdict
from pathlib import Path

os.environ.setdefault("BATCHX_TELEMETRY", "0")  # bench calls stay out of `batchx stats`

try:
    import tiktoken

    _enc = tiktoken.get_encoding("o200k_base")

    def tok(s: str) -> int:
        return len(_enc.encode(s))
except Exception:  # the harness still runs; token columns become byte/4 estimates
    def tok(s: str) -> int:
        return len(s) // 4


HERE = Path(__file__).resolve().parent
KINDS = ["single", "multi", "block", "insert", "dup", "crlf"]
APPROACHES = ["batchx", "python-skill", "patchloom", "native-edit"]
MAX_ATTEMPTS = 2
KEYWORDS = {
    "const", "return", "function", "async", "await", "import", "from", "export", "default",
    "else", "true", "false", "null", "undefined", "typeof", "this", "class", "interface",
    "string", "number", "boolean", "type", "void", "new", "throw", "catch", "while", "for",
}


# ---------------------------------------------------------------- task generation

def load_pool(repo: Path, rng: random.Random):
    out = subprocess.run(["git", "ls-files", "packages/vite/src/node"], cwd=repo, capture_output=True, text=True, check=True).stdout.split()
    pool = []
    for rel in sorted(out):
        if not rel.endswith(".ts") or "__tests__" in rel or ".spec." in rel or ".d.ts" in rel:
            continue
        raw = (repo / rel).read_bytes()
        if b"\r" in raw or b"\0" in raw:
            continue
        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError:
            continue
        lines = text.split("\n")
        if not 80 <= len(lines) <= 450 or max(len(l) for l in lines) > 160:
            continue
        pool.append((rel, text))
    rng.shuffle(pool)
    return pool


def good(line: str) -> bool:
    s = line.strip()
    return 20 <= len(s) <= 110 and bool(re.search(r"[A-Za-z]{4}", s)) and not s.startswith(("//", "*", "/*", "import ", "export {", "} from"))


def mutate(line: str, rng: random.Random) -> str:
    ind = line[: len(line) - len(line.lstrip())]
    s = line.strip()
    ids = [m for m in re.finditer(r"\b[A-Za-z_][A-Za-z0-9_]{3,}\b", s) if m.group() not in KEYWORDS]
    if ids:
        m = rng.choice(ids)
        s2 = s[: m.end()] + "Next" + s[m.end():]
    else:
        s2 = s + " // changed"
    return ind + s2


def listing(text: str, lo: int, hi: int) -> str:
    lines = text.split("\n")
    lo, hi = max(1, lo), min(len(lines), hi)
    return "\n".join(f"{i:>6}\t{lines[i - 1]}" for i in range(lo, hi + 1))


def pick_unique(lines, rng, text="", count=1):
    # the stripped line must occur exactly `count` times as a SUBSTRING of the file too, or the
    # instruction `change the line X` is ambiguous (X can sit inside a longer line elsewhere)
    idx = [i for i, l in enumerate(lines) if good(l) and lines.count(l) == count and text.count(l.strip()) == count]
    return rng.choice(idx) if idx else None


def make_task(kind: str, n: int, pool, rng: random.Random):
    """Return a task dict, or None when this draw has no usable material."""
    tid = f"{kind}-{n:02d}"
    if kind in ("single", "insert", "dup", "block", "crlf"):
        rel, text = pool[rng.randrange(len(pool))]
        lines = text.split("\n")
        files = {rel: text}
        windows = {}
        if kind == "single":
            i = pick_unique(lines, rng, text)
            if i is None:
                return None
            old, new = lines[i], mutate(lines[i], rng)
            body = f"In `{rel}`, change this line (shown without its indentation):\n```\n{old.strip()}\n```\nso that it reads:\n```\n{new.strip()}\n```\nKeep the line's indentation and change nothing else."
            exp = lines[:i] + [new] + lines[i + 1:]
            windows[rel] = (i + 1 - 20, i + 1 + 20)
        elif kind == "insert":
            i = pick_unique(lines, rng, text)
            if i is None:
                return None
            ind = lines[i][: len(lines[i]) - len(lines[i].lstrip())]
            added = ind + "// bx: reviewed"
            body = f"In `{rel}`, insert this line immediately after the line `{lines[i].strip()}` (same indentation as that line):\n```\n{added.strip()}\n```"
            exp = lines[: i + 1] + [added] + lines[i + 1:]
            windows[rel] = (i + 1 - 20, i + 1 + 20)
        elif kind == "dup":
            idx = [i for i, l in enumerate(lines) if good(l) and lines.count(l) == 2 and text.count(l.strip()) == 2]
            pairs = [(i, j) for i in idx for j in idx if i < j and lines[i] == lines[j] and j - i >= 4]
            if not pairs:
                return None
            i, j = rng.choice(pairs)
            tgt = rng.choice([i, j])
            new = mutate(lines[tgt], rng)
            a, b = max(1, tgt + 1 - 4), tgt + 1 + 4
            body = f"In `{rel}`, the line `{lines[tgt].strip()}` appears twice. Change only the occurrence located within lines {a}-{b} (as numbered in the listing) so that it reads:\n```\n{new.strip()}\n```"
            exp = lines[:tgt] + [new] + lines[tgt + 1:]
            windows[rel] = (min(i, j) + 1 - 12, max(i, j) + 1 + 12)
        else:  # block / crlf
            size = 3 if kind == "crlf" else rng.randint(8, 20)
            starts = [s for s in range(len(lines) - size) if sum(good(l) for l in lines[s:s + size]) >= (2 if kind == "crlf" else 3) and all(l.strip() for l in lines[s:s + size])]
            if not starts:
                return None
            s = rng.choice(starts)
            block = lines[s:s + size]
            gi = [k for k, l in enumerate(block) if good(l)]
            new_block = list(block)
            for k in rng.sample(gi, min(2, len(gi))):
                new_block[k] = mutate(block[k], rng)
            ind = block[0][: len(block[0]) - len(block[0].lstrip())]
            new_block.append(ind + "// bx: reviewed")
            a, b = s + 1, s + size
            body = f"In `{rel}`, replace lines {a}-{b} (as numbered in the listing) with exactly this text:\n```\n" + "\n".join(new_block) + "\n```"
            exp = lines[:s] + new_block + lines[s + size:]
            windows[rel] = (a - 12, b + 12)
        expected = {rel: "\n".join(exp)}
    elif kind == "multi":
        picks = []
        for rel, text in pool:
            lines = text.split("\n")
            i = pick_unique(lines, rng, text)
            if i is not None and rel not in [p[0] for p in picks]:
                picks.append((rel, lines, i))
            if len(picks) == 3:
                break
        if len(picks) < 3:
            return None
        files, expected, windows, parts = {}, {}, {}, []
        for rel, lines, i in picks:
            new = mutate(lines[i], rng)
            files[rel] = "\n".join(lines)
            expected[rel] = "\n".join(lines[:i] + [new] + lines[i + 1:])
            windows[rel] = (i + 1 - 12, i + 1 + 12)
            parts.append(f"- `{rel}`: change the line `{lines[i].strip()}` to `{new.strip()}` (keep its indentation)")
        body = "Make these three changes and nothing else:\n" + "\n".join(parts)
    else:
        raise ValueError(kind)
    if kind == "crlf":
        files = {k: v.replace("\n", "\r\n") for k, v in files.items()}
        expected = {k: v.replace("\n", "\r\n") for k, v in expected.items()}
    if any(files[k] == expected[k] for k in files):
        return None
    shown = "\n".join(f"### {rel}\n{listing(files[rel].replace(chr(13), ''), *windows[rel])}" for rel in files)
    return dict(id=tid, kind=kind, files=files, expected=expected, body=body, listing=shown)


def build_tasks(repo: Path, per_kind: int, seed: int):
    rng = random.Random(seed)
    pool = load_pool(repo, rng)
    tasks = []
    for kind in KINDS:
        n, tries = 0, 0
        while n < per_kind and tries < 200:
            tries += 1
            t = make_task(kind, n + 1, pool, rng)
            if t:
                tasks.append(t)
                n += 1
        if n < per_kind:
            raise SystemExit(f"could only build {n}/{per_kind} `{kind}` tasks from {len(pool)} files")
    return tasks


# ---------------------------------------------------------------- tool docs and runners

def batchx_doc() -> str:
    schema = subprocess.run(["batchx", "schema", "apply"], capture_output=True, text=True, check=True).stdout
    schema = json.dumps(json.loads(schema), separators=(",", ":"))
    return (
        "Write ONE bash script, in a ```bash block. It edits files with `batchx apply`, which reads a single JSON request on stdin, "
        "for example:\n\nbatchx apply <<'EOF'\n{...request...}\nEOF\n\nRequest JSON Schema:\n" + schema +
        "\n\nNothing is written unless every op in every file succeeds. `root` is the repository root given below."
    )


def python_doc() -> str:
    t = (HERE / "baselines" / "skill_python_transaction.tmpl").read_text(encoding="utf-8")
    t = t.replace("from hermes_tools import terminal  # execute_code; in a heredoc use subprocess.run", "import subprocess")
    t = t.replace("W = Path(@@ROOT@@)\n@@PLAN@@", 'W = Path("<repository root>")\nPLAN: dict[Path, list[tuple[str, str, int]]] = {\n    W / "path/to/file": [("old text", "new text", 1)],  # (old, new, expected match count); copy `old` verbatim\n}')
    t = t.replace('print(terminal(f"cd {shlex.quote(str(W))} || exit 1; @@VERIFY@@")["output"])', 'print(subprocess.run(f"cd {shlex.quote(str(W))} || exit 1; git diff --stat", shell=True, capture_output=True, text=True).stdout)')
    return (
        "Write ONE Python 3 script, in a ```python block, by filling in this template (it is the team's standard way to edit several files "
        "atomically: copy each `old` block verbatim, multi-line blocks in triple quotes, wide enough to be unique). Keep the rest of the template unchanged.\n\n```python\n" + t + "```"
    )


def patchloom_doc(pl: str) -> str:
    prompt = subprocess.run([pl, "schema", "--format", "prompt", "--tier", "weak"], capture_output=True, text=True, check=True).stdout
    return (
        "Write ONE bash script, in a ```bash block, that edits files with patchloom. Several operations are applied atomically as a plan on stdin:\n\n"
        "patchloom tx - --plan-format json --apply <<'EOF'\n{\"version\":1,\"operations\":[ ...operations... ]}\nEOF\n\n" + prompt
    )


NATIVE_DOC = (
    "Write ONE JSON array, in a ```json block, of edit-tool calls: [{\"file_path\": \"<absolute path>\", \"old_string\": \"...\", \"new_string\": \"...\"}, ...]. "
    "Each call replaces `old_string` with `new_string` in the file. `old_string` must match the file exactly and occur exactly once: "
    "a call fails when it matches zero times or more than once, so include enough surrounding text to make it unique. Calls run in order, independently; "
    "a failed call does not undo the others."
)


def extract(reply: str, lang: str) -> str:
    m = re.search(r"```[A-Za-z0-9_+-]*\n(.*?)```", reply, re.S)
    return (m.group(1) if m else reply).strip("\n")


def run_cmd(argv, root, env, stdin=None, timeout=60):
    try:
        r = subprocess.run(argv, cwd=root, env=env, input=stdin, capture_output=True, text=True, timeout=timeout)
        return r.returncode, (r.stdout + r.stderr)
    except subprocess.TimeoutExpired:
        return 124, "timed out after %ds" % timeout


def run_native(payload: str, root: Path):
    try:
        calls = json.loads(payload)
        assert isinstance(calls, list)
    except Exception as e:
        return 1, f"not a JSON array of edit calls: {e}"
    results, failed = [], False
    for i, c in enumerate(calls):
        try:
            p = Path(c["file_path"])
            if not p.is_absolute():
                p = root / p
            if root.resolve() not in p.resolve().parents:
                raise ValueError("path outside the repository")
            text = p.read_bytes().decode("utf-8")
            n = text.count(c["old_string"])
            if n == 0:
                raise ValueError("String to replace not found in file.")
            if n > 1:
                raise ValueError(f"Found {n} matches of the string to replace, but expected 1. Provide more surrounding context.")
            p.write_bytes(text.replace(c["old_string"], c["new_string"], 1).encode("utf-8"))
            results.append(f"edit {i}: ok")
        except Exception as e:
            failed = True
            results.append(f"edit {i}: {e}")
    return (1 if failed else 0), "\n".join(results)


def run_payload(approach: str, payload: str, root: Path, env):
    if approach in ("batchx", "patchloom"):
        return run_cmd(["bash", "-e", "-c", payload], root, env)
    if approach == "python-skill":
        script = root.parent / (root.name + ".py")
        script.write_text(payload, encoding="utf-8")
        return run_cmd(["python3", str(script)], root, env)
    if approach == "native-edit":
        return run_native(payload, root)
    raise ValueError(approach)


# ---------------------------------------------------------------- model

class Model:
    def __init__(self, name: str):
        self.name = name
        self.key = os.environ.get("ALEAM_API_KEY")
        self.url = (os.environ.get("ALEAM_URL") or "https://aleam.io.vn/v1").rstrip("/")
        self.calls = 0
        self.lock = threading.Lock()

    def chat(self, messages):
        body = json.dumps({"model": self.name, "messages": messages}).encode()
        last = None
        for attempt in range(6):
            req = urllib.request.Request(self.url + "/chat/completions", data=body, headers={"Authorization": "Bearer " + self.key, "Content-Type": "application/json", "User-Agent": "batchx-bench/1"})
            try:
                with urllib.request.urlopen(req, timeout=240) as r:
                    d = json.load(r)
                with self.lock:
                    self.calls += 1
                u = d.get("usage") or {}
                return d["choices"][0]["message"]["content"] or "", u.get("prompt_tokens", 0), u.get("completion_tokens", 0)
            except urllib.error.HTTPError as e:
                last = f"HTTP {e.code}"
                if e.code not in (408, 409, 429, 500, 502, 503, 504):
                    raise
            except Exception as e:  # network blips
                last = type(e).__name__
            time.sleep(min(60, 3 * 2 ** attempt))
        raise RuntimeError(f"model call failed after retries: {last}")


# ---------------------------------------------------------------- one trial

def make_fixture(base: Path, task) -> Path:
    root = base / "repo"
    if root.exists():
        shutil.rmtree(root)
    root.mkdir(parents=True)
    for rel, text in task["files"].items():
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(text.encode("utf-8"))
    env = dict(os.environ, GIT_AUTHOR_NAME="b", GIT_AUTHOR_EMAIL="b@b", GIT_COMMITTER_NAME="b", GIT_COMMITTER_EMAIL="b@b")
    subprocess.run("git init -q . && git add -A && git commit -q -m fixture", shell=True, cwd=root, env=env, check=True, capture_output=True)
    return root


def judge(root: Path, task):
    """ok when every file equals its expected bytes; dirty when anything differs from the original."""
    ok, dirty = True, False
    for rel, orig in task["files"].items():
        now = (root / rel).read_bytes().decode("utf-8", "replace") if (root / rel).exists() else None
        want = task["expected"].get(rel, orig)
        ok &= now == want
        dirty |= now != orig
    return ok, dirty


def system_prompt(approach, doc, root):
    return f"You edit files in the git repository at {root}. {doc}\n\nReply with the code block only, no explanation."


def user_prompt(task, root):
    return f"Repository root: {root}\n\n{task['body']}\n\nRelevant file contents (line numbers are added for reference and are not part of the file):\n{task['listing']}"


def feedback_text(out: str) -> str:
    out = out.strip()
    if len(out) > 2000:
        out = out[:1000] + "\n[...]\n" + out[-1000:]
    return out or "(no output)"


REVIEW = False


def diff_of(root: Path, task) -> str:
    parts = []
    for rel, orig in task["files"].items():
        p = root / rel
        now = p.read_bytes().decode("utf-8", "replace") if p.exists() else ""
        parts += difflib.unified_diff(orig.splitlines(True), now.splitlines(True), f"a/{rel}", f"b/{rel}", n=3)
    text = "".join(parts)
    return text[:6000] + ("\n[diff cut]" if len(text) > 6000 else "")


def review_verdict(model, task, root) -> str:
    """Would a model shown only the resulting diff accept this change? A probe for echoing the diff back after a
    successful apply: it is independent of the tool that made the change and its tokens are not counted in the row."""
    msg = (f"An editor was given this task:\n\n{user_prompt(task, root)}\n\nIt made this change, shown as a unified diff:\n"
           f"```diff\n{diff_of(root, task)}\n```\nDoes the change do exactly what the task asks, and nothing else? "
           "Answer YES or NO on the first line, then one short reason.")
    reply, _, _ = model.chat([{"role": "user", "content": msg}])
    return "yes" if reply.strip().upper().startswith("YES") else "no"


def review_matrix(rows) -> dict:
    """Detection of silent wrong edits by the reviewer: a catch is a NO on a wrong edit, a false alarm a NO on a right one."""
    out = {}
    for label, rs in [("all", rows)] + [(a, [r for r in rows if r["approach"] == a]) for a in APPROACHES]:
        rs = [r for r in rs if "review" in r]
        wrong, right = [r for r in rs if r["outcome"] == "silent_wrong"], [r for r in rs if r["outcome"] == "ok"]
        out[label] = dict(wrong=len(wrong), caught=sum(r["review"] == "no" for r in wrong), right=len(right), false_alarms=sum(r["review"] == "no" for r in right))
    return out


def run_trial(job, docs, model, base, env):
    task, approach, sample = job
    wd = base / f"{task['id']}-{approach}-{sample}"
    root = make_fixture(wd, task)
    sysmsg = system_prompt(approach, docs[approach], root)
    messages = [{"role": "system", "content": sysmsg}, {"role": "user", "content": user_prompt(task, root)}]
    row = dict(task=task["id"], kind=task["kind"], approach=approach, sample=sample, attempts=0, outcome=None, prompt_tokens=0, completion_tokens=0, payload_tokens=[], first_try_ok=False, dirty_after_reject=False, first_feedback=None, first_payload=None)
    for attempt in range(1, MAX_ATTEMPTS + 1):
        reply, pt, ct = model.chat(messages)
        row["attempts"] = attempt
        row["prompt_tokens"] += pt
        row["completion_tokens"] += ct
        payload = extract(reply, approach)
        row["payload_tokens"].append(tok(payload))
        rc, out = run_payload(approach, payload, root, env)
        ok, dirty = judge(root, task)
        if attempt == 1:
            row["first_payload"] = payload[:1500]
            row["first_feedback"] = feedback_text(out)[:600] if not ok else None
        if ok:
            row["outcome"] = "ok"
            row["first_try_ok"] = attempt == 1
            break
        if rc == 0:  # the tool said success and the tree is wrong: the model has no reason to retry
            row["outcome"] = "silent_wrong"
            break
        row["dirty_after_reject"] |= dirty
        row["outcome"] = "rejected_final"
        messages += [{"role": "assistant", "content": reply}, {"role": "user", "content": f"The tool reported a failure (exit {rc}):\n```\n{feedback_text(out)}\n```\nFix it and reply with the corrected code block only. The files are in whatever state that run left them."}]
    if REVIEW and row["outcome"] in ("ok", "silent_wrong"):
        row["review"] = review_verdict(model, task, root)
    shutil.rmtree(wd, ignore_errors=True)
    return row


# ---------------------------------------------------------------- selftest (no API)

def oracle(approach, task, root):
    """A correct payload for the `single` kind, to prove each runner and the judge work."""
    rel = next(iter(task["files"]))
    old = new = None
    for a, b in zip(task["files"][rel].split("\n"), task["expected"][rel].split("\n")):
        if a != b:
            old, new = a, b
            break
    if approach == "batchx":
        return "batchx apply <<'EOF'\n" + json.dumps({"root": str(root), "edits": [{"file": rel, "ops": [{"old": old, "new": new}]}]}) + "\nEOF"
    if approach == "patchloom":
        return "patchloom tx - --plan-format json --apply <<'EOF'\n" + json.dumps({"version": 1, "operations": [{"op": "replace", "path": rel, "old": old, "new": new, "unique": True, "require_change": True}]}) + "\nEOF"
    if approach == "python-skill":
        return f"from pathlib import Path\np = Path({str(root / rel)!r})\nt = p.read_text(encoding='utf-8')\nassert t.count({old!r}) == 1\np.write_text(t.replace({old!r}, {new!r}), encoding='utf-8')\n"
    return json.dumps([{"file_path": str(root / rel), "old_string": old, "new_string": new}])


def selftest(args, base, env):
    tasks = build_tasks(Path(args.repo), 2, args.seed)
    t = next(x for x in tasks if x["kind"] == "single")
    bad = 0
    for approach in APPROACHES:
        if approach == "patchloom" and not os.environ.get("PATCHLOOM"):
            continue
        root = make_fixture(base / f"self-{approach}", t)
        ok0, _ = judge(root, t)
        rc, out = run_payload(approach, oracle(approach, t, root), root, env)
        ok1, dirty = judge(root, t)
        verdict = "PASS" if (not ok0 and ok1 and rc == 0) else "FAIL"
        bad += verdict == "FAIL"
        print(f"selftest {approach:13} untouched-is-not-ok={not ok0} oracle-ok={ok1} rc={rc} {verdict}" + ("" if verdict == "PASS" else f"\n{out[:400]}"))
    # judge must reject a silent wrong edit and a partial one
    root = make_fixture(base / "self-judge", t)
    rel = next(iter(t["files"]))
    (root / rel).write_bytes((t["files"][rel] + "x").encode())
    ok, dirty = judge(root, t)
    print("selftest judge rejects a wrong edit:", (not ok) and dirty)
    kinds = Counter(x["kind"] for x in tasks)
    print("selftest task kinds:", dict(kinds))
    for k in KINDS:
        tk = next(x for x in tasks if x["kind"] == k)
        print(f"selftest {k}: files={len(tk['files'])} prompt_tokens~{tok(user_prompt(tk, Path('/x/repo')))} CRLF={chr(13) in next(iter(tk['files'].values()))}")
    return 1 if bad else 0


# ---------------------------------------------------------------- aggregate

def wilson(k, n, z=1.96):
    if n == 0:
        return (0.0, 0.0)
    p = k / n
    d = 1 + z * z / n
    c = p + z * z / (2 * n)
    a = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n))
    return ((c - a) / d, (c + a) / d)


def summarize(rows):
    out = {}
    for approach in sorted({r["approach"] for r in rows}, key=APPROACHES.index):
        rs = [r for r in rows if r["approach"] == approach]
        n = len(rs)
        first = sum(r["first_try_ok"] for r in rs)
        final = sum(r["outcome"] == "ok" for r in rs)
        silent = sum(r["outcome"] == "silent_wrong" for r in rs)
        rejected_first = sum((not r["first_try_ok"]) and r["outcome"] != "silent_wrong" or (r["attempts"] > 1) for r in rs)
        recovered = sum(r["outcome"] == "ok" and r["attempts"] > 1 for r in rs)
        dirty = sum(r["dirty_after_reject"] for r in rs)
        out[approach] = dict(
            n=n, first_try_ok=first, final_ok=final, silent_wrong=silent, recovered_after_reject=recovered,
            rejected_final=sum(r["outcome"] == "rejected_final" for r in rs), left_dirty_after_reject=dirty,
            first_ci=wilson(first, n), final_ci=wilson(final, n),
            mean_attempts=round(sum(r["attempts"] for r in rs) / n, 2),
            mean_prompt_tokens=round(sum(r["prompt_tokens"] for r in rs) / n), mean_completion_tokens=round(sum(r["completion_tokens"] for r in rs) / n),
            mean_payload_tokens=round(sum(sum(r["payload_tokens"]) for r in rs) / n),
            by_kind={k: dict(n=len([r for r in rs if r["kind"] == k]), first=sum(r["first_try_ok"] for r in rs if r["kind"] == k), final=sum(r["outcome"] == "ok" for r in rs if r["kind"] == k), silent=sum(r["outcome"] == "silent_wrong" for r in rs if r["kind"] == k)) for k in KINDS},
        )
    return out


def main():
    global REVIEW
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", required=True)
    ap.add_argument("--out", default=str(HERE / "llm"))
    ap.add_argument("--model", default="cx/gpt-6-luna")
    ap.add_argument("--per-kind", type=int, default=5)
    ap.add_argument("--samples", type=int, default=1)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--seed", type=int, default=7)
    ap.add_argument("--approaches", default=",".join(APPROACHES))
    ap.add_argument("--kinds", default=",".join(KINDS), help="subset of task kinds; ids and content stay the same as in a full run")
    ap.add_argument("--quick", action="store_true")
    ap.add_argument("--review", action="store_true", help="after each finished trial, show a model only the diff and ask if it is right (detection probe; not part of the outcome)")
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--show-prompt", action="store_true", help="print one task's prompts and exit (no API)")
    args = ap.parse_args()
    REVIEW = args.review
    if args.quick:
        args.per_kind, args.samples = 1, 1
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    base = Path(os.environ.get("TMPDIR", "/tmp")) / f"bx-llm-{os.getpid()}"  # one per process: two runs must not clean each other's fixtures
    base.mkdir(parents=True, exist_ok=True)

    bindir = base / "bin"
    bindir.mkdir(exist_ok=True)
    bx = shutil.which("batchx")
    assert bx, "batchx not on PATH"
    for name, target in (("batchx", bx), ("patchloom", os.environ.get("PATCHLOOM"))):
        link = bindir / name
        if link.is_symlink() or link.exists():
            link.unlink()
        if target:
            link.symlink_to(target)
    env = {"PATH": f"{bindir}:/usr/bin:/bin", "HOME": str(base), "LANG": "C.UTF-8", "GIT_AUTHOR_NAME": "b", "GIT_AUTHOR_EMAIL": "b@b", "GIT_COMMITTER_NAME": "b", "GIT_COMMITTER_EMAIL": "b@b"}
    os.environ["PATH"] = env["PATH"] + ":" + os.environ["PATH"]

    approaches = [a for a in args.approaches.split(",") if a and (a != "patchloom" or os.environ.get("PATCHLOOM"))]
    if args.selftest:
        sys.exit(selftest(args, base, env))
    docs = {"batchx": batchx_doc(), "python-skill": python_doc(), "native-edit": NATIVE_DOC}
    if "patchloom" in approaches:
        docs["patchloom"] = patchloom_doc(os.environ["PATCHLOOM"])
    tasks = [t for t in build_tasks(Path(args.repo), args.per_kind, args.seed) if t["kind"] in args.kinds.split(",")]
    if args.show_prompt:
        t = tasks[0]
        for a in approaches:
            print("=" * 20, a, "doc tokens:", tok(docs[a]))
        print(user_prompt(t, Path("/x/repo")))
        return
    if not os.environ.get("ALEAM_API_KEY"):
        sys.exit("ALEAM_API_KEY is not set")
    model = Model(args.model)
    jobs = [(t, a, s) for s in range(args.samples) for t in tasks for a in approaches]
    print(f"{len(tasks)} tasks x {len(approaches)} approaches x {args.samples} samples = {len(jobs)} trials, model {args.model}", flush=True)
    rows, t0 = [], time.time()
    with cf.ThreadPoolExecutor(max_workers=args.workers) as ex:
        futs = {ex.submit(run_trial, j, docs, model, base, env): j for j in jobs}
        for f in cf.as_completed(futs):
            j = futs[f]
            try:
                rows.append(f.result())
            except Exception as e:
                rows.append(dict(task=j[0]["id"], kind=j[0]["kind"], approach=j[1], sample=j[2], attempts=0, outcome="harness_error", error=str(e)[:200], first_try_ok=False, dirty_after_reject=False, prompt_tokens=0, completion_tokens=0, payload_tokens=[]))
            if len(rows) % 10 == 0:
                print(f"  {len(rows)}/{len(jobs)} done, {int(time.time() - t0)}s", flush=True)
    errors = [r for r in rows if r["outcome"] == "harness_error"]
    good_rows = [r for r in rows if r["outcome"] != "harness_error"]
    res = dict(
        env=dict(model=args.model, date=time.strftime("%Y-%m-%d"), batchx=subprocess.run(["batchx", "--version"], capture_output=True, text=True).stdout.strip(),
                 patchloom=(subprocess.run([os.environ["PATCHLOOM"], "--version"], capture_output=True, text=True).stdout.strip() if os.environ.get("PATCHLOOM") else None),
                 repo=str(Path(args.repo).name), seed=args.seed, tasks=len(tasks), samples=args.samples, max_attempts=MAX_ATTEMPTS, api_calls=model.calls,
                 doc_tokens={a: tok(docs[a]) for a in approaches}, tokenizer="o200k_base (proxy)"),
        harness_errors=len(errors), summary=summarize(good_rows), review=(review_matrix(good_rows) if args.review else None), rows=sorted(good_rows, key=lambda r: (r["approach"], r["task"], r["sample"])), error_rows=errors,
    )
    (out / "llm_results.json").write_text(json.dumps(res, indent=1, ensure_ascii=False), encoding="utf-8")
    for a, s in res["summary"].items():
        print(f"{a:13} n={s['n']} first={s['first_try_ok']} final={s['final_ok']} silent_wrong={s['silent_wrong']} dirty={s['left_dirty_after_reject']} attempts={s['mean_attempts']} out_tok={s['mean_completion_tokens']} prompt_tok={s['mean_prompt_tokens']}")
    if args.review:
        print("review:", json.dumps(res["review"]))
    print(f"harness errors: {len(errors)}; api calls: {model.calls}; wrote {out / 'llm_results.json'}")


if __name__ == "__main__":
    main()
