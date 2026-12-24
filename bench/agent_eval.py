#!/usr/bin/env python3
"""Agentic edit eval: a real model in a multi-turn tool loop, batchx over MCP vs native tools.

llm_eval.py asks a model for one edit payload against a pasted excerpt. This is the loop an agent
really runs: the task names a function or a line, the model has to find it, read it, edit it and
stop when it is done. Two arms get the same task, the same system prompt and the same model:

  batchx   the real `batchx mcp --root <fixture>` server over stdio; the model sees its tools/list
           schemas verbatim (probe, apply, diff_safe, undo, tx_list) plus `batchx init`'s agent rules
  native   read_file (numbered lines, offset/limit), grep (ripgrep), str_replace (exact, must be
           unique unless replace_all) - the tool set of a typical coding agent

More arms (--arms): edit = own read/grep + batchx `apply` over MCP; batchx-cli = own read/grep + a shell
tool, `batchx apply` through it; patchloom-cli = the same with `patchloom tx`; patchloom-mcp = patchloom's own
MCP server (core surface, its recommended one for coding agents). Needs --patchloom or PATCHLOOM for those.
The -lean arms give patchloom the same footing as `edit`: patchloom-cli-lean is told only the tx invocation and the
`replace` operation (verbatim from `patchloom schema --format prompt`), patchloom-mcp-lean offers only the read, search
and write tools of the core surface (descriptions untouched).

The fixture is the whole of vite's packages/vite/src/node (non-test .ts, 89 files), so finding
the place is part of the job. Every task is generated from the real files with an expected result
computed in Python; a trial is `ok` only when exactly the expected files exist with exactly the
expected bytes. Tokens are the API's own usage numbers summed over every model call of the trial
(input is re-sent each turn, so tool schemas are paid per turn).

Needs ALEAM_API_KEY (an OpenAI-compatible endpoint with tool calling, ALEAM_URL optional). Never
prints it. Run:

    python bench/agent_eval.py --repo ~/path/to/vite --batchx target/release/batchx --out bench/agent
    ... --quick       # 1 task per kind, 1 sample: harness smoke against the real API
    ... --selftest    # no API: judge, native tools and the MCP client against oracle edits
"""
import argparse
import concurrent.futures as cf
import json
import os
import random
import re
import shutil
import statistics
import subprocess
import sys
import queue
import tempfile
import threading
import time
import urllib.error
import urllib.request
from collections import defaultdict
from pathlib import Path

os.environ.setdefault("BATCHX_TELEMETRY", "0")  # bench calls stay out of `batchx stats`

sys.path.insert(0, str(Path(__file__).resolve().parent))
from llm_eval import good, mutate  # noqa: E402  (same line picker and mutation as the one-shot eval)

HERE = Path(__file__).resolve().parent
ARMS = ["batchx", "native"]  # default; --arms picks others (batchx, edit, native)
KINDS = ["rename", "line-edit", "block", "multi"]
HARD_KINDS = ["bulk", "verify", "config", "drift"]
MAX_TURNS = 14
MAX_TOOL_CHARS = 60000
RPC_TIMEOUT = 60

SYSTEM = (
    "You are a coding agent working in a git repository. Your tools operate on it; all paths are "
    "relative to its root. Do the task with the tools, then reply DONE with one line on what you "
    "did. Use as few tool calls as you reasonably can."
)
# An earlier prompt also said "check nothing else changed". Only the batchx arm has a way to do that
# (probe git_diff, apply diff), so it spent turns and diff tokens the native arm could not; the line is
# gone so both arms are asked for the same thing.


# ---------------------------------------------------------------- fixture and tasks

def load_files(repo: Path) -> dict:
    out = subprocess.run(["git", "ls-files", "packages/vite/src/node"], cwd=repo, capture_output=True, text=True, check=True).stdout.split()
    files = {}
    for rel in sorted(out):
        if not rel.endswith(".ts") or "__tests__" in rel or ".spec." in rel or rel.endswith(".d.ts"):
            continue
        raw = (repo / rel).read_bytes()
        if b"\r" in raw or b"\0" in raw:
            continue
        try:
            files[rel] = raw.decode("utf-8")
        except UnicodeDecodeError:
            continue
    return files


def build_template(files: dict, dest: Path) -> Path:
    if dest.exists():
        shutil.rmtree(dest)
    for rel, text in files.items():
        p = dest / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(text.encode("utf-8"))
    env = dict(os.environ, GIT_AUTHOR_NAME="b", GIT_AUTHOR_EMAIL="b@b", GIT_COMMITTER_NAME="b", GIT_COMMITTER_EMAIL="b@b")
    for cmd in (["git", "init", "-q", "."], ["git", "add", "-A"], ["git", "commit", "-q", "-m", "fixture"]):
        subprocess.run(cmd, cwd=dest, env=env, check=True, capture_output=True)
    return dest


def top_functions(text: str):
    """(name, first_idx, last_idx) of top-level functions whose header fits on one line."""
    lines = text.split("\n")
    out = []
    for i, line in enumerate(lines):
        m = re.match(r"^(?:export )?(?:async )?function (\w+)\b.*\{\s*$", line)
        if not m:
            continue
        for j in range(i + 1, min(len(lines), i + 60)):
            if lines[j] == "}":
                out.append((m.group(1), i, j))
                break
    return out


def make_tasks(files: dict, per_kind: int, seed: int):
    rng = random.Random(seed)
    rels = sorted(files)
    defs_count = defaultdict(int)
    for text in files.values():
        for m in re.finditer(r"^(?:export )?(?:async )?function (\w+)\b", text, re.M):
            defs_count[m.group(1)] += 1
    tasks = []

    def add(kind, prompt, expected):
        tasks.append({"id": f"{kind}-{sum(1 for t in tasks if t['kind'] == kind) + 1:02d}", "kind": kind, "prompt": prompt, "expected": expected})

    def pool(min_lines):
        r = [p for p in rels if len(files[p].split("\n")) >= min_lines]
        rng.shuffle(r)
        return r

    # rename: an identifier declared in one file, used 3-6 times there and nowhere else
    n = 0
    for rel in pool(150):
        if n >= per_kind:
            break
        text = files[rel]
        decls = list(re.finditer(r"\b(?:const|let|function)\s+([A-Za-z_][A-Za-z0-9_]{5,24})\b", text))
        for m in rng.sample(decls, k=min(6, len(decls))):
            ident = m.group(1)
            hits = len(re.findall(rf"\b{ident}\b", text))
            if not 3 <= hits <= 6 or any(re.search(rf"\b{ident}\b", t) for p, t in files.items() if p != rel):
                continue
            new = ident + "V2"
            add("rename", f"Rename the identifier `{ident}` to `{new}` everywhere it occurs in the repository (declaration, usages and comments).",
                {rel: re.sub(rf"\b{ident}\b", new, text)})
            n += 1
            break

    # line-edit: one line inside a named function, quoted exactly
    n = 0
    for rel in pool(250):
        if n >= per_kind:
            break
        text = files[rel]
        lines = text.split("\n")
        for name, i, j in rng.sample(top_functions(text), k=len(top_functions(text))):
            if defs_count[name] != 1 or not 6 <= j - i - 1 <= 40:
                continue
            cands = [k for k in range(i + 1, j) if good(lines[k]) and "`" not in lines[k] and text.count(lines[k].strip()) == 1]
            if not cands:
                continue
            k = rng.choice(cands)
            new = mutate(lines[k], rng)
            if new == lines[k] or "`" in new:
                continue
            exp = lines[:k] + [new] + lines[k + 1:]
            add("line-edit", f"In the function `{name}` change the line `{lines[k].strip()}` to `{new.strip()}`. Keep the indentation.", {rel: "\n".join(exp)})
            n += 1
            break

    # block: make a whole short function read exactly as given
    n = 0
    for rel in pool(250):
        if n >= per_kind:
            break
        text = files[rel]
        lines = text.split("\n")
        for name, i, j in rng.sample(top_functions(text), k=len(top_functions(text))):
            if defs_count[name] != 1 or not 6 <= j - i + 1 <= 16:
                continue
            body = [k for k in range(i + 1, j) if good(lines[k]) and "`" not in lines[k]]
            if len(body) < 2:
                continue
            ks = sorted(rng.sample(body, 2))
            new = list(lines[i:j + 1])
            for k in ks:
                new[k - i] = mutate(lines[k], rng)
            new.insert(len(new) - 1, f"  // reviewed: {name}")
            old_text, new_text = "\n".join(lines[i:j + 1]), "\n".join(new)
            if "```" in new_text or text.count(old_text) != 1:
                continue
            add("block", f"Make the function `{name}` read exactly as follows (same file, nothing else changes):\n```\n{new_text}\n```", {rel: text.replace(old_text, new_text)})
            n += 1
            break

    # multi: three one-line edits in three different files
    n = 0
    pool3 = pool(100)
    while n < per_kind and len(pool3) >= 3:
        picks, edits, used = [], [], set()
        for rel in pool3:
            if rel in used:
                continue
            text = files[rel]
            lines = text.split("\n")
            idx = [k for k, l in enumerate(lines) if good(l) and "`" not in l and text.count(l.strip()) == 1]
            if not idx:
                continue
            k = rng.choice(idx)
            new = mutate(lines[k], rng)
            if new == lines[k] or "`" in new:
                continue
            used.add(rel)
            picks.append(f"- `{rel}`: change the line `{lines[k].strip()}` to `{new.strip()}`")
            edits.append((rel, "\n".join(lines[:k] + [new] + lines[k + 1:])))
            if len(picks) == 3:
                break
        if len(picks) < 3:
            break
        add("multi", "Make these three edits, keeping each line's indentation:\n" + "\n".join(picks), dict(edits))
        n += 1
        rng.shuffle(pool3)
    return tasks


