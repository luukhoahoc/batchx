# Code map: batchx

<!-- Written by `seamdeck init`. Edit module purposes and `ignore` in base.json, then run it again. -->

33 source files and 1 test files, 19k lines (rust 74%, python 25%). 1 modules, 26 docs, 0 Insight topics.

Agents: `seamdeck map` prints this in a few hundred tokens; `seamdeck map --module <path>` lists one module.

## Modules

| Module | Purpose | Language | Files | Lines | Start reading at | Uses |
|---|---|---|---:|---:|---|---|
| [batchx](../../) | Transactional probe/edit engine for coding agents (JSON on stdin) | rust | 34 | 19k | [`main.rs`](../../src/main.rs) |  |

## Where things are

- **Source**: `bench/`, `scripts/`, `src/`
- **Tests**: `tests/`
- **Docs**: `README.md`, `TRIAL.md`, `bench/`, `docs/`
- **Insight topics**: `docs/insights/`

Biggest folders of each module (source and test files):

```text
batchx/
  src/                                     21
  bench/                                   9
  scripts/                                 2
  tests/                                   1
```

## Docs

### READMEs

- [{"status":"verify_failed","files_written":0,"replacements":2,"reverted":2,"verify":{"cmd":"grep -q 8080 server.ts","ex…](../../README.md) `README.md`
- [batchx benchmarks](../../bench/README.md) `bench/README.md`

### Plans

- [feat: shared edits on explicit targets](../../docs/plans/2026-12-13-001-feat-shared-edits-plan.md) `docs/plans/2026-12-13-001-feat-shared-edits-plan.md`
- [feat: grouped exact replacements](../../docs/plans/2026-12-13-002-feat-grouped-replacements-plan.md) `docs/plans/2026-12-13-002-feat-grouped-replacements-plan.md`
- [Batchx: what should be batched, and what must stay ordered?](../../docs/plans/research/261213-1246-agent-batching.md) `docs/plans/research/261213-1246-agent-batching.md`

### Guides

- [batchx reference](../../docs/reference.md) `docs/reference.md`

### Other

- [batchx trial log](../../TRIAL.md) `TRIAL.md`
- [batchx benchmark results](../../bench/RESULTS.md) `bench/RESULTS.md`
- [agent-rules.md](../../src/agent-rules.md) `src/agent-rules.md`
- [Agentic edit eval](../../bench/agent/RESULTS.md) `bench/agent/RESULTS.md`
- [Agentic edit eval](../../bench/agent/cli-drift-seed23/RESULTS.md) `bench/agent/cli-drift-seed23/RESULTS.md`
- [Agentic edit eval](../../bench/agent/cli-hard-seed21/RESULTS.md) `bench/agent/cli-hard-seed21/RESULTS.md`
- [Agentic edit eval](../../bench/agent/cli-hard-seed22/RESULTS.md) `bench/agent/cli-hard-seed22/RESULTS.md`
- [Agentic edit eval](../../bench/agent/cli-lean-drift-seed23/RESULTS.md) `bench/agent/cli-lean-drift-seed23/RESULTS.md`
- [Agentic edit eval](../../bench/agent/cli-lean-hard-seed21/RESULTS.md) `bench/agent/cli-lean-hard-seed21/RESULTS.md`
- [Agentic edit eval](../../bench/agent/cli-lean-hard-seed22/RESULTS.md) `bench/agent/cli-lean-hard-seed22/RESULTS.md`
- [Agentic edit eval](../../bench/agent/cli-root-drift-seed23/RESULTS.md) `bench/agent/cli-root-drift-seed23/RESULTS.md`
- [Agentic edit eval](../../bench/agent/cli-root-hard-seed21/RESULTS.md) `bench/agent/cli-root-hard-seed21/RESULTS.md`
- [Agentic edit eval](../../bench/agent/cli-root-hard-seed22/RESULTS.md) `bench/agent/cli-root-hard-seed22/RESULTS.md`
- [Agentic edit eval](../../bench/agent/core-basic/RESULTS.md) `bench/agent/core-basic/RESULTS.md`
- [Agentic edit eval](../../bench/agent/core-drift/RESULTS.md) `bench/agent/core-drift/RESULTS.md`
- [Agentic edit eval](../../bench/agent/core-hard-before-verify-rule/RESULTS.md) `bench/agent/core-hard-before-verify-rule/RESULTS.md`
- [Agentic edit eval](../../bench/agent/core-hard/RESULTS.md) `bench/agent/core-hard/RESULTS.md`
- [Agentic edit eval](../../bench/agent/rules-skip-probe-seed-13/RESULTS.md) `bench/agent/rules-skip-probe-seed-13/RESULTS.md`
- [Agentic edit eval](../../bench/agent/seed-11/RESULTS.md) `bench/agent/seed-11/RESULTS.md`
- [Agentic edit eval](../../bench/agent/seed-13/RESULTS.md) `bench/agent/seed-13/RESULTS.md`
