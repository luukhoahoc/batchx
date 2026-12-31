<p align="center">
  <img src="assets/logo/batchx-logo.svg" alt="batchx logo" width="128">
</p>

<h1 align="center">batchx</h1>

<p align="center">
  <b>Twelve files. One call. All or nothing.</b><br>
  A coding agent edits many files in one request. Every edit is checked before the first byte is written.<br>
  <sub>CLI and MCP server, one Rust binary, no API key.</sub>
</p>

<p align="center">
  <a href="https://github.com/LuuKhoaHoc/batchx/actions/workflows/ci.yml"><img src="https://github.com/LuuKhoaHoc/batchx/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://crates.io/crates/batchx"><img src="https://img.shields.io/crates/v/batchx" alt="crates.io"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT license"></a>
</p>

<p align="center">English · <a href="README.vi.md">Tiếng Việt</a></p>

<p align="center">
  <a href="https://cdn.jsdelivr.net/gh/LuuKhoaHoc/batchx@a884af144a300dc8d1b129b314cb4e1a0ccb8645/assets/demo/batchx-en.mp4"><img src="assets/demo/batchx-en.webp" alt="batchx edits 12 files in one request: 2 model turns instead of 13; one anchor off and no file is written" width="960"></a>
  <br>
  <sub><a href="https://cdn.jsdelivr.net/gh/LuuKhoaHoc/batchx@a884af144a300dc8d1b129b314cb4e1a0ccb8645/assets/demo/batchx-en.mp4">Watch the 44-second film with sound</a> · music: "Tech Live" by Kevin MacLeod (incompetech.com), <a href="https://creativecommons.org/licenses/by/4.0/">CC BY 4.0</a>, slowed from 124 to 120 BPM and mixed with effects</sub>
</p>

The numbers in the film come from a separate run on 31 Dec 2026 (batchx 0.5.5, `cx/gpt-6-luna`, 24 runs per arm, `bench/agent_eval.py --suite hard --only bulk --arms edit,native`): 2 turns and 4.7k tokens with 22/24 correct, against 13.1 turns and 20.9k tokens with 24/24 correct using native file tools. The text below quotes the earlier published run.

Your agent is renaming something in twelve files. Edit eight hits a line that has changed since the agent read it, and now half the repo has the new name. Coding agents usually work this way: one file per tool call, one model turn per edit, and a cleanup job when something fails. batchx makes the whole change one transaction.

- **One call, many files.** Twelve one-line edits in twelve files took 2 model turns and 3.6k tokens with `apply` as the agent's edit tool, against 13 turns and 20.2k with native `str_replace` (with `probe` as well: 3.1 turns, 8.5k). One model, one repo, over MCP: [measured](bench/README.md#agentic-loop-after---surface-core).
- **All or nothing.** Every anchor is checked before the first byte is written. A stale, ambiguous or overlapping target aborts the whole batch and names the line it probably meant.
- **Your checker has the last word.** Run `prettier`, `tsc` or your tests on exactly the touched files in the same call. If they fail, `on_verify_fail: "revert"` puts the files back (the default over MCP).