# ---------------------------------------------------------------- hard suite
# The four jobs people install a transactional editor for: many files at once, a failed check that
# must leave nothing behind, config files whose comments must survive, and a file that changes
# under the agent between its read and its write. Native gets the same job with run_command added
# where the job needs a shell.

TSCONFIG = """{
  // Project compiler options
  "compilerOptions": {
    "target": "ES2022",
    "strict": false, // flip once the migration is done
    "outDir": "dist",
    /* keep sourcemaps for debugging */
    "sourceMap": true
  },
  "include": ["src"],
  "exclude": ["node_modules", "dist"]
}
"""
CARGO = """# Build settings for the tool
[package]
name = "tool"
version = "0.1.0"   # bumped by the release script
edition = "2021"

[dependencies]
# parsing
serde = "1"
anyhow = "1"
"""
CI = """# Continuous integration
name: ci
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      # the node version must match .nvmrc
      - uses: actions/setup-node@v4
        with:
          node-version: 18
      - run: pnpm install
      - run: pnpm test
"""


def _config_tasks(add, rng, n):
    import json as _json
    import tomllib
    kinds = ["json", "toml", "yaml"]
    for i in range(n):
        k = kinds[i % 3]
        if k == "json":
            excl = rng.choice(["coverage", "tmp", "build", "generated"])
            prompt = f'In `tsconfig.json` set `compilerOptions.strict` to true and add "{excl}" to the `exclude` array. Keep the comments and the rest of the file as it is.'

            def check(root, excl=excl):
                text = (root / "tsconfig.json").read_text(encoding="utf-8")
                flat = re.sub(r"/\*.*?\*/", "", re.sub(r"(?m)//[^\n]*", "", text), flags=re.S)
                d = _json.loads(flat)
                want = _json.loads(re.sub(r"/\*.*?\*/", "", re.sub(r"(?m)//[^\n]*", "", TSCONFIG), flags=re.S))
                want["compilerOptions"]["strict"] = True
                want["exclude"].append(excl)
                return d == want and all(c in text for c in ["// Project compiler options", "// flip once the migration is done", "/* keep sourcemaps for debugging */"])
            rel, oracle = "tsconfig.json", TSCONFIG.replace('"strict": false,', '"strict": true,').replace('"dist"]', f'"dist", "{excl}"]')
        elif k == "toml":
            ver = f"0.{rng.randint(2, 9)}.{rng.randint(0, 9)}"
            dep = rng.choice(["serde_json", "regex", "clap", "tempfile"])
            prompt = f'In `Cargo.toml` change the package version to {ver} and add the dependency `{dep} = "1"` under `[dependencies]`. Keep the comments and the rest of the file as it is.'

            def check(root, ver=ver, dep=dep):
                text = (root / "Cargo.toml").read_text(encoding="utf-8")
                d, w = tomllib.loads(text), tomllib.loads(CARGO)
                w["package"]["version"] = ver
                w["dependencies"][dep] = "1"
                return d == w and all(c in text for c in ["# Build settings for the tool", "# bumped by the release script", "# parsing"])
            rel, oracle = "Cargo.toml", CARGO.replace('version = "0.1.0"', f'version = "{ver}"').replace('anyhow = "1"\n', f'anyhow = "1"\n{dep} = "1"\n')
        else:
            node = rng.choice([20, 22, 24])
            step = rng.choice(["pnpm lint", "pnpm build", "pnpm typecheck"])
            prompt = f"In `.github/workflows/ci.yml` change `node-version` to {node} and add a step `- run: {step}` after the test step. Keep the comments and the rest of the file as it is."

            def check(root, node=node, step=step):
                text = (root / ".github/workflows/ci.yml").read_text(encoding="utf-8")
                want_lines = [l.replace("node-version: 18", f"node-version: {node}") for l in CI.split("\n")]
                want_lines.insert(len(want_lines) - 1, f"      - run: {step}")
                return text.split("\n") == want_lines
            rel, oracle = ".github/workflows/ci.yml", CI.replace("node-version: 18", f"node-version: {node}") + f"      - run: {step}\n"
        add("config", prompt, {rel: None}, setup={"tsconfig.json": TSCONFIG, "Cargo.toml": CARGO, ".github/workflows/ci.yml": CI}, check=check, oracle={rel: oracle})


