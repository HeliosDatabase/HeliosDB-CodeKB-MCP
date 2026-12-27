# heliosdb-codekb-mcp — Roadmap

**Last updated:** 2026-12-27  
**Current release:** `v0.5.0` (embedded `heliosdb-nano 5.3.1`, MCP `2026-07-28`, CodeKB + Context Mode, 16 discrete tools + 4 MCP resources)

> Historical `2026-04-30` / `v0.2.x` (`Nano 3.x`) pilot items and engine regressions are archived in git history, [`ENGINE_FRS_FROM_CODEKB_2026-05-26.md`](./ENGINE_FRS_FROM_CODEKB_2026-05-26.md), and [`ENGINE_REGRESSION_BISECT_RESULT.md`](./ENGINE_REGRESSION_BISECT_RESULT.md).

---

## Shipped Milestones

| Release | Engine | Highlights |
|---|---|---|
| **`v0.2.x`** | `Nano 3.22` → `3.36.1` | Initial `co-located`/`global`/`hybrid` KB modes, heading-chunked `.md` ingest, bulk `MENTIONS` linker, loopback HTTP transport, `--background-quality`, Phase 1/2 distill cards, `.gitattributes` + `@generated` skip, resume-on-interrupt checkpoints, compact `helios(action, args)` mega-tool. |
| **`v0.3.0`** | `Nano 5.0.0` | Upgraded off pre-4.x Nano; **2.84× faster** `Lite` cold ingest (`123.3 s` → `43.3 s`), **4.4×–9.6× faster** HTTP startup, **48%–55% lower** idle RSS, unstubbed persistent PQ-HNSW `semantic_filter`, incremental `--only-paths` / `--git-changed` ingest, concurrent read-only `status`. See [`NANO_V5_UPGRADE_BENCHMARK_REPORT.md`](./NANO_V5_UPGRADE_BENCHMARK_REPORT.md). |
| **`v0.4.0`** | `Nano 5.3.1` | **Prose & mixed-corpus parity** (`helios_ask` v2 hybrid BM25 + dense `DocChunk` RRF, `max_chunks_per_doc` diversity, hard 24 KiB card cap); **inherited YAML frontmatter** (`doc_meta` on every chunk + bounded `content_mode`/`line_range`); **breadcrumb chunking** + operational `Artifact` / `DOC_LINKS_TO` edges + 1-call fan-out; **unified PageRank KB `atlas`** + idempotent `emit-agents-md`; **stale-doc `doc_drift`** CLI/MCP gate; **hygiene & portability** (`require_git(false)`, `.heliosignore`, `>64 KiB` data-blob skip, pinned XDG FastEmbed cache, `--embed-model multilingual-e5-small`, `doctor --hygiene`, `manylinux_2_28` binary); **native `.sh`/`.bash`/`.zsh` AST**; **zero-copy Git worktree CoW branches** (`--branch auto --git-changed`, branch-scoped MCP queries, cross-branch `diff_ast`/`git_summary`). |
| **`v0.4.1`** | `Nano 5.3.1` | **MCP `2026-07-28` & Glama Grade A surface**: 10 discrete `verb_noun` tools by default with JSON Schema 2020-12 `inputSchema`/`outputSchema`, `server/discover`, header validation (`-32020`), `GET`/`DELETE /mcp` `405` enforcement, surface-aware `initialize.instructions`, `content_mode` (`frontmatter` / `metadata_only`) parity fix, updated `emit-agents-md`, zero-script `@heliosdb/codekb-mcp` npm wrapper, `server.json`, `smithery.yaml`, [`BENCHMARK_V040_REPORT.md`](./BENCHMARK_V040_REPORT.md), and [`docs/guides/`](./docs/guides/). |
| **`v0.5.0`** | `Nano 5.3.1` | **CodeKB + Context Mode**: clean-room lossless chunking + concurrent per-project Context Store (zero RocksDB lock contention, flock + spool), workspace-confined `run_sandbox` & `batch_execute`, SSRF-safe `index_content`, BM25/JSON-row/ordered/timeline `search_context`, priority-decayed `<codekb_session_state>` compaction memory (`<= 2,048 B`), 16 discrete tools (plus `--profile codekb` for 10) & 4 MCP resources (`helios://atlas`, `helios://doc-drift`, `helios://session-state`, `helios://context-stats`), native Rust fail-open hooks for Claude Code/Codex/Gemini, surgical `setup`/`remove`/`context`/`doctor --json` UX, and `bench/v050_context_savings.py`. See [`docs/V0.5.0_REPORT.md`](./docs/V0.5.0_REPORT.md). |

---

## Next Horizons (`v0.5.1`+)

### Priority 1 — Retrieval precision & discrete surface ergonomics

| # | Item | Motivation |
|---|---|---|
| 1 | **Code-vs-Markdown ranking boost when `mode="edit"` / code queries** | In monorepo live benchmarks (`Full`), markdown section headings occasionally outranked `.rs` symbol definitions in `semantic_filter` and `ask(mode="edit")`. Adding a default code-symbol boost (or `exclude_markdown` option) prevents models from stopping on doc headings instead of signatures. |
| 2 | **Per-query token-cap tuning & adaptive excerpt defaults** | Evaluate `--max-tool-result-bytes 3072` as a smarter default or preset for local `30B`-class models without clipping workspace TOML arrays. |
| 3 | **Additional hook adapters (Copilot CLI, OpenCode, Cursor, Qwen)** | Extend `src/hooks.rs` and `src/setup.rs` beyond Claude Code, Codex, and Gemini once host hook schemas stabilize. |

### Priority 2 — Language coverage, indexing & CI depth

| # | Item | Motivation |
|---|---|---|
| 4 | **Expanded tree-sitter grammars** | Add `.java`, `.cpp`, `.c`, `.proto`, `.graphql`, and `.hcl`/Terraform AST indexing as engine grammars land in `heliosdb-nano`. |
| 5 | **Incremental vector deletion & SST compaction helper** | Expose an explicit `compact` subcommand or post-ingest compaction trigger to reclaim uncompacted SST space on active CoW worktree branches. |
| 6 | **Automated PR drift annotations & GitHub Action wrapper** | Ship a reusable GitHub Action / SARIF output format (`drift --format sarif`) for inline pull-request stale-runbook comments. |
| 7 | **Additional comms/ticket ingestion adapters** | Surface optional `ingest_issues` / `ingest_qa` / `ingest_email` adapters once demand warrants. |

### Priority 3 — Ecosystem & developer experience

| # | Item | Motivation |
|---|---|---|
| 8 | **Bundled optional Docling compose stack** | Keep the default binary pure-Rust, with an optional compose template for teams needing scanned-PDF OCR, multi-column tables, or audio transcription. |
| 9 | **IDE integrations (VS Code / JetBrains)** | Surface KB atlas, drift badges, and branch-aware jump-to-definition inside editors alongside MCP clients. |
| 10 | **Cross-platform prebuilt ONNX parity** | Track upstream `ort-sys` for `macos-x86_64` and newer `manylinux` / glibc builds so more platforms ship with `code-embed` enabled by default. |