[See it work](#see-it-work) · [Install](#install) · [Connect your agent](#connect-your-agent) · [Benchmarks and trade-offs](#benchmarks) · [Reference](docs/reference.md)

## See it work

Two files, one port number. The agent sends a single request; here it has a typo in one anchor:

```bash
mkdir demo && cd demo
printf 'port=80\n' > config.txt
printf 'export const port = 80;\n' > server.ts

batchx apply <<'EOF'
{"edits":[
  {"file":"config.txt","ops":[{"old":"port=80","new":"port=443"}]},
  {"file":"server.ts","ops":[{"old":"export const prot = 80;","new":"export const port = 443;"}]}]}
EOF
```

Nothing is written, not even the correct `config.txt` edit, and the answer points at the line (exit code `2`, output formatted):

```json
{
  "status": "aborted",
  "files_written": 0,
  "errors": [{
    "file": "server.ts", "op": 0, "kind": "count_mismatch", "expected": 1, "actual": 0,
    "missing_line": "export const prot = 80;",
    "nearest": { "line": 1, "text": "export const port = 80;", "ratio": 0.96 },
    "hint": "anchor line not found: see `nearest` (line numbers follow earlier ops in this file)"
  }]
}
```

Fix the typo and add a checker that fails. The edits are written, the check runs, and the files go back (exit code `3`):

```bash
batchx apply <<'EOF'
{"on_verify_fail":"revert","edits":[
  {"file":"config.txt","ops":[{"old":"port=80","new":"port=443"}]},
  {"file":"server.ts","ops":[{"old":"port = 80;","new":"port = 443;"}]}],
 "verify":["grep -q 8080 server.ts"]}
EOF
# {"status":"verify_failed","files_written":0,"replacements":2,"reverted":2,"verify":[{"cmd":"grep -q 8080 server.ts","exit":1}]}
```

With a checker that passes (`grep -q 443 server.ts`), the same request ends in one short line, and `after_tags` lets the agent edit again without re-reading the files:

```json
{"status":"applied","files_written":2,"replacements":2,"verify":[{"exit":0}],"after_tags":{"config.txt":"fb83e6241b3d19dc","server.ts":"9fb21d2265e0a7e8"}}
```

Add `"dry_run": true` to any request to see the unified diff first.

## What you get

- **Probe.** Git status, directory listings, line windows, scoped searches, definition-only outlines and the working-tree diff in one capped call, so the agent answers a whole question set without a turn per read.
- **Apply.** Literal anchors, line ranges (`from`/`to`/`lines`), bounded regex, hashline edits, compact `each` and `replace` forms, and create, delete or rename in the same batch.
- **Cheap retries.** A failed `apply` returns `retry` and an `at` pointer per error; `{resume, patch}` fixes one count or one command without resending the payload. `count: "all"` and `word: true` rename without counting, `partial: true` writes the files that check out, and near-miss request shapes are read and reported instead of rejected. `batchx stats` shows first-try success and the payload re-sent after failures, from a metadata-only call log.
- **Config files.** JSON Pointer `set` and `delete` for JSON, JSONC, TOML and YAML change only that key's bytes: formatting, key order and untouched comments stay.
- **Guards.** Paths outside the root, `.git/`, secret files (`.env`, private keys, agent configs), binaries and hard-linked files are refused. Writers lock per inode: without locks, 40 of 40 concurrent trials lost an update; with batchx's locks, 0 of 40 did, and the second writer gets a conflict to retry.
- **Undo.** Opt-in `journal: true` returns a `tx_id`; `batchx undo` reverses it only if nothing changed since.
- **Small for models.** The default MCP surface lists three tools in about 3.5 KB of schema. `--surface edit` lists `apply` alone in about 1.5 KB.

<!-- why:start -->
## Why batchx?

Choose batchx for exact edits across many files: it packs the request, checks the whole batch before writing, and points you at the likely line when an anchor has drifted.

| What you need | Batchx | Compared with |
| --- | --- | --- |
| [Edit 100 Vite files in shared directories](bench/README.md#grouped-replacements) | **31.8% to 33.6% fewer request tokens** and **30.6% to 38.7% less median CLI time** | Best of Patchloom `tx` and `strict` for each metric |
| [Reject stale, ambiguous, duplicate or overlapping targets](bench/README.md#grouped-replacements) | **4/4 rejected before writing** | 2/4 Patchloom `strict`; 2/4 warm Python template; 0/4 Patchloom `tx` |
| [Recover from a typo on the second line of an anchor](bench/README.md#repair-hints-on-a-drifted-anchor) | Original line ranked first in **149/150** trials | 5/150 Patchloom |

Compared with patchloom 0.37.11. Warm Python was faster on the flat 100-file edit; use Patchloom for AST edits or more file formats.

<!-- why:end -->

## Install

```sh
cargo install batchx            # Rust 1.88+
```

Or a checksummed prebuilt binary, no Rust needed. Linux and macOS (x86_64 and aarch64):

```sh
curl -fsSLO https://raw.githubusercontent.com/LuuKhoaHoc/batchx/main/install.sh
sh install.sh                   # optional argument: vX.Y.Z; BATCHX_BIN_DIR overrides ~/.local/bin
```

The script checks the archive's SHA-256 and the binary's version before installing. Windows (x86_64) has a `tar.gz` archive on each [release](https://github.com/LuuKhoaHoc/batchx/releases); put `batchx.exe` on your `PATH`. Editing targets a local NTFS workspace on recent Windows, and `verify` needs `sh` (for example from Git for Windows). If your agent can't find the binary, add its directory to `PATH` or use the full path.

## Connect your agent

One command wires an agent: the MCP entry and the editing rules, in the project's files or, with `--global`, in the user-level ones.

```sh
batchx init --claude --codex --cursor --opencode --omp --zed --antigravity   # any subset; --dry-run shows the plan
```

Any other MCP client gets the same server with this entry:

```json
{
  "mcpServers": {
    "batchx": {"command": "batchx", "args": ["mcp"]}
  }
}
```

One global entry serves every project: the workspace comes from the roots the client shares, else from the directory it started the server in. `init` is safe to re-run, keeps comments and your own settings, and aborts before writing anything if a file cannot be parsed. Roots, `--surface`, `--allow-root` (needed for Antigravity) and `--no-verify` are in the [MCP reference](docs/reference.md#mcp-server-and-agent-wiring). Keep your client's approval prompts for writes switched on. Prefer the MCP server to the CLI when your client supports it: in the agent-loop bench the same edits cost about 1.2x the tokens through the CLI ([measured](bench/README.md#agentic-loop-cli-vs-mcp-and-patchloom)).

<!-- bench:start -->
## Benchmarks

Real execution on vite @ 814120f (2231 tracked files). Competitor: patchloom 0.37.11. Separate fixtures and builds, not a single speed score. Times are local medians; request and output tokens use `o200k_base`. No LLM time or cost is included.

| Workload | Measured result |
| --- | --- |
| [Shared suffixes and inserted lines](bench/README.md#shared-edits-each-against-patchloom-tx) | `each` with `below` used 32.4% to 48.2% fewer request tokens and took 32.7% to 43.4% less median wall time on the suffix and line-insertion fixtures. Baseline: the best of Patchloom `tx` and `strict` per metric. |
| [Flat 100-file apply](bench/README.md#where-batchx-is-not-better-measured) | 44.2 ms batchx vs 27.3 ms warm Python. Patchloom `tx` took 66.1 ms and `strict` 65.6 ms. Flat request size: 7,111 vs 7,051 tokens for `tx`. |
| [Capped repo probe](bench/README.md#probe-git-status-ls-3-line-windows-3-searches-on-vite) | 25.9 ms and 3,766 output tokens vs 66.8 ms and 3,747 for the cold capped Python script. One batch request for 8 modelled tool calls, not necessarily that many model turns. |
| [Failed checker](bench/README.md#rollback-after-a-failed-verify-on_verify_fail) | Batchx `keep` left 3 files changed; `revert` left 0 in 1 call. Patchloom `tx` plus `undo --apply` left 0 in 2 calls. |
| [One-key JSON edits](bench/README.md#json-edits-by-key) | 287/287 correct, 1,343 diff lines (batchx); 287/287 correct, 1,518 diff lines (Python); 285/287 correct, 1,516 diff lines (Patchloom `doc.set`). |
| [Agentic loop with a model](bench/README.md#agentic-loop-with-a-model) | `cx/gpt-6-luna` finding and editing real vite code, batchx over MCP vs `read_file` + `grep` + `str_replace`. All five tools listed: 92/96 each, 4.93 vs 3.94 turns, 17.8k vs 3.6k tokens. [`--surface core`](bench/README.md#agentic-loop-after---surface-core) (new default): 90/96 vs 93/96, 3.65 vs 4.08 turns, 5.5k vs 3.6k tokens. Twelve edits in one `apply`: 2 turns and 3.6k tokens vs 13 turns and 20.2k. |

**Trade-offs.** Warm Python wins on apply latency in these fixtures. The grouped token win depends on path reuse. Patchloom also supports AST-aware edits. [Model-in-the-loop results](bench/README.md#model-in-the-loop) do not establish an accuracy lead, and in the agentic loop batchx still costs more tokens than native read, grep and `str_replace` on single edits (x1.65 per pair at `--surface core`) and fewer turns and tokens only when one `apply` replaces many calls (12 edits: 13 turns to 2).

**Concurrent writers:** silent lost updates in 40/40 baseline trials and 0/40 trials with inode locks (default and durable combined), re-run on 0.4.0 with the same result. The locks refuse the second writer rather than merge: all 40 concurrent trials report a conflict to retry. [Reproducer and results by mode](bench/README.md#concurrent-writers).

[Method, controls and full tables](bench/README.md) · [Grouped raw data](bench/grouped/) · [Fix-forward loop and outline](bench/README.md#fix-forward-loop-and-outline-no-model) · [Community research](docs/plans/research/261213-1246-agent-batching.md)

<!-- bench:end -->

## When batchx is the wrong tool

- **A single edit.** A native read plus `str_replace` is cheaper: batchx cost about 1.65x the tokens per read-and-edit pair at `--surface core`. It pays off when one `apply` replaces many calls.
- **AST refactors.** batchx matches text, not syntax trees. Use a refactoring engine for renames across symbols.
- **Raw latency on flat edits.** A warm Python script was faster on the 100-file flat edit (27.3 ms vs 44.2 ms). batchx's edge there is the checking, the hints and the rollback.

## Documentation

- [Reference](docs/reference.md): request forms, MCP surfaces and roots, `apply` semantics, `probe` options, exit codes, limits.
- [Benchmarks](bench/README.md): method, controls and full tables.
- `batchx schema apply|probe` prints the machine-readable request contract; `batchx example apply|probe` prints templates.
- [TRIAL.md](TRIAL.md): the friction log that drives what gets built next.

## Develop

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

## Links

- Source and releases: <https://github.com/LuuKhoaHoc/batchx>
- MCP Registry name: `mcp-name: io.github.luukhoahoc/batchx`

## License

MIT