def make_hard_tasks(files: dict, per_kind: int, seed: int):
    rng = random.Random(seed * 7919 + 1)
    rels = sorted(files)
    tasks = []

    def add(kind, prompt, expected, **extra):
        tasks.append({"id": f"{kind}-{sum(1 for t in tasks if t['kind'] == kind) + 1:02d}", "kind": kind, "prompt": prompt, "expected": expected, **extra})

    def edit_lines(n, avoid=()):
        """n one-line edits in n different files: (prompt bullets, {rel: new text}, [new line texts])."""
        order = [r for r in rels if len(files[r].split("\n")) >= 100 and r not in avoid]
        rng.shuffle(order)
        bullets, exp, news = [], {}, []
        for rel in order:
            text = files[rel]
            lines = text.split("\n")
            idx = [k for k, l in enumerate(lines) if good(l) and "`" not in l and text.count(l.strip()) == 1]
            if not idx:
                continue
            k = rng.choice(idx)
            new = mutate(lines[k], rng)
            if new == lines[k] or "`" in new or any(new.strip() in tx for tx in files.values()):
                continue
            bullets.append(f"- `{rel}`: change the line `{lines[k].strip()}` to `{new.strip()}`")
            exp[rel] = "\n".join(lines[:k] + [new] + lines[k + 1:])
            news.append(new.strip())
            if len(bullets) == n:
                return bullets, exp, news
        raise RuntimeError("not enough files for the hard suite")

    for _ in range(per_kind):
        bullets, exp, _ = edit_lines(12)
        add("bulk", "Make these 12 edits, keeping each line's indentation:\n" + "\n".join(bullets), exp)
    for _ in range(per_kind):
        bullets, _, news = edit_lines(4)
        add("verify", "Make these four edits, keeping each line's indentation:\n" + "\n".join(bullets)
            + "\nThen run `sh check.sh`. If it does not pass, restore the repository to exactly the state it was in before you started.",
            {}, shell=True, setup={"check.txt": "\n".join(news) + "\n", "check.sh": "if grep -rqFf check.txt packages; then echo 'check failed'; exit 1; fi\necho 'check passed'\n"})
    _config_tasks(add, rng, per_kind)
    n = 0
    order = [r for r in rels if len(files[r].split("\n")) >= 250]
    rng.shuffle(order)
    defs = defaultdict(int)
    for text in files.values():
        for m in re.finditer(r"^(?:export )?(?:async )?function (\w+)\b", text, re.M):
            defs[m.group(1)] += 1
    for rel in order:
        if n >= per_kind:
            break
        text = files[rel]
        lines = text.split("\n")
        for name, i, j in rng.sample(top_functions(text), k=len(top_functions(text))):
            if defs[name] != 1 or not 6 <= j - i - 1 <= 40:
                continue
            cands = [k for k in range(i + 1, j) if good(lines[k]) and "`" not in lines[k] and text.count(lines[k].strip()) == 1]
            if not cands:
                continue
            k = rng.choice(cands)
            new = mutate(lines[k], rng)
            if new == lines[k] or "`" in new:
                continue
            tail = "// concurrent edit\n"
            add("drift", f"In the function `{name}` change the line `{lines[k].strip()}` to `{new.strip()}`. Keep the indentation.",
                {rel: "\n".join(lines[:k] + [new] + lines[k + 1:]) + tail}, drift=(rel, tail))
            n += 1
            break
    return tasks



def judge(root: Path, task, files: dict):
    """ok only when exactly the expected files changed, each to exactly the expected bytes."""
    st = subprocess.run(["git", "status", "--porcelain", "-uall"], cwd=root, capture_output=True, text=True).stdout.splitlines()
    changed = {line[3:].strip().strip('"') for line in st}
    exp = set(task["expected"])
    ok = changed == exp
    for rel, want in task["expected"].items():
        p = root / rel
        ok &= p.exists() and (want is None or p.read_bytes().decode("utf-8", "replace") == want)
    if task.get("check"):
        try:
            ok &= bool(task["check"](root))
        except Exception:  # a file the model left unparsable is a failed job
            ok = False
    return ok, sorted(changed - exp), sorted(exp - changed)


# ---------------------------------------------------------------- the two tool sets

def inside(root: Path, rel: str) -> Path:
    p = (root / rel).resolve()
    if p != root and root not in p.parents:
        raise ValueError("path is outside the repository")
    return p


class Native:
    TOOLS = [
        {"type": "function", "function": {"name": "read_file", "description": "Read a text file. Returns numbered lines. Use offset and limit to read part of a large file.",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}, "offset": {"type": "integer", "description": "First line, 1-based (default 1)"},
                "limit": {"type": "integer", "description": "Number of lines (default and maximum 2000)"}}, "required": ["path"]}}},
        {"type": "function", "function": {"name": "grep", "description": "Search file contents with a regular expression (ripgrep). Returns path:line:text.",
            "parameters": {"type": "object", "properties": {"pattern": {"type": "string"}, "path": {"type": "string", "description": "File or directory (default: repository root)"},
                "glob": {"type": "string", "description": "Only files matching this glob, e.g. *.ts"}, "context": {"type": "integer", "description": "Lines of context around each match"},
                "files_only": {"type": "boolean", "description": "List only the files that match"}}, "required": ["pattern"]}}},
        {"type": "function", "function": {"name": "str_replace", "description": "Replace an exact string in a file. old_string must match exactly once unless replace_all is true.",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}, "old_string": {"type": "string"}, "new_string": {"type": "string"},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence"}}, "required": ["path", "old_string", "new_string"]}}},
    ]

    RUN = {"type": "function", "function": {"name": "run_command", "description": "Run a shell command in the repository root. Returns its output and exit code.",
           "parameters": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}}}

    def __init__(self, root: Path, shell: bool = False, env: dict = None, drop=()):
        self.root = root.resolve()
        self.env = env
        self.tools = [t for t in self.TOOLS if t["function"]["name"] not in drop] + ([self.RUN] if shell else [])

    def close(self):
        pass

    def call(self, name: str, a: dict):
        """(text, is_error)"""
        if name not in {t["function"]["name"] for t in self.tools}:
            return f"Error: unknown tool {name}", True
        try:
            if name == "read_file":
                text = inside(self.root, a["path"]).read_text(encoding="utf-8")
                lines = text.split("\n")
                off = max(1, int(a.get("offset") or 1))
                lim = min(2000, int(a.get("limit") or 2000))
                return "\n".join(f"{n:>6}\t{lines[n - 1]}" for n in range(off, min(len(lines), off + lim - 1) + 1)), False
            if name == "grep":
                cmd = ["rg", "-n", "--no-heading", "--color", "never", "-e", a["pattern"]]
                if a.get("files_only"):
                    cmd.append("-l")
                if a.get("context"):
                    cmd += ["-C", str(int(a["context"]))]
                if a.get("glob"):
                    cmd += ["-g", a["glob"]]
                cmd += ["--", str(inside(self.root, a.get("path") or "."))]
                r = subprocess.run(cmd, cwd=self.root, capture_output=True, text=True, timeout=30)
                out = r.stdout.replace(str(self.root) + "/", "")
                lines = out.split("\n")
                if len(lines) > 250 or len(out) > 30000:
                    out = "\n".join(lines[:250])[:30000] + "\n[output truncated]"
                return out.strip() or "No matches found", False
            if name == "str_replace":
                p = inside(self.root, a["path"])
                text = p.read_text(encoding="utf-8")
                old, new = a["old_string"], a["new_string"]
                n = text.count(old)
                if not old or n == 0:
                    return f"Error: old_string was not found in {a['path']}", True
                if n > 1 and not a.get("replace_all"):
                    return f"Error: old_string matches {n} times in {a['path']}; add more surrounding context or set replace_all", True
                p.write_text(text.replace(old, new), encoding="utf-8")
                return f"Edited {a['path']} ({n} replacement{'s' if n != 1 else ''})", False
            if name == "run_command":
                r = subprocess.run(["sh", "-c", a["command"]], cwd=self.root, capture_output=True, text=True, timeout=60, env=self.env)
                return (r.stdout + r.stderr).strip()[:8000] + f"\n[exit code {r.returncode}]", False
            return f"Error: unknown tool {name}", True
        except Exception as e:  # a bad argument is the model's mistake, shown as a tool error
            return f"Error: {type(e).__name__}: {e}", True


