# batchx trial log

Started 2026-12-12. One line per real use that hit friction: date, command, what happened, what
would have helped. Review after a few weeks to decide what to build next (or to drop the tool).

## Usage limits

- `delete` / `rename` require a probe snapshot. Persistent undo is opt-in via `journal: true`.
- Regex replacement requires an explicit match bound and treats `new` as literal (no capture expansion).
- Undo is bound to the inode batchx wrote, so after `undo` an older transaction that touched the same file reports `undo_aborted` instead of walking back further.

## Log

- 2026-12-12 · apply · typo inside a long markdown line got "nothing is close" → fixed with windowed partial matching.
- 2026-12-12 · apply from execute_code · `batchx` not found: kernel PATH lacks `~/.cargo/bin` → symlinked into `~/.local/bin`.
- 2026-12-13 · apply (hashline) · agents list line edits top to bottom, and `hashline_order` rejected them → ops now resolve together on the probed snapshot in any order; overlaps abort (`hashline_overlap`), `insert_before`/`insert_after` added, mismatch hints name the moved line.
- 2026-12-13 · mcp · `--root` per repo blocked one global config, and `tx_id` had no MCP undo → roots from `roots/list` (cwd fallback), `undo` and `tx_list` tools; CLI `undo --last|--list|--dry-run`.
- 2026-12-13 · apply loop · after a write the agent probed again only to get the new `if_match` and tags → every success returns `after_tags`; `return_hashlines` adds the changed hunks as tagged rows, also after a failed `verify`.
- 2026-12-13 · probe · a 1,000-line file cost 150 raw lines to find one block → `outline` (definition lines with tags, regex per language) and `git_diff` (capped, secrets left out).
- 2026-12-13 · setup · wiring one agent meant hand-editing its MCP config and rules file → `init --claude|--codex|--cursor|--opencode [--global]`, idempotent, comment-preserving; `server.json` and `[package.metadata.binstall]` added, nothing published yet.
- 2026-12-15 · review of real sessions (Claude Code erp-admin, Antigravity) · only 4/19 (Claude) and 24/48 (Antigravity) `apply` calls landed first try; ~20% of the Claude session was the model re-emitting 3-9 KB payloads. Causes: a literal `count` the agent miscounted (13), regex with an unescaped `(` (6), `from/to` needing `lines` (14 of 24 Antigravity aborts), whole-payload resend after a reverted `verify`, and CLI field-name guesses (`ops` at top level, `path`, string `verify`) → `count:"all"`, `max_matches` and `word` for literals, `to` unique needs no `lines` (near-miss `lines` accepted with a note), lenient request shapes, `retry` + `resume`/`patch`, `partial`, `at` pointers, call log + `batchx stats`, rules text rewritten with one full example.
- 2026-12-23 · apply (create + verify) · a `verify` that executed the script the same call had just created failed with `bad interpreter: Text file busy` → ran the test after the apply returned; the lock handle was held open for writing through `verify` → fixed in 0.5.5: the lock moves to a read-only descriptor before publish.
