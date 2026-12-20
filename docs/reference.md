# batchx reference

Full request and behaviour reference. The [README](../README.md) has the overview, install and benchmarks.

[Quick start](#quick-start) · [MCP server and agent wiring](#mcp-server-and-agent-wiring) · [Usage](#usage) · [Exit codes](#exit-codes) · [apply semantics](#apply-semantics) · [probe defaults](#probe-defaults) · [Limits](#limits)

## Quick start

Run this in a shell. It creates a disposable file, previews the edit, then applies it:

```bash
demo=$(mktemp -d)
printf 'port=80\n' > "$demo/config.txt"
(cd "$demo" && batchx apply <<'EOF'
{"dry_run":true,"edits":[{"file":"config.txt","ops":[{"old":"port=80","new":"port=443"}]}]}
EOF
)
(cd "$demo" && batchx apply <<'EOF'
{"edits":[{"file":"config.txt","ops":[{"old":"port=80","new":"port=443"}]}]}
EOF
)
```

The dry run leaves `port=80` on disk and shows the proposed diff. The second call writes `port=443`.
Re-run the second call and it exits `2` with `files_written: 0` because the old value is gone.

For an agent, start with `batchx schema apply` / `batchx schema probe` for the machine-readable
contract, or `batchx example apply` / `batchx example probe` for templates. `diff-safe A B` is a
separate command for comparing two files with secret-looking values redacted.

## MCP server and agent wiring

```json
{
  "mcpServers": {
    "batchx": {"command": "batchx", "args": ["mcp"]}
  }
}
```

One global entry serves every project. The workspace is the roots the client shares through MCP
`roots/list` (clients that advertise the `roots` capability), else the directory the client
started the server in; a home directory or `/` is refused. With several roots, or to work in a
subdirectory, pass `root` in a tool call: it must be a shared root or a directory inside one.
`--root /absolute/path` pins one workspace instead (strict: the roots list is ignored, tool
arguments omit `root`, and a `root` argument is refused). A client that shares no roots and starts
the server in `$HOME` (Antigravity) gets `no workspace root`; list the parents you work under
with `--allow-root DIR` (repeatable): `"args": ["mcp", "--allow-root", "/home/me/Projects"]`.
Each call then passes `root` as a directory inside one of them.

The client re-sends every tool schema on every model turn, so `--surface` picks how much to list:

| `--surface` | tools | schema size |
| --- | --- | --- |
| `core` (default) | `probe`, `apply`, `undo`: literal, block, regex and JSON-pointer edits, no hashline ops | about 3.5 KB |
| `edit` | `apply` only, for agents that already read and search well; no `if_match`, so no delete or rename | about 1.5 KB |
| `full` | `probe`, `apply`, `diff_safe`, `undo`, `tx_list` with their complete schemas: hashline ops, `each`/`replace`, `git_diff`, `diff`, `verify_output` | about 9.9 KB |

Every field of a listed tool is still accepted when a call sends it; the surface only changes
what the model is shown, and `batchx schema apply|probe` prints the whole request. A tool a
surface does not list is refused. `apply` with `"journal": true` returns a `tx_id`; `undo`
(newest transaction by default, or `tx_id`; `dry_run` previews) and `tx_list` only see
transactions made under the workspace roots. `apply.verify` runs shell commands, as it does from
the CLI, and over MCP a failed check puts the call's writes back unless `on_verify_fail` is
`keep`. Start the server with `--no-verify` for a client you do not trust with a shell: the tool
then stops listing `verify` and refuses it (`--allow-verify` in older configs is still
accepted and does nothing). Keep the client's approvals for writes enabled.

`batchx init` prints the editing rules (Markdown) for an `AGENTS.md` or `SKILL.md` and writes
nothing. Add an agent flag to wire that agent in one command: the MCP entry and the rules, in
the project's files, or in the user-level files with `--global`.

```sh
batchx init --claude --codex --cursor --opencode --antigravity --omp --zed   # any subset; --dry-run shows the plan
```

| flag | MCP entry | rules |
| --- | --- | --- |
| `--claude` | `.mcp.json` | `CLAUDE.md` |
| `--codex` | `.codex/config.toml` | `AGENTS.md` |
| `--cursor` | `.cursor/mcp.json` | `.cursor/rules/batchx.mdc` |
| `--opencode` | `opencode.json` / `opencode.jsonc` | `AGENTS.md` |
| `--omp` | `.omp/mcp.json` (global: `~/.omp/agent/mcp.json`) | `AGENTS.md` |
| `--zed` | `.zed/settings.json` (global: the user `settings.json`), `apply` only | `AGENTS.md` |
| `--antigravity` | global only: `~/.gemini/antigravity-ide/mcp_config.json` and `~/.gemini/config/mcp_config.json`, with `--allow-root` | `AGENTS.md` (global: `~/.gemini/GEMINI.md`) |

`--antigravity --allow-root DIR` (repeatable) sets the workspace parents the entry allows; the
default is the home directory, and each call still names a directory inside one.

Safe to re-run: an entry that already matches is left alone, one you customised is kept
(`--force` replaces it), and the rules live between `<!-- batchx:start -->` and
`<!-- batchx:end -->`, so a re-run rewrites only that block. Comments, key order and other
settings in your files survive, symlinked files are written through, and a file that cannot be
parsed aborts the run before anything is written. `--absolute` writes this binary's full path as
the server command. With `--global`, Claude Code's rules go to `~/.claude/CLAUDE.md` but its server
entry lives in `~/.claude.json`, which batchx never edits (it prints the `claude mcp add` command);
Cursor's user rules are a Settings field, so only its `mcp.json` is written.

## Usage

On the CLI, `root` defaults to the current directory (0.5.4 and later); the examples below name it to show a workspace other than the one the command runs in.

Edit two files, then run the checker on exactly the touched files:

```bash
batchx apply <<'EOF'
{
  "root": "/path/to/repo",
  "edits": [
    { "file": "src/a.ts", "ops": [
      { "old": "const ready = Boolean(open && record);",
        "new": "const ready = Boolean(open && record && !loading);" },
      { "old": "import { a } from './a';", "after": "\nimport { b } from './b';" }
    ] },
    { "file": "src/b.ts", "ops": [ { "old": "export function useX(", "new": "export function useX(\n  // ...\n" } ] }
  ],
  "verify": ["npx prettier --check {touched}", "git diff --stat"]
}
EOF
```

From an agent, build the request in code (`json.dumps` in Python) rather than hand-escaping
multi-line anchors into JSON.

An op takes exactly one of `new` (replace the anchor), `after` or `before` (insert next to it;
the anchor stays byte-identical and is not written a second time). Or it is a range op that
names a long block by its first and last line instead of retyping it:

```json
{ "from": "export function old() {", "to": "\n}\n", "new": "export function old() {\n  return 1;\n}\n", "lines": 12 }
```

`from` must match exactly once; the range runs to a `to` after it, inclusive. Every `to` after
`from` is a candidate end, and `lines` (how many lines the block covers) picks the one that spans
that many lines, so a closer like `}` that also occurs earlier no longer ends the range early and a
count that fits none is refused (measured in `bench/`, F8). `lines` can be left out when `to`
occurs exactly once after `from`, whatever the length; a block longer than 40 lines is reported
in `notes` so an overrun is visible. When `to` repeats, `lines` picks the end; an ambiguous `to`
without `lines` is refused with the candidate end lines listed. A `lines` that is off by a few
(10%, at least 2) is accepted when exactly one candidate end is that close, and `notes` says how
many lines were replaced; anything further off is refused.

### JSON edits, new files and rollback

JSON Pointer edits and file creation can share one validated request:

```json
{ "file": "package.json", "ops": [
  { "set": "/scripts/lint", "value": "eslint ." },
  { "delete": "/scripts/old" },
  { "set": "/files/-", "value": "lib" } ] }
{ "file": "src/new.ts", "create": "export const x = 1;\n" }
```

- **JSON ops** (`set` + `value`, `delete`) address a member by JSON Pointer (RFC 6901, so keys that
  contain dots work: `/a.b`, and `~1` stands for `/`). Only that member's bytes change: the rest of
  the file keeps its formatting, key order and line endings, so the diff is one line where
  `json.load`/`json.dump` rewrites the file. Missing parents are created, `/-` appends to an
  array, `"value": null` is a value. Every edit is re-parsed and compared with the same edit on
  the parsed document before it is accepted. The same pointer syntax supports [JSONC, TOML and YAML](#limits).
- **`create`** writes a new file (parent directories included, mode 0644); it refuses a path that
  exists, escapes `root`, is a secret file or has NUL bytes.
- **`on_verify_fail: "revert"`** attempts to restore edited files and remove files and directories
  created by the batch when a verify command fails. A file that no longer holds what batchx wrote, because `prettier --write` or another agent
  changed it, is left alone and listed in `not_reverted`. The default `keep` leaves the edit for a
  fix-forward. A write that fails halfway is rolled back the same way.

A success is one short line:

```json
{"status":"applied","files_written":2,"replacements":3,"verify":[{"exit":0,"tail":"npx output..."}]}
```

When an anchor drifted, nothing is written and the error says where to look:

```json
{
  "status": "aborted",
  "files_written": 0,
  "errors": [
    {
      "file": "SKILL.md", "op": 0, "kind": "count_mismatch", "expected": 1, "actual": 0,
      "missing_line": "The unit of work is the **question set**, not teh file.",
      "nearest": { "line": 2, "text": "The unit of work is the **question set**, not the file. Before each call, list every fact.", "ratio": 0.74 },
      "hint": "anchor line not found: see `nearest` (line numbers follow earlier ops in this file)"
    }
  ]
}
```

### Compact edits: `each` and `replace`

For different replacements in one directory, use `replace` instead of `edits`:

```json
{"replace":[["src",[["a.ts","port = 80;","port = 443;"],["b.ts","debug = true","debug = false"]]]]}
```

Each group is `[directory, [[filename, old, new], ...]]`. Use `.` for the root or a relative directory such as `src/lib`. Filenames are single components. No absolute paths, `..`, backslashes or colons. Expanded rows are capped at 32 MiB in total. Rows run in order per file. Each `old` must match once. Duplicate targets abort the batch.

All literal forms reject overlapping matches (`aa` in `aaa`), even with an explicit count. On `overlapping_matches`, include more surrounding text to identify the intended occurrence.

Use `each` instead of `edits` when the same action applies to several known anchors:

```json
{
  "root": "/path/to/repo",
  "each": [
    { "after": " // checked", "at": [["src/a.ts", "const a = read();"], ["src/b.ts", "const b = read();"]] },
    { "below": "// Keep in sync.", "at": [["src/a.ts", "  const ready = true;"]] }
  ],
  "verify": ["git diff --stat"]
}
```

Each group takes one of `new`, `before`, `after`, or `below`. `below` inserts one line with the same indentation as its anchor; copy the whole line, without its newline. Targets must match once, in order per file. A repeated file/anchor pair (even under an alias such as `./src/a.ts`), a missing or ambiguous anchor, or a partial line with `below` aborts before any write. Use `edits` when you need JSON pointers, ranges, new files, or a match count other than one.

`edits`, `each`, and `replace` may appear together. Per-file operations run in that order,
regardless of JSON key order, and all are checked before any are committed. Each supplied array
must be nonempty. To guard a file also touched by a compact form, put `if_match` on its `edits`
entry with an operation; the tag covers the original file, before any operation runs.

### Hashlines, regex, and file lifecycle

- With `"hashlines": true` in `probe`, lines are printed as `N:hash|text`. Use
  `{"at_hash":"N:hash","new":"replacement"}` or an inclusive `from_hash` / `to_hash` pair
  with `new`. `{"at_hash":"N:hash","insert_after":"text"}` and `insert_before` add whole lines
  beside the named line without retyping it. Copy the file's `if_match`.
  A nonempty replacement keeps the final line terminator; an empty replacement removes the lines.
  All hashline ops of one file address the probed snapshot and run before the file's other ops,
  so list them in any order, top to bottom included. Two ops that touch the same lines (a range
  and an insertion inside it, two replacements of one line) abort with `hashline_overlap`; insertions
  at one point keep their request order. A wrong tag returns `hashline_mismatch` with what the
  named line holds now and, when the same content sits elsewhere, its line (`matches_at`) and
  the corrected tag.
- **No re-read between edits.** Every successful `apply` returns `after_tags`, the new `if_match`
  of each file it wrote (up to 8 files, a few dozen bytes), read back after `verify` so a
  formatter's rewrite is included. `"return_hashlines": true` adds `after_lines`: the changed
  hunks of each written file with two lines of context as `N:hash|text` rows (hunks split by
  `--`), capped at about 3 KB. A failed `verify` returns them too, so the fix after a red check
  needs no probe: copy `after_tags` into `if_match` and the tags from `after_lines` into the next
  hashline ops.
- `count` is a number or `"all"` (every occurrence, at least one). `max_matches` accepts
  `1..=max_matches` matches on a literal op too. `"word": true` matches a literal `old` as a whole
  word (`\b` on each end that is a word character, so `use` leaves `user` alone and `foo(` still
  anchors) and replaces every occurrence unless `count` says otherwise: the op for renaming an
  identifier without counting.
- A regex op uses `{"old":"foo[0-9]+","new":"bar","regex":true,"count":2}`. Supply exactly
  one positive bound: `count` for an exact match count or `max_matches` for `1..=max_matches`.
  Zero-width matches are refused; `new` is literal, even if it contains `$1`.
- In `edits`, `{"file":"old.ts","delete":true,"if_match":"…"}` removes a regular file.
  `{"file":"Old.tsx","rename":"New.tsx","if_match":"…"}` moves it without clobbering an
  existing destination. Put source content edits in the same rename entry; other files can
  update imports in the same batch. They can all be tested via `dry_run` first.
- Set `"journal": true` to receive a `tx_id`. `batchx undo <tx_id>` reverses that transaction
  only if every path still matches the recorded result (identity, bytes, and mode for existing
  files). Conflicts leave everything untouched. `batchx undo --last` takes the newest
  transaction, `--list` prints recent ones as JSON, `--dry-run` runs every check and lists the
  files it would restore without writing, and `--root DIR` limits `--last` and `--list` to
  transactions made under `DIR`. An undo writes new files, so an older transaction that touched
  the same file can no longer be undone afterwards. Journal entries contain original file content,
  opt-in only, compressed, under `$XDG_STATE_HOME/batchx/undo-private` (default
  `~/.local/state/batchx/undo-private`, or `%LOCALAPPDATA%` on Windows); 32 entries retained
  under normal use. Do not enable it for config files containing embedded secrets.

### Probe

Answer a whole question set in one call:

```bash
batchx probe <<'EOF'
{"root": "/path/to/repo", "git_status": true, "ls": ["src/utils"],
 "reads": [{"file": "src/hooks/useTimesheet.ts", "start": 120, "end": 160}],
 "searches": [{"pattern": "buildQueryParams(", "path": "src", "glob": "*.tsx", "context": 2, "limit": 20},
              {"pattern": "format(Money|Date)", "literal": false, "files_only": true}]}
EOF
```

A UTF-8 text read includes `if_match=<16 lowercase hex digits>` in its header. Copy the value as
`"if_match"` into the file's `edits` entry to require the same bytes at apply time. It hashes the
whole file (first 16 hex digits of SHA-256), even when the output only shows a few lines. If the
snapshot no longer matches, `stale_file` aborts the batch before writes. With a matching snapshot,
a wrong literal still returns `count_mismatch`. Secret and binary files do not receive a tag.

Two more ways to read less:

- `"outline": true` on a read prints only the definition lines (functions, types, classes,
  Markdown headings, TOML tables) with their line numbers, tagged like a read when `hashlines`
  is true. A 1,000-line file costs a few dozen rows, and a tag from the outline is accepted by
  a hashline op as it is. Matching is by language-specific regex, not a parser, so a miss costs a
  line-window read and never a wrong edit. Languages: rs ts tsx js jsx mjs cjs mts cts py go md
  mdx toml rb sh bash zsh java kt kts cs swift scala php; another file type says so and prints
  nothing.
- `"git_diff": true` (or `{"paths": [...], "staged": false, "context": 3, "max_lines": 200}`)
  appends the capped working-tree diff, so you can check your own change in the same call. Secret
  files are left out and untracked files are only counted.

Use `"files": [{"path":"src","glob":"**/*.tsx","limit":20}]` to list paths without reading their
contents. `batchx probe --format json` returns an object with `output`, `truncated`, and `max_total_bytes`.
The same output budget and secret-file guards apply.

Diff two configs without printing their secrets:

```bash
batchx diff-safe ~/.config/tool/config.toml ./config.example.toml
```

## Call log and `batchx stats`

Every `probe` and `apply` appends one JSON line to `<state>/batchx/calls.jsonl` (rotated at 4 MB, mode 0600): time, tool, caller (`mcp:<client name>`, or `cli`, `cli:<BATCHX_AGENT>`, `cli:claude-code`), duration, request and reply bytes, status, error kinds, and for `apply` whether the request was normalized or resumed and how long `verify` took. It holds no paths, file contents or request text. `BATCHX_TELEMETRY=0` turns it off. `batchx stats [--days N] [--json]` reports calls per caller and tool, outcome mix, the most common error kinds and the payload bytes re-sent after failed applies, which is where agent time goes.

## Exit codes

`0` ok · `1` bad request or write/IO error (inspect `files_written`, `rolled_back`, `not_reverted` on `write_failed`) · `2` validation aborted before writes · `3` verify failed (default: keep edits; with `revert`, inspect `reverted` and `not_reverted`) · `4` partial (`partial: true`: some files written, the rest in `skipped`)

## apply semantics

- Ops run in order per file; several entries for the same file merge into one buffer.
- `count` (default 1) must equal the exact number of matches, or be `"all"`.
- **Lenient request shapes.** A few near misses have one obvious meaning and are read instead of rejected, and the reply lists what was changed in `notes`: `verify` as a string, `path`/`file_path` for `file`, op fields (`old`, `new`, `count`, ...) written on the edit itself, a top-level `file` plus `ops` without `edits`, a single `edits`/`ops` object, `old_string`/`new_string`, and numeric strings for `count`/`lines`. Anything else is still a loud error.
- **Retry without resending.** A call that aborts before any write, or fails `verify` and is fully reverted, returns `retry` (12 hex characters; the last 8 requests are kept under `<state>/batchx/retry`, 2 MB each). Each error carries `at`, the JSON Pointer of the failing op. `{"resume": "<retry>", "patch": [{"set": "/edits/0/ops/2/count", "value": 5}, {"delete": "/verify/0"}]}` re-runs the stored request with those changes; `/-` appends to an array, and any other top-level field in the new request replaces the stored one. A `verify_failed` with edits kept returns no `retry`, since resuming would apply them twice.
- **`partial: true`** writes the files whose edits all check out and lists the rest in `skipped` (status `partial`, exit 4). With nothing good to write it still aborts. Without it, one bad op aborts the batch as before.
- LF anchors on a pure-CRLF file are converted so the file keeps CRLF.
- Blocked: paths outside `root`, `.git/` internals, secret files (`.env*` except `.example/.sample/.template/.dist`, private keys, credentials, agent configs), binary and non-UTF-8 files.
- Unknown JSON fields are rejected, so a typo (`n` for `count`) fails loudly.
- An op needs `old` plus exactly one of `new`, `before`, `after`, or `from` + `to` + `new` (+ `lines`); the forms cannot be mixed. `after`/`before` and ranges work on CRLF files too. Range errors: `range_to_not_found`, `range_to_ambiguous` and `range_needs_lines` (no `lines` given), `range_lines_mismatch` (reports where each candidate span ends).
- JSON ops: `set`/`delete` take a JSON Pointer; errors are `json_parse_error` (with line and column), `json_bad_pointer`, `json_path_missing`, `json_path_blocked`, `json_duplicate_key` (the pointer hits a key that appears twice; use a text op) and `empty_or_noop`. New objects and arrays are written multi-line with the file's own indent; a new array of short scalars stays on one line. A JSON op and a text op can share one file's `ops`.
- `create`: `already_exists`, `create_with_ops`, `binary_content`, `duplicate_file`, `parent_not_a_directory`, `outside_root`, `blocked_secret_file`.
- `verify_output: "on_fail"` returns a verify command's output only when it failed (default `always`).
- `verify` runs with `sh` in `root`, `pipefail` on when the shell has it (dash before 0.5.12 does not), stderr merged, last 40 lines returned; a command is echoed only when it fails. `{touched}` contains the resulting files (shell-quoted, with `./` in front of a name that starts with `-`), not deleted paths or rename sources. Skipped on `dry_run`.
- A `verify` entry can also be an array `[program, args...]`. It runs without a shell, so there is no expansion, pipe or redirection, and a missing program is a failed check that reverts like any other. `{touched}` as its own item becomes one argument per written path (with `./` in front of a name that starts with `-`, as in the shell form). An empty array, `{touched}` as the program, or `{touched}` inside a longer item is rejected before anything is written. The argv form works from the CLI and over MCP, but `batchx schema apply` and the MCP `verify` item still declare strings only, so it is accepted without being advertised. That keeps the `edit` surface at its byte budget.
- `dry_run: true` returns the per-file listing and a unified diff (12 KB cap); `diff: true` adds the diff to a real apply. A plain success has neither.
- Files are written with temp files and per-file renames. `"durable": true` enables file sync and attempts to sync parent directories; it does not make multiple renames crash-atomic.
- The `nearest` hint compares whitespace-collapsed text, scores a fragment of a long line against its best window, prefers the candidate whose neighbouring lines match the anchor's, lists tied lines in `also_at`, and is omitted when the anchor line has under 10 non-space characters (a wrong guess costs more than none).

## probe defaults

200 chars per line, 16 KB total, 150 lines per read without `end`, 30 matches per search.
`pattern` is literal unless `"literal": false`; `glob` takes a string or a list; hidden files need
`"hidden": true`. Section headers (`== ...`) are never truncated.

## Limits

Overlapping `batchx apply` processes can receive `file_busy` or `changed_on_disk`; re-probe before
retrying. Locks are advisory and held per inode through verification and rollback. They coordinate
batchx writers, not external editors, and they do not make the batch crash-atomic. Multiply linked
files are refused (`hardlinked_file`) because replacing one path would silently split its aliases.
Run only trusted `verify` commands: they execute in a shell, outside the path guard, and their
side effects are not rolled back. A command that runs longer than 10 minutes is killed with
everything it started and counts as failed (`exit: null`, a note at the end of `tail`); set
`BATCHX_VERIFY_TIMEOUT_SECS` in batchx's environment to change the limit, `0` removes it. The same
happens when batchx receives SIGINT, SIGTERM or SIGHUP while a command runs. Redaction is heuristic; do not use it as a security boundary.

Structured `set` / `delete` ops use JSON Pointer in JSON, JSONC (`.jsonc`, `tsconfig*.json`,
`jsconfig*.json`, and any other `.json` that is not strict JSON but is valid JSONC, such as an
editor's `settings.json` with comments or trailing commas), TOML and single-document YAML. Untouched trivia is retained by each format's
editor. JSONC refuses splices that would swallow comments. TOML cannot represent `null`;
YAML does not traverse aliases or custom tags. Removal of a TOML/YAML entry can remove its
attached comments. Use a literal or hashline edit when you need explicit control of trivia.

Batchx is not an AST refactoring engine. See `bench/` for comparisons and `TRIAL.md` for friction notes.