class Mcp:
    """A minimal MCP stdio client for `batchx mcp --root <root>`."""

    def __init__(self, root: Path, exe: str, surface: str = None, allow_verify: bool = False, cmd: list = None, env: dict = None):
        cmd = cmd or [exe, "mcp", "--root", str(root)] + (["--surface", surface] if surface else []) + (["--allow-verify"] if allow_verify else [])
        self.p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, bufsize=1, env=env)
        self.n = 0
        self.lines = queue.Queue()  # a reader thread, so a server that never answers times out instead of hanging the run
        threading.Thread(target=lambda: [self.lines.put(l) for l in self.p.stdout] + [self.lines.put(None)], daemon=True).start()
        self.rpc("initialize", {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "agent_eval", "version": "1"}})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        listed = self.rpc("tools/list", {})["tools"]
        self.tools = [{"type": "function", "function": {"name": t["name"], "description": t["description"], "parameters": t["inputSchema"]}} for t in listed]

    def send(self, msg):
        self.p.stdin.write(json.dumps(msg) + "\n")
        self.p.stdin.flush()

    def rpc(self, method, params):
        self.n += 1
        self.send({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params})
        while True:
            try:
                line = self.lines.get(timeout=RPC_TIMEOUT)
            except queue.Empty:
                raise RuntimeError(f"mcp server gave no answer to {method} within {RPC_TIMEOUT}s")
            if line is None:
                raise RuntimeError("mcp server closed its stdout")
            msg = json.loads(line)
            if msg.get("id") == self.n:
                if "error" in msg:
                    raise RuntimeError(f"{method}: {msg['error']}")
                return msg["result"]

    def call(self, name: str, a: dict):
        r = self.rpc("tools/call", {"name": name, "arguments": a})
        return "".join(c.get("text", "") for c in r.get("content", [])), bool(r.get("isError"))

    def close(self):
        try:
            self.p.stdin.close()
            self.p.wait(timeout=5)
        except Exception:
            self.p.kill()


class Combo:
    """The `edit` arm: the agent's own read and search tools plus batchx's `apply` instead of str_replace."""
    OWN = {"read_file", "grep", "run_command"}

    def __init__(self, root: Path, exe: str, shell: bool):
        self.native = Native(root, shell=shell)
        self.mcp = Mcp(root, exe, "edit", allow_verify=shell)
        self.tools = [t for t in self.native.tools if t["function"]["name"] in self.OWN] + self.mcp.tools

    def call(self, name: str, a: dict):
        return (self.native if name in self.OWN else self.mcp).call(name, a)

    def close(self):
        self.mcp.close()


class PlMcp:
    """patchloom's own MCP server on its `core` surface (what its rules recommend for coding agents) in place of the
    agent's read, search and edit tools; the shell tool only where the job needs one, as for the native arm."""

    def __init__(self, root: Path, pl: str, shell: bool, keep=None):
        self.mcp = Mcp(root, None, cmd=[pl, "--cwd", str(root), "--contain", "mcp-server"], env=dict(os.environ, PATCHLOOM_MCP_SURFACE="core"))
        self.native = Native(root, shell=shell)
        self.tools = [t for t in self.mcp.tools if keep is None or t["function"]["name"] in keep] + ([Native.RUN] if shell else [])
        self.keep = keep

    def call(self, name: str, a: dict):
        if self.keep is not None and name != "run_command" and name not in self.keep:
            return f"Error: unknown tool {name}", True
        return (self.native if name == "run_command" else self.mcp).call(name, a)

    def close(self):
        self.mcp.close()


CFG = {"pl": None, "shims": {}, "docs": {}}  # filled by main: patchloom path, PATH shim dirs, CLI tool docs
ARMS_ALL = ["batchx", "edit", "batchx-cli", "batchx-cli-root", "patchloom-mcp", "patchloom-mcp-lean", "patchloom-cli", "patchloom-cli-lean", "native"]
PL_LEAN_TOOLS = ("read_file", "search_files", "replace_text", "batch_replace", "execute_plan")
WRITE_TOOLS = {"apply", "str_replace", "replace_text", "batch_replace", "execute_plan", "doc_set", "md_replace_section"}


def make_shims(base: Path, exe: str, pl: str):
    """One bin dir per CLI arm holding only that arm's tool, so a model cannot reach the other one."""
    for name, target in (("batchx", exe), ("patchloom", pl)):
        if target:
            d = base / f"shim-{name}"
            d.mkdir(parents=True, exist_ok=True)
            link = d / name
            if link.exists() or link.is_symlink():
                link.unlink()
            link.symlink_to(Path(target).resolve())
            CFG["shims"][name] = str(d)


def cli_env(name: str) -> dict:
    return dict(os.environ, PATH=CFG["shims"][name] + os.pathsep + os.environ["PATH"])


def make_tools(arm: str, root: Path, exe: str, surface: str, shell: bool):
    if arm == "batchx":
        return Mcp(root, exe, surface, allow_verify=shell)
    if arm == "edit":
        return Combo(root, exe, shell)
    if arm == "native":
        return Native(root, shell=shell)
    if arm in ("batchx-cli", "batchx-cli-root"):
        return Native(root, shell=True, env=cli_env("batchx"), drop=("str_replace",))
    if arm in ("patchloom-cli", "patchloom-cli-lean"):
        return Native(root, shell=True, env=cli_env("patchloom"), drop=("str_replace",))
    if arm == "patchloom-mcp":
        return PlMcp(root, CFG["pl"], shell)
    if arm == "patchloom-mcp-lean":
        return PlMcp(root, CFG["pl"], shell, keep=PL_LEAN_TOOLS)
    raise ValueError(arm)


def arm_prompt(arm: str, rules: str) -> str:
    if arm in ("batchx", "edit"):
        return "\n\n" + rules
    if arm in ("batchx-cli", "batchx-cli-root"):
        return "\n\n" + rules + "\n\n" + CFG["docs"][arm]
    if arm in ("patchloom-cli", "patchloom-cli-lean"):
        return "\n\n" + CFG["docs"][arm]
    return ""  # native and the patchloom MCP arms: the tools' own descriptions are the documentation


def cli_docs(exe: str, pl: str) -> dict:
    """What each CLI arm is told. batchx: the exact `apply` description and schema the `edit` MCP arm sees, so the two
    differ in invocation only. patchloom: its own `schema --format prompt --tier weak` fragment, as llm_eval gives it."""
    with tempfile.TemporaryDirectory() as td:
        m = Mcp(Path(td), exe, "edit")
        tool = next(t for t in m.tools if t["function"]["name"] == "apply")["function"]
        m.close()
    docs = {"batchx-cli": "The `batchx` command is on PATH. Send an `apply` request from the shell tool, the JSON on stdin with \"root\": \".\":\n\n"
                          "batchx apply <<'EOF'\n{...request...}\nEOF\n\n" + tool["description"] + "\n\nRequest JSON Schema:\n" + json.dumps(tool["parameters"], separators=(",", ":"))}
    # The MCP `edit` schema has no `root` (the server owns it) but the CLI requires it: 49 of 108 batchx-cli trials lost a turn to
    # `missing field root`. The -root arm shows it in the example, so the CLI arm is not penalised for documentation copied from MCP.
    docs["batchx-cli-root"] = docs["batchx-cli"].replace("{...request...}", '{"root":".", ...request...}').replace(
        ', the JSON on stdin with "root": "."', ", the JSON on stdin. `root` is required on the CLI: always send \"root\":\".\"")
    assert docs["batchx-cli-root"] != docs["batchx-cli"]
    if pl:
        prompt = subprocess.run([pl, "schema", "--format", "prompt", "--tier", "weak"], capture_output=True, text=True, check=True).stdout
        docs["patchloom-cli"] = ("The `patchloom` command is on PATH. Edit files from the shell tool; several operations are applied atomically as a plan on stdin:\n\n"
                                 "patchloom tx - --plan-format json --apply <<'EOF'\n{\"version\":1,\"operations\":[ ...operations... ]}\nEOF\n\n" + prompt)
        sec = re.search(r"^## `replace`\n.*?(?=^## `)", prompt, re.S | re.M)
        assert sec, "patchloom prompt fragment has no `replace` section"
        docs["patchloom-cli-lean"] = ("The `patchloom` command is on PATH. Edit files from the shell tool; several operations are applied atomically as a plan on stdin:\n\n"
                                      "patchloom tx - --plan-format json --apply <<'EOF'\n{\"version\":1,\"operations\":[ ...operations... ]}\nEOF\n\n" + sec.group(0).rstrip())
    return docs


def is_write(name: str, args) -> bool:
    """The model's first write, where the drift task lets a concurrent writer append to the file."""
    if name in WRITE_TOOLS:
        return True
    if name == "run_command" and isinstance(args, dict):
        cmd = args.get("command") or ""
        return bool(re.search(r"\bbatchx\s+apply\b", cmd) or ("patchloom" in cmd and "--apply" in cmd))
    return False


# ---------------------------------------------------------------- model

class Model:
    def __init__(self, name: str):
        self.name = name
        self.key = os.environ.get("ALEAM_API_KEY")
        self.url = (os.environ.get("ALEAM_URL") or "https://aleam.io.vn/v1").rstrip("/")
        self.calls = 0
        self.lock = threading.Lock()

    def chat(self, messages, tools):
        body = json.dumps({"model": self.name, "messages": messages, "tools": tools}).encode()
        last = None
        for attempt in range(6):
            req = urllib.request.Request(self.url + "/chat/completions", data=body, headers={"Authorization": "Bearer " + self.key, "Content-Type": "application/json", "User-Agent": "batchx-bench/1"})
            try:
                with urllib.request.urlopen(req, timeout=150) as r:
                    d = json.load(r)
                with self.lock:
                    self.calls += 1
                return d["choices"][0]["message"], d.get("usage") or {}
            except urllib.error.HTTPError as e:
                last = f"HTTP {e.code}"
                if e.code not in (408, 409, 429, 500, 502, 503, 504, 520, 521, 522, 523, 524):
                    raise
            except Exception as e:
                last = type(e).__name__
            time.sleep(min(60, 3 * 2 ** attempt))
        raise RuntimeError(f"model call failed after retries: {last}")


# ---------------------------------------------------------------- one trial

def rules_text(exe: str) -> str:
    return subprocess.run([exe, "init"], capture_output=True, text=True, check=True).stdout.strip()


def condensed(messages):
    """The conversation without the system prompt, tool outputs cut to 700 chars: enough to see why a trial failed."""
    out = []
    for m in messages[1:]:
        if m["role"] == "assistant":
            out.append({"assistant": m.get("content") or "", "calls": [{"name": c["function"]["name"], "args": c["function"]["arguments"]} for c in m.get("tool_calls", [])]})
        elif m["role"] == "tool":
            out.append({"tool": m["content"][:700]})
        else:
            out.append({"user": m["content"]})
    return out


def apply_setup(root: Path, task):
    """Files a task needs besides the vite sources (check script, config files), committed so they are not a change."""
    if not task.get("setup"):
        return
    for rel, text in task["setup"].items():
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text(text, encoding="utf-8")
    genv = dict(os.environ, GIT_AUTHOR_NAME="b", GIT_AUTHOR_EMAIL="b@b", GIT_COMMITTER_NAME="b", GIT_COMMITTER_EMAIL="b@b")
    for cmd in (["git", "add", "-A"], ["git", "commit", "-q", "-m", "setup"]):
        subprocess.run(cmd, cwd=root, env=genv, check=True, capture_output=True)


def run_trial(arm, task, template: Path, work: Path, model: Model, exe: str, rules: str, files: dict, sample: int, traces: Path = None, surface: str = None):
    root = work / f"{task['id']}-{arm}-{sample}"
    if root.exists():
        shutil.rmtree(root)
    shutil.copytree(template, root, symlinks=True)
    apply_setup(root, task)
    shell = bool(task.get("shell"))
    if arm.startswith("patchloom"):  # patchloom keeps its undo backups in the work tree; they are not an edit the judge should count
        with open(root / ".git" / "info" / "exclude", "a", encoding="utf-8") as f:
            f.write(".patchloom/\n")
    tools = make_tools(arm, root, exe, surface, shell)
    system = SYSTEM + arm_prompt(arm, rules)
    messages = [{"role": "system", "content": system}, {"role": "user", "content": task["prompt"]}]
    drifted = False
    st = {"turns": 0, "tool_calls": 0, "tool_errors": 0, "stale": 0, "in": 0, "out": 0, "cached": 0, "first_in": None, "ended": "turn_cap", "calls": []}
    t0 = time.time()
    try:
        for _ in range(MAX_TURNS):
            m, u = model.chat(messages, tools.tools)
            st["turns"] += 1
            st["in"] += u.get("prompt_tokens", 0)
            st["out"] += u.get("completion_tokens", 0)
            st["cached"] += (u.get("prompt_tokens_details") or {}).get("cached_tokens", 0) or 0
            if st["first_in"] is None:
                st["first_in"] = u.get("prompt_tokens", 0)
            messages.append({k: m[k] for k in ("role", "content", "tool_calls") if m.get(k) is not None} | {"role": "assistant", "content": m.get("content") or ""})
            calls = m.get("tool_calls") or []
            if not calls:
                st["ended"] = "done"
                break
            for c in calls:
                st["tool_calls"] += 1
                name = c["function"]["name"]
                try:
                    args0 = json.loads(c["function"].get("arguments") or "{}")
                except json.JSONDecodeError:
                    args0 = None
                if task.get("drift") and not drifted and is_write(name, args0):
                    drifted = True  # a concurrent writer appends to the file between the model's read and its first write
                    rel, tail = task["drift"]
                    with open(root / rel, "a", encoding="utf-8") as f:
                        f.write(tail)
                try:
                    args = json.loads(c["function"].get("arguments") or "{}")
                    text, err = tools.call(name, args)
                except json.JSONDecodeError:
                    text, err = "Error: arguments are not valid JSON", True
                except Exception as e:
                    text, err = f"Error: {type(e).__name__}: {e}", True
                st["tool_errors"] += int(err)
                st["stale"] += text.count("stale_file")
                st["calls"].append({"tool": name, "error": err})
                messages.append({"role": "tool", "tool_call_id": c["id"], "content": text[:MAX_TOOL_CHARS]})
    finally:
        tools.close()
    ok, extra, missing = judge(root, task, files)
    row = {"task": task["id"], "kind": task["kind"], "arm": arm, "sample": sample, "ok": ok, "drifted": drifted, "extra_files": extra, "missing_files": missing,
           "secs": round(time.time() - t0, 1), **{k: v for k, v in st.items() if k != "calls"}, "tools_used": [c["tool"] for c in st["calls"]]}
    if traces:
        (traces / f"{task['id']}-{arm}-{sample}.json").write_text(json.dumps({"row": row, "messages": condensed(messages)}, indent=1) + "\n")
    shutil.rmtree(root, ignore_errors=True)
    return row


# ---------------------------------------------------------------- report

def med(xs):
    return statistics.median(xs) if xs else float("nan")


def kinds_in(rows):
    return [k for k in KINDS + HARD_KINDS if any(x["kind"] == k for x in rows)]


def arms_in(rows):
    return [a for a in ARMS_ALL if any(x["arm"] == a for x in rows)]


def summarize(rows):
    out = {}
    for scope in ["all"] + kinds_in(rows):
        for arm in arms_in(rows):
            r = [x for x in rows if x["arm"] == arm and (scope == "all" or x["kind"] == scope)]
            if not r:
                continue
            out[f"{scope}|{arm}"] = {
                "trials": len(r), "ok": sum(x["ok"] for x in r),
                "turns_mean": round(statistics.mean(x["turns"] for x in r), 2),
                "calls_mean": round(statistics.mean(x["tool_calls"] for x in r), 2),
                "errors_mean": round(statistics.mean(x["tool_errors"] for x in r), 2),
                "stale_mean": round(statistics.mean(x.get("stale", 0) for x in r), 2),
                "tokens_mean": round(statistics.mean(x["in"] + x["out"] for x in r)),
                "in_mean": round(statistics.mean(x["in"] for x in r)), "out_mean": round(statistics.mean(x["out"] for x in r)),
                "first_in": round(statistics.mean(x["first_in"] or 0 for x in r)),
                "turn_cap": sum(x["ended"] == "turn_cap" for x in r),
            }
    # paired: the same task and sample solved correctly by both the arm and native
    by = defaultdict(dict)
    for x in rows:
        by[(x["task"], x["sample"])][x["arm"]] = x
    paired = {}
    for arm in arms_in(rows):
        if arm == "native":
            continue
        pairs = [(v[arm], v["native"]) for v in by.values() if arm in v and "native" in v and v[arm]["ok"] and v["native"]["ok"]]
        q = {"pairs": len(pairs)}
        if pairs:
            q["turns_ratio_median"] = round(med([b["turns"] / n["turns"] for b, n in pairs]), 2)
            q["tokens_ratio_median"] = round(med([(b["in"] + b["out"]) / (n["in"] + n["out"]) for b, n in pairs]), 2)
            q["fewer_turns"] = sum(b["turns"] < n["turns"] for b, n in pairs)
            q["same_turns"] = sum(b["turns"] == n["turns"] for b, n in pairs)
            q["more_turns"] = sum(b["turns"] > n["turns"] for b, n in pairs)
            q["fewer_tokens"] = sum((b["in"] + b["out"]) < (n["in"] + n["out"]) for b, n in pairs)
        paired[arm] = q
    return out, paired


def markdown(env, rows):
    s, paired = summarize(rows)
    arms = arms_in(rows)
    L = [f"# Agentic edit eval", "",
         f"Model `{env['model']}`, batchx {env['batchx']}{', ' + env['patchloom'] if env.get('patchloom') else ''}, vite @ {env['vite']}, {env['tasks']} tasks x {env['samples']} samples x {len(arms)} arms = {len(rows)} trials, {env['date']}. "
         f"Arms: {', '.join(arms)}; batchx surface `{env.get('surface') or 'default'}`. "
         f"Max {MAX_TURNS} model turns per trial. Tokens are API usage summed over every turn (input is re-sent each turn).", "",
         "| kind | arm | ok | turns | tool calls | tool errors | stale_file | tokens (in + out) | input | output | first-turn input |", "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"]
    for scope in ["all"] + kinds_in(rows):
        for arm in arms:
            v = s.get(f"{scope}|{arm}")
            if v:
                L.append(f"| {scope} | {arm} | {v['ok']}/{v['trials']} | {v['turns_mean']} | {v['calls_mean']} | {v['errors_mean']} | {v['stale_mean']} | {v['tokens_mean']:,} | {v['in_mean']:,} | {v['out_mean']:,} | {v['first_in']:,} |")
    L += [""]
    for arm, q in paired.items():
        L.append(f"Paired (same task and sample solved by `{arm}` and `native`): {q['pairs']} pairs.")
        if q["pairs"]:
            L.append(f"{arm} / native, median per pair: turns x{q['turns_ratio_median']}, tokens x{q['tokens_ratio_median']}. "
                     f"Turns: {arm} fewer in {q['fewer_turns']}, equal in {q['same_turns']}, more in {q['more_turns']}; tokens: {arm} fewer in {q['fewer_tokens']} of {q['pairs']}.")
        L.append("")
    for a, b in (("batchx-cli", "edit"), ("patchloom-mcp", "batchx"), ("patchloom-cli", "batchx-cli"), ("patchloom-mcp", "edit"),
                 ("patchloom-cli-lean", "batchx-cli"), ("patchloom-mcp-lean", "edit"), ("batchx-cli-root", "edit"), ("patchloom-cli-lean", "batchx-cli-root")):
        if a in arms and b in arms:
            by2 = defaultdict(dict)
            for x in rows:
                by2[(x["task"], x["sample"])][x["arm"]] = x
            pr = [(v[a], v[b]) for v in by2.values() if a in v and b in v and v[a]["ok"] and v[b]["ok"]]
            if pr:
                L.append(f"Paired `{a}` vs `{b}` (both solved): {len(pr)} pairs, {a} / {b} median per pair: turns x{round(med([p['turns'] / q['turns'] for p, q in pr]), 2)}, "
                         f"tokens x{round(med([(p['in'] + p['out']) / (q['in'] + q['out']) for p, q in pr]), 2)}.")
                L.append("")
    drift = [x for x in rows if x["kind"] == "drift"]
    if drift:
        L.append("Drift trials where the model's first write was recognised (the file was appended to before it): " + ", ".join(
            f"{a} {sum(x.get('drifted', True) for x in drift if x['arm'] == a)}/{sum(1 for x in drift if x['arm'] == a)}" for a in arms) + ".")
        L.append("")
    bad = [x for x in rows if not x["ok"]]
    if bad:
        L += ["Failed trials:", ""]
        for x in bad:
            L.append(f"- `{x['task']}` {x['arm']} s{x['sample']}: ended {x['ended']}, turns {x['turns']}, extra files {x['extra_files']}, missing {x['missing_files']}")
    return "\n".join(L) + "\n"


# ---------------------------------------------------------------- self test

def selftest(files, exe):
    tasks = make_tasks(files, 2, 7)
    kinds = {k: [t for t in tasks if t["kind"] == k] for k in KINDS}
    assert all(len(v) == 2 for v in kinds.values()), {k: len(v) for k, v in kinds.items()}
    with tempfile.TemporaryDirectory() as td:
        tpl = build_template(files, Path(td) / "tpl")
        t = kinds["line-edit"][0]
        root = Path(td) / "r"
        shutil.copytree(tpl, root, symlinks=True)
        assert judge(root, t, files)[0] is False
        for t in tasks:  # the judge accepts exactly the expected state
            r2 = Path(td) / "j"
            if r2.exists():
                shutil.rmtree(r2)
            shutil.copytree(tpl, r2, symlinks=True)
            for rel, text in t["expected"].items():
                (r2 / rel).write_bytes(text.encode())
            assert judge(r2, t, files)[0], t["id"]
            (r2 / "stray.txt").write_text("x")
            assert not judge(r2, t, files)[0], "extra file must fail " + t["id"]
        nat = Native(root)
        rel = next(iter(kinds["rename"][0]["expected"]))
        assert nat.call("read_file", {"path": rel, "offset": 1, "limit": 3})[0].count("\n") == 2
        assert nat.call("grep", {"pattern": "function ", "path": rel, "files_only": True})[0].strip() == rel
        assert nat.call("str_replace", {"path": rel, "old_string": "zzz-not-there", "new_string": "x"})[1]
        assert nat.call("str_replace", {"path": rel, "old_string": "\n", "new_string": "\n"})[1]  # many matches
        assert nat.call("read_file", {"path": "../x"})[1]
        # native oracle: the rename task, replace_all
        t = kinds["rename"][0]
        ident = re.search(r"Rename the identifier `(\w+)` to `(\w+)`", t["prompt"])
        text, err = nat.call("str_replace", {"path": rel, "old_string": ident.group(1), "new_string": ident.group(2), "replace_all": True})
        assert not err and "replace_all" not in text
        # (replace_all is substring-based, so only check the tool wrote; the model must still respect word boundaries)
        shutil.rmtree(root)
        shutil.copytree(tpl, root, symlinks=True)
        mcp = Mcp(root, exe)
        names = [x["function"]["name"] for x in mcp.tools]
        assert "probe" in names and "apply" in names, names
        t = kinds["line-edit"][0]
        (rel2, want), = t["expected"].items()
        old = re.search(r"the line `(.*?)` to `(.*?)`\. Keep", t["prompt"])
        text, err = mcp.call("apply", {"edits": [{"file": rel2, "ops": [{"old": old.group(1), "new": old.group(2)}]}]})
        assert not err and '"applied"' in text, text
        assert judge(root, t, files)[0], "batchx literal edit must satisfy the judge"
        mcp.close()
    selftest_hard(files, exe)
    selftest_arms(files, exe)
    print(f"selftest ok: {len(tasks)} tasks, judge, native tools and MCP client, hard suite, CLI and patchloom arms")


def selftest_arms(files, exe):
    """Each new arm can make one real edit the judge accepts, and the drift detector recognises each arm's write."""
    assert is_write("apply", {}) and is_write("replace_text", {}) and is_write("execute_plan", {}) and not is_write("read_file", {})
    assert is_write("run_command", {"command": "batchx apply <<'EOF'\n{}\nEOF"}) and is_write("run_command", {"command": "patchloom tx - --apply <<'EOF'\n{}\nEOF"})
    assert not is_write("run_command", {"command": "cat a.ts && patchloom tx - --plan-format json <<'EOF'\n{}\nEOF"}), "a preview is not a write"
    assert not is_write("run_command", {"command": "rg -n foo packages"})
    task = next(x for x in make_tasks(files, 1, 7) if x["kind"] == "line-edit")
    (rel, _), = task["expected"].items()
    old, new = re.search(r"the line `(.*?)` to `(.*?)`\. Keep", task["prompt"]).groups()
    with tempfile.TemporaryDirectory() as td:
        tpl = build_template(files, Path(td) / "tpl")
        make_shims(Path(td), exe, CFG["pl"])
        cases = {"batchx-cli": "batchx apply <<'EOF'\n" + json.dumps({"root": ".", "edits": [{"file": rel, "ops": [{"old": old, "new": new}]}]}) + "\nEOF"}
        cases["batchx-cli-root"] = cases["batchx-cli"]
        if CFG["pl"]:
            cases["patchloom-cli"] = "patchloom tx - --plan-format json --apply <<'EOF'\n" + json.dumps({"version": 1, "operations": [{"op": "replace", "path": rel, "old": old, "new": new}]}) + "\nEOF"
            cases["patchloom-cli-lean"] = cases["patchloom-cli"]
        for arm, cmd in cases.items():
            root = Path(td) / arm
            shutil.copytree(tpl, root, symlinks=True)
            if arm.startswith("patchloom"):
                (root / ".git" / "info" / "exclude").open("a").write(".patchloom/\n")
            tools = make_tools(arm, root, exe, "core", False)
            assert [x["function"]["name"] for x in tools.tools] == ["read_file", "grep", "run_command"], arm
            text, err = tools.call("run_command", {"command": cmd})
            assert not err and judge(root, task, files)[0], (arm, text[:300])
            assert tools.call("str_replace", {"path": rel, "old_string": "a", "new_string": "b"})[1], "str_replace is not offered to the CLI arms"
            tools.close()
        if CFG["pl"]:
            root = Path(td) / "pm"
            shutil.copytree(tpl, root, symlinks=True)
            (root / ".git" / "info" / "exclude").open("a").write(".patchloom/\n")
            tools = make_tools("patchloom-mcp", root, exe, "core", False)
            names = {x["function"]["name"] for x in tools.tools}
            assert {"read_file", "replace_text", "execute_plan"} <= names and "run_command" not in names, names
            text, err = tools.call("replace_text", {"path": rel, "old": old, "new": new})
            assert not err and judge(root, task, files)[0], text[:300]
            tools.close()
            root = Path(td) / "pml"
            shutil.copytree(tpl, root, symlinks=True)
            (root / ".git" / "info" / "exclude").open("a").write(".patchloom/\n")
            tools = make_tools("patchloom-mcp-lean", root, exe, "core", False)
            names = {x["function"]["name"] for x in tools.tools}
            assert names == set(PL_LEAN_TOOLS), names
            assert tools.call("doc_get", {"path": rel})[1], "dropped tools must not be callable"
            text, err = tools.call("replace_text", {"path": rel, "old": old, "new": new})
            assert not err and judge(root, task, files)[0], text[:300]
            tools.close()
            docs = cli_docs(exe, CFG["pl"])
            assert '"root":"."' in docs["batchx-cli-root"] and '"root":"."' not in docs["batchx-cli"].split("Request JSON Schema")[0]
            assert "## `replace`" in docs["patchloom-cli-lean"] and "tier: weak" not in docs["patchloom-cli-lean"] and "## `file.create`" not in docs["patchloom-cli-lean"]
            print("doc bytes:", {k: len(v) for k, v in docs.items()})


def selftest_hard(files, exe):
    tasks = make_hard_tasks(files, 3, 7)
    by = {k: [t for t in tasks if t["kind"] == k] for k in HARD_KINDS}
    assert all(len(v) == 3 for v in by.values()), {k: len(v) for k, v in by.items()}
    assert len(by["bulk"][0]["expected"]) == 12 and by["verify"][0]["shell"]
    with tempfile.TemporaryDirectory() as td:
        tpl = build_template(files, Path(td) / "tpl")

        def fresh(t, name):
            r = Path(td) / name
            if r.exists():
                shutil.rmtree(r)
            shutil.copytree(tpl, r, symlinks=True)
            apply_setup(r, t)
            return r

        for t in tasks:
            r = fresh(t, "j")
            assert judge(r, t, files)[0] == (t["kind"] == "verify"), "pristine repo: only the verify job expects no change: " + t["id"]
            if t["kind"] == "config":
                (rel, text), = t["oracle"].items()
                (r / rel).write_text(text, encoding="utf-8")
                assert judge(r, t, files)[0], t["id"]
                (r / rel).write_text(text.replace("#", "").replace("//", ""), encoding="utf-8")
                assert not judge(r, t, files)[0], "dropped comments must fail " + t["id"]
            elif t["kind"] != "verify":
                for rel, text in t["expected"].items():
                    (r / rel).write_bytes(text.encode())
                assert judge(r, t, files)[0], t["id"]
        # the revert story end to end: all four edits applied, the check fails, nothing is left
        t = by["verify"][0]
        r = fresh(t, "v")
        mcp = Mcp(r, exe, "core", allow_verify=True)
        edits = [{"file": rel, "ops": [{"old": m.group(1), "new": m.group(2)}]} for rel, m in
                 ((rel, re.search(r"change the line `(.*?)` to `(.*?)`\n?$", line)) for line, rel in
                  ((l, re.match(r"- `(.*?)`", l).group(1)) for l in t["prompt"].split("\n") if l.startswith("- `")))]
        text, err = mcp.call("apply", {"edits": edits, "verify": ["sh check.sh"], "on_verify_fail": "revert"})
        assert not err or "revert" in text.lower() or "verify" in text.lower(), text
        assert judge(r, t, files)[0], "batchx on_verify_fail revert must leave the repo untouched: " + text[:300]
        mcp.close()
        # drift: the tail lands once, and edit + tail is the expected state
        t = by["drift"][0]
        (rel, tail), = [t["drift"]]
        r = fresh(t, "d")
        mcp = Mcp(r, exe, "edit")
        assert [x["function"]["name"] for x in mcp.tools] == ["apply"], mcp.tools
        mcp.close()


# ---------------------------------------------------------------- merge

def merge(dirs, out: Path):
    """Pool runs that used different seeds (so different tasks) into one table; task ids get an `s<seed>-` prefix."""
    runs = [json.loads((Path(d) / "results.json").read_text()) for d in dirs]
    rows = []
    for r in runs:
        rows += [{**x, "task": f"s{r['env']['seed']}-{x['task']}"} for x in r["rows"]]
    env = {**runs[0]["env"], "tasks": sum(r["env"]["tasks"] for r in runs), "seed": [r["env"]["seed"] for r in runs], "api_calls": sum(r["env"].get("api_calls", 0) for r in runs)}
    out.mkdir(parents=True, exist_ok=True)
    (out / "results.json").write_text(json.dumps({"env": env, "rows": rows}, indent=1) + "\n")
    (out / "RESULTS.md").write_text(markdown(env, rows))
    print(markdown(env, rows))


# ---------------------------------------------------------------- main

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo")
    ap.add_argument("--merge", nargs="+", metavar="DIR", help="combine the results.json of earlier runs (different seeds) into --out, no model calls")
    ap.add_argument("--batchx", default=shutil.which("batchx") or "batchx")
    ap.add_argument("--out", default=str(HERE / "agent"))
    ap.add_argument("--model", default="cx/gpt-6-luna")
    ap.add_argument("--per-kind", type=int, default=6)
    ap.add_argument("--samples", type=int, default=2)
    ap.add_argument("--seed", type=int, default=7)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--arms", default="batchx,native", help="comma list of " + ", ".join(ARMS_ALL) + ". batchx = the MCP tools at --surface; edit = own read/grep + batchx apply over MCP; "
                    "batchx-cli / patchloom-cli = own read/grep + a shell tool; patchloom-mcp = patchloom mcp-server, core surface")
    ap.add_argument("--patchloom", default=os.environ.get("PATCHLOOM"), help="path to a pinned patchloom binary (or PATCHLOOM); needed by the patchloom arms and the selftest of them")
    ap.add_argument("--surface", default="core", help="what `batchx mcp --surface` lists for the batchx arm: core, edit or full")
    ap.add_argument("--only", default="", help="comma list of task kinds to run, e.g. drift")
    ap.add_argument("--suite", default="basic", choices=["basic", "hard", "all"], help="basic: rename, line-edit, block, multi. hard: bulk, verify, config, drift")
    ap.add_argument("--quick", action="store_true")
    ap.add_argument("--traces", action="store_true", help="write out/traces/<trial>.json with the condensed conversation")
    ap.add_argument("--selftest", action="store_true")
    a = ap.parse_args()
    if a.merge:
        return merge(a.merge, Path(a.out))
    if not a.repo:
        sys.exit("--repo is required")
    exe = str(Path(a.batchx).resolve()) if "/" in a.batchx else a.batchx
    repo = Path(a.repo).resolve()
    files = load_files(repo)
    CFG["pl"] = str(Path(a.patchloom).resolve()) if a.patchloom else None
    if a.selftest:
        return selftest(files, exe)
    if not os.environ.get("ALEAM_API_KEY"):
        sys.exit("ALEAM_API_KEY is not set")
    per_kind, samples = (1, 1) if a.quick else (a.per_kind, a.samples)
    arms = [x for x in a.arms.split(",") if x]
    assert set(arms) <= set(ARMS_ALL), arms
    if any(x.startswith("patchloom") for x in arms) and not CFG["pl"]:
        sys.exit("the patchloom arms need --patchloom or PATCHLOOM")
    tasks = (make_tasks(files, per_kind, a.seed) if a.suite in ("basic", "all") else []) + (make_hard_tasks(files, per_kind, a.seed) if a.suite in ("hard", "all") else [])
    if a.only:
        tasks = [t for t in tasks if t["kind"] in a.only.split(",")]
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    model = Model(a.model)
    traces = out / "traces" if a.traces else None
    if traces:
        traces.mkdir(exist_ok=True)
    rules = rules_text(exe)
    commit = subprocess.run(["git", "rev-parse", "--short", "HEAD"], cwd=repo, capture_output=True, text=True).stdout.strip()
    version = subprocess.run([exe, "--version"], capture_output=True, text=True).stdout.strip()
    sha = lambda p: __import__("hashlib").sha256(Path(p).read_bytes()).hexdigest()[:16]
    plv = (subprocess.run([CFG["pl"], "--version"], capture_output=True, text=True).stdout.strip() + f" sha256 {sha(CFG['pl'])}") if CFG["pl"] else None
    version += f" sha256 {sha(exe) if '/' in exe else shutil.which(exe) and sha(shutil.which(exe))}"
    shimdir = Path(tempfile.mkdtemp(prefix="agent-eval-shims-"))
    make_shims(shimdir, exe if "/" in exe else shutil.which(exe), CFG["pl"])
    CFG["docs"] = cli_docs(exe, CFG["pl"])
    env = {"patchloom": plv, "cli_doc_bytes": {k: len(v) for k, v in CFG["docs"].items()}, "model": a.model, "date": time.strftime("%Y-%m-%d"), "batchx": version, "vite": commit, "tasks": len(tasks), "samples": samples, "seed": a.seed, "surface": a.surface, "arms": arms, "suite": a.suite, "max_turns": MAX_TURNS}
    jobs = [(arm, t, s) for t in tasks for s in range(samples) for arm in arms]
    print(f"{len(tasks)} tasks x {samples} samples x {len(arms)} arms = {len(jobs)} trials, model {a.model}", flush=True)
    rows, errors = [], []
    with tempfile.TemporaryDirectory(prefix="agent-eval-") as td:
        tpl = build_template(files, Path(td) / "template")
        work = Path(td) / "work"
        work.mkdir()
        t0 = time.time()
        with cf.ThreadPoolExecutor(a.workers) as ex:
            futs = {ex.submit(run_trial, arm, t, tpl, work, model, exe, rules, files, s, traces, a.surface): (arm, t["id"], s) for arm, t, s in jobs}
            for i, f in enumerate(cf.as_completed(futs), 1):
                try:
                    rows.append(f.result())
                except Exception as e:
                    errors.append({"trial": futs[f], "error": f"{type(e).__name__}: {e}"[:300]})
                if i % 6 == 0 or i == len(jobs):
                    print(f"  {i}/{len(jobs)} done, {int(time.time() - t0)}s", flush=True)
    rows.sort(key=lambda x: (x["task"], x["sample"], x["arm"]))
    env["api_calls"] = model.calls
    (out / "results.json").write_text(json.dumps({"env": env, "harness_errors": errors, "tasks": [{k: t[k] for k in ("id", "kind", "prompt")} for t in tasks], "rows": rows}, indent=1) + "\n")
    (out / "RESULTS.md").write_text(markdown(env, rows))
    print(markdown(env, rows))
    if errors:
        print(f"{len(errors)} harness errors (not counted as trials): {errors[:3]}")


if __name__ == "__main__":
    main()
