# Changelog

Format roughly follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/);
versions track [Semantic Versioning](https://semver.org/spec/v2.0.0.html) on the
plugin's CLI + MCP-tool contract, NOT on the embedded engine version.

## [0.5.0] — 2026-12-27

Clean-room Context Mode integration combined with CodeKB's existing HeliosDB-Nano
`5.3.1` code/docs graph, LSP, frontmatter, artifact fan-out, drift detection,
and zero-copy Git worktree CoW branch views.

### Added
- **Lossless chunking & concurrent per-project Context Store (`src/ctx_chunk.rs`, `src/ctx_store.rs`):** File-backed JSONL + atomic snapshot store under `${HELIOS_CONTEXT_DIR:-$XDG_DATA_HOME/heliosdb-codekb-mcp/context}/<sha256_16>/` keyed by Git common repo root so linked worktrees share context with zero RocksDB lock contention against `serve`. Includes `flock(2)` advisory locking with lock-free `pending/` spooling for hooks, Markdown heading/fence-aware chunking, pure-Rust HTML-to-readable-Markdown conversion, identifier-aware BM25 ranking with IDF/substring/trigram fallback (powered by `heliosdb_nano::search::Bm25Index`), JSON-array structured row search, ordered byte-offset read-back, chronological timeline mode, adaptive lost-bet tracking, and pure-Rust FIPS 180-4 SHA-256 (zero new Cargo dependencies).
- **Workspace-confined Sandbox, Batch Runner & SSRF-safe URL Fetcher (`src/sandbox.rs`):**
  - `run_sandbox`: executes `shell`, `python`, `javascript`, `typescript`, `ruby`, `perl`, `awk`, or `jq` in the canonical workspace with credential env-var stripping (`API_KEY`, `TOKEN`, `SECRET`, `PASSWORD`, cloud/LLM prefixes), `CODEKB_FILE`/`CTX_FILE` path confinement, process-group timeout termination, and automatic lossless indexing of outputs `> 16 KiB` into `<= 4 KiB` BM25 previews plus a `search_context` handle.
  - `batch_execute`: runs ordered shell commands under one shared deadline, indexes combined output losslessly, and answers multiple queries with cross-query deduplication.
  - `safe_fetch_url`: blocks loopback, private, link-local, unspecified, CGNAT, and multicast IPs across up to 5 redirect hops, with DNS-pinned `curl --resolve` for HTTPS.
- **Priority-decayed Compaction Memory (`src/session_memory.rs`):** Deterministic `<codekb_session_state>` renderer strictly `<= 2,048 B` that pins the latest prompt, drops resolved errors, deduplicates edits by path, scores candidates by priority × exponential turn decay × section diversity, converts oversized entries into `resume_session(seq: N)` pointers without mid-line cuts, and runs post-compaction `<codekb_recall>` (`<= 1,024 B`) on subsequent prompts.
- **6 New MCP `2026-07-28` Discrete Tools (16 default) & 4 MCP Resources:** Added `run_sandbox`, `batch_execute`, `index_content`, `search_context`, `resume_session`, and `get_context_stats` with strict JSON Schema 2020-12 `inputSchema`/`outputSchema` and Glama-hygiene annotations (bypassing `WRAPPER_CACHE` so live hook writes are always visible). Added `--profile codekb` to advertise only the original 10 static CodeKB tools. Added `resources/list` and `resources/read` serving `helios://atlas`, `helios://doc-drift`, `helios://session-state`, and `helios://context-stats`. Also exposed all 6 context actions through `--legacy-compact-tool` (`helios(action, args)`).
- **Native Rust Agent Lifecycle Hooks (`src/hooks.rs`):** Zero-RocksDB-lock, fail-open `heliosdb-codekb-mcp hook --agent <claude-code|codex|gemini>` supporting `SessionStart`, `UserPromptSubmit`/`BeforeAgent`, `PreToolUse`/`BeforeTool`, `PostToolUse`/`AfterTool`, `PostToolUseFailure`, `PreCompact`/`PreCompress`, and `Stop`. Steers large code/doc reads to CodeKB tools first, large data/log reads and `WebFetch` to sandbox/indexer, preserves host-native `updatedToolOutput` schemas, and tracks adaptive lost bets.
- **Multi-agent `setup`, `context` CLI & enhanced `doctor` (`src/setup.rs`, `src/main.rs`):** Added `setup` (`--agents`, `--source`, `--http-url`, `--no-hooks`, `--dry-run`, `--remove`, timestamped backup manifests, surgical JSON/TOML edits preserving existing user entries, live hook smoke check), `context {stats|search|resume|purge}`, and `doctor --json` reporting installed agent MCP/hook registration, Gemini `tools.enableHooks` checks, and live context-store telemetry.
- **Tests & Clean-room Benchmark:** Added `tests/v050_context_mode.rs`, extended `tests/tool_surface_profile.rs` (16 discrete tools, `codekb` profile, MCP resources), added deterministic 12-workload benchmark `bench/v050_context_savings.py`, and documented full results in [`docs/V0.5.0_REPORT.md`](./docs/V0.5.0_REPORT.md).

## [0.4.1] — 2026-12-23

### Added
- **MCP `2026-07-28` & Glama Grade A discrete 10-tool default surface:** Advertises 10 orthogonal `verb_noun` tools by default (`search_code_hybrid`, `search_graph_context`, `lookup_file_or_doc`, `get_symbol_definition`, `find_symbol_references`, `get_call_hierarchy`, `diff_ast`, `index_repository`, `refresh_git_changes`, `get_kb_status`) with strict JSON Schema 2020-12 `inputSchema`/`outputSchema`, MCP annotations, `server/discover`, `resultType`/`ttlMs`/`cacheScope`, `MCP-Protocol-Version`/`Mcp-Method`/`Mcp-Name` header validation (`-32020`), and `GET`/`DELETE /mcp` `405` (`Allow: POST`) enforcement. Pass `--legacy-compact-tool` (`--mega-tool`) to preserve the single `helios(action, args)` dispatcher.
- **Surface-aware MCP `instructions`:** Both `initialize` and `server/discover` now emit concise `instructions` tailored to the active tool surface (`discrete`, `--legacy-compact-tool`, or `--profile`), surfacing `content_mode`, `line_range`, `max_chunks_per_doc`, `REFERENCES_ARTIFACT`/`DOC_LINKS_TO`, CoW `branch` args, and CLI helpers (`emit-agents-md`, `drift`, `doctor --hygiene`).
- **Packaging, guides & benchmarks:** Zero-script `@heliosdb/codekb-mcp` npm wrapper + 5 platform packages, `server.json` (Official MCP Registry), `smithery.yaml`, 5 feature guides under [`docs/guides/`](./docs/guides/), [`BENCHMARK_V040_REPORT.md`](./BENCHMARK_V040_REPORT.md), and refreshed `README.md` / `ROADMAP.md` / plugin commands & skills.

### Fixed
- **`lookup_file_or_doc` `content_mode` parity:** Passing `content_mode: "frontmatter"` or `"metadata_only"` now sets `include_content: false` (normalizing `metadata_only` → `none`) so metadata checks never dump full file bodies; `search_graph_context` schema hints now list `Artifact`, `REFERENCES_ARTIFACT`, and `DOC_LINKS_TO`.
- **`emit-agents-md` atlas block:** Updated `render_agents_md_block` to list both the default 10 discrete tools and valid `helios(action="ask", args={"question":"..."})` syntax plus CLI maintenance commands.

## [0.4.0] — 2026-12-17

### Added
- **Engine Upgrade to `heliosdb-nano >=5.3.1, <6` (`5.3.1`) & Upstream Consolidation:** Dropped the temporary `ha-tier1` feature flag, direct `tokenizers` dependency workaround, pre-`ALTER TABLE body_vec` bootstrap hack on `main`, and manual `TRUNCATE _hdb_code_files CASCADE` workaround now that all fixes live in `HeliosDB-Nano v5.3.1`. Added native `tree-sitter-bash` AST symbol/call/source extraction for `.sh` / `.bash` / `.zsh` scripts alongside `Artifact` resolution.
- **Zero-Copy Git Worktree & CoW Branch Views:** Added `ingest --branch <NAME|auto> [--from-branch main] [--reset-branch] [--git-base <REF>] [--kb <PATH>]` with automatic linked `git worktree` detection (`--git-common-dir`), Git branch name sanitization, branch-scoped persistent PQ-HNSW vector indexes (`symbol_vec_index_id_for_branch`, `doc_chunk_vec_index_id_for_branch`) and BM25 caches, optional `branch` scoping across all plugin wrappers + Nano 5.3.1 `helios_lsp_*` / `helios_graphrag_search` tools, cross-branch `helios_ast_diff` / `helios_git_summary(branch_a, branch_b)`, and CLI `--branch` inspection on `status`, `doctor`, `emit-agents-md`, and `drift` (plus read-only `branch_list` / `branch_diff` on standard & mega-tool profiles).
- **Contextual Prose & Hybrid Ask Routing (`helios_ask` v2):** Routes natural-language and prose questions directly to RRF hybrid BM25 + dense vector search (`DOC_CHUNK_VEC_INDEX_ID = 0xC0DE_0002`) with `max_chunks_per_doc` diversity, separates Markdown headings from code symbol cards, tightens `likely_symbol_term`, and enforces a hard 24 KiB payload byte budget on `helios.answer_card.v1` responses.
- **Inherited YAML Frontmatter (`doc_meta`) & Bounded Lookup Modes:** Strips leading `--- ... ---` frontmatter from Markdown before chunking (`chunk:0` is never spent on raw metadata), persists fields into `_hdb_plugin_doc_meta`, attaches `doc_meta` to evidence items automatically, and adds `content_mode` (`none | frontmatter | excerpt | full`) and `line_range` (`[start, end]`) to `helios_doc_lookup` and `helios_file_lookup`.
- **Breadcrumb Contextual Chunking & Virtual Artifact Graph:** Fence-aware Markdown splitter prepends deterministic `[Doc Title | H1 | H2 | artifacts: ...]` headers and builds `Artifact` (`*.yml`, `*.bash`, `--flag`, `schema.table`, host/URL), `REFERENCES_ARTIFACT`, `DOC_LINKS_TO`, and cross-repo `RESOLVES_TO` edges for 1-call reverse fan-out (`artifact_fanout`).
- **KB Atlas & `emit-agents-md`:** Unified PageRank over `DocSection + DocChunk + Artifact + CodeSymbol` nodes exposed via `helios(action="atlas")` and `heliosdb-codekb-mcp emit-agents-md`.
- **Stale-Doc Drift Detection (`helios(action="doc_drift")` & `drift`):** Intersects `REFERENCES_ARTIFACT -> RESOLVES_TO`, `MENTIONS`, and `_hdb_plugin_file_provenance` timestamps to flag docs lagging scripts or code symbols.
- **Enterprise & Multilingual Hardening:** `--embed-model` presets (`bge-small-en-v1.5`, `bge-small-en-v1.5-q`, `multilingual-e5-small`, `paraphrase-multilingual-minilm-l12-v2`), deterministic `XDG_CACHE_HOME` model cache, non-Git `.gitignore` + `.heliosignore`, >64 KiB data-blob & lockfile skip (`--include-data-files`, `--max-data-file-bytes`), `--mode hybrid` multi-repo prune protection, `doctor --hygiene`, and portable `manylinux_2_28` (`glibc 2.28`) / `-static-libstdc++` Linux release builds.

## [0.3.0] — 2026-12-10

Engine upgrade from `heliosdb-nano 3.36.1` to `heliosdb-nano 5.0.0`, persistent
vector search (`wrappers-semantic`), targeted incremental ingest, and lock-free
concurrent inspection. See [NANO_V5_UPGRADE_BENCHMARK_REPORT.md](./NANO_V5_UPGRADE_BENCHMARK_REPORT.md)
for full head-to-head measurements (`v0.2.7` / `Nano 3.36.1` vs `v0.3.0` / `Nano 5.0.0`).

### Changed

- **Engine upgrade to `heliosdb-nano >=5.0.0, <6` (`5.0.0`).** Replaced the legacy
  pre-4.x engine pin, bumped the crate and `.claude-plugin/plugin.json` to `0.3.0`,
  and enabled `wrappers-semantic` (`heliosdb-nano/vector-persist`) in the default
  feature set alongside `native-binary-docs` and `code-embed`.
  - Release binary size drops **10.4%** (`75,291,016 B` / `72M` → `67,433,552 B` / `65M`).
  - On the 1,151-file `Lite` corpus, cold ingest speeds up **2.84×** (`123.27 s` →
    `43.33 s`), no-op re-ingest speeds up **2.67×** (`84.77 s` → `31.73 s`), HTTP
    cold start drops **4.4×–9.6×** (`2,017–4,370 ms` → `455 ms`), and idle `VmRSS`
    drops **48%–55%**.
- **Cross-file linking, retrieval fallbacks, and incoming caller context.** Refined
  linker edge generation (reducing `Lite` `_hdb_graph_edges` from `214,066` to
  `98,787`), added tokenized fallback so natural-language queries on `outline_first`,
  `ask_doc`, and `mega_ask` return populated answers instead of empty misses, and
  enriched `symbol_card` / `ask_symbol` with incoming call-graph edges
  (`CallDirection::Incoming`).

### Added

- **Persistent semantic filtering (`helios_semantic_filter`).** Replaced the
  stub with persistent PQ-HNSW vector search via `heliosdb-nano/vector-persist`
  (with lexical fallback when embeddings are absent), plus `--vector-compression
  auto|pq|none` on `init` and `ingest`.
- **Targeted incremental ingest (`--only-paths`, `--git-changed`).** `ingest`
  now accepts explicit repository-relative path filters and git-changed paths
  for fast single-file or diff-scoped refreshes.
- **Lock-free concurrent `status` (via `open_read_only`).** `status --source`
  can now report live KB counts and vector-index metadata concurrently while
  `serve --http` holds the write lock.
- **`POST /mcp` route and regression coverage.** Added `/mcp` alongside `POST /`
  on the HTTP gateway, updated tool-annotation fixtures (`tests/fixtures/tools_list_annotations.json`),
  and added `tests/nano_v5_regressions.rs`.
- **Official container images (`ghcr.io/heliosdatabase/heliosdb-codekb-mcp`) and expanded release matrix.**
  Added multi-stage `Dockerfile`, prebuilt-binary `Dockerfile.binary` (`debian:trixie-slim`),
  `docker/docker-entrypoint.sh`, `.dockerignore`, and CI automation publishing
  multi-arch (`linux/amd64`, `linux/arm64`) GHCR container images alongside
  `linux-x86_64`, `linux-aarch64`, `macos-aarch64`, and `macos-x86_64` (built
  without ONNX `code-embed`) GitHub Release binaries.

### Fixed

- **Nano 5.0.0 integration workarounds (`Cargo.toml`, `src/ingest.rs`).**
  Enabled pure-Rust `tokenizers/fancy-regex` for `fastembed >= 7.8` under
  `default-features = false`, enabled `ha-tier1` required by Nano 5.0.0's
  `simple_fast.rs`, pre-bootstrapped the `body_vec` column in autocommit DDL
  prior to transactional `drain_chunk`, and used autocommit `TRUNCATE _hdb_code_files CASCADE`
  under `force_reparse`.

## [0.2.6] — 2026-06-15

Ingest-performance patch for the pinned heliosdb-nano 3.36.1.

### Changed

- **Ingest: wrap `code_index` in bulk-load mode.** The code-graph phase now
  runs under `SET bulk_load_mode = true` + `SET fk_validation = deferred`
  (`RESET` after). This sidesteps the heliosdb-nano FK-validation regression
  (v3.28.0+, which includes the pinned 3.36.1) where per-row FK checks fall
  back to a linear scan that dominated ingest wall time (~93 min / 700 files).
  Measured ~14× faster code-graph phase on the pilot portfolio. Both SETs are
  best-effort (`.is_ok()`-guarded) and no-op on engines that don't recognise
  them, so the change is safe across the supported 3.x range. The KB is
  regenerable from source, so deferring FK validation to COMMIT is acceptable.

### Fixed

- **`tests/ingest_contract.rs` fast-tier `body_vec` check.** The assertion
  inferred "embeddings ran" from a `WHERE body_vec IS NOT NULL` count, but
  heliosdb-nano 3.36.1 evaluates that predicate as always-true when the column
  is absent (returning every row) instead of erroring. The test now probes the
  `body_vec` column directly (`SELECT body_vec …`, which authoritatively errors
  when the column is missing), so a fast-tier ingest passes as intended.

## [0.2.5] — 2026-06-05

Patch release to publish the HTTP-first adoption docs and installer
cleanup after `0.2.4`.

### Changed

- README now leads with the practical CodeKB MCP benefits, the observed
  portfolio benchmark range, and honest caveats for narrow lookups.
- `install/install.sh` installs the latest crates.io release by default
  and uses `HELIOS_CODEKB_VERSION` only for explicit pinned installs.
- Release/adoption benchmark assets are included for warm HTTP MCP
  portfolio testing.

## [0.2.4] — 2026-06-03

Adoption-focused release candidate for Claude Code and Codex users.

### Added

- `doctor --source <PATH> --mcp-url <URL>` to diagnose config, KB path,
  RocksDB/Nano lock holders, background quality phase, and live HTTP
  reachability/cache state.
- `config set-serve` to persist `[serve]` defaults without hand-editing
  TOML.
- `helios_file_lookup` / `helios_doc_lookup` wrappers plus mega-tool
  actions `file_lookup` / `doc_lookup` for exact path and doc questions.
  These hit the compact ingest tables before falling back to broader
  GraphRAG, reducing the direct-file regression seen in earlier benches.
- Loopback-bind safety for HTTP mode. Non-loopback binds require the
  explicit `HELIOS_ALLOW_NON_LOOPBACK_HTTP=1` override.

### Changed

- Lockfile refreshed to published `heliosdb-nano 3.36.1`.
- Install docs, plugin metadata, slash-command setup, and portfolio
  templates now prefer a shared loopback HTTP daemon over per-session
  stdio.
- `helios_ask` now routes likely file/doc path questions to exact lookup
  wrappers before symbol-card or graph search.

## [0.2.3] — 2026-05-29

Release-readiness and portfolio-scale install patch.

### Added

- Ready-to-merge install templates under `install/` for Claude Code and
  Codex MCP registration against a HeliosDB portfolio KB.
- `--skip-linker` and `--skip-code-graph` ingest flags for fast first-pass
  portfolio KB generation when full code-reference materialisation is too
  expensive.
- Reserved `--skip-cross-file-resolve` and `--skip-code-refs` flags for the
  next HeliosDB-Nano code-index API. They are accepted for CLI compatibility
  and print a warning when running against published Nano.
- Copy-paste announcement/social launch pack prepared in the Marketing repo
  under `Social-Media/*/HeliosDB-CodeKB-MCP/`.

### Changed

- Lockfile refreshed to published `heliosdb-nano 3.33.0`.
- Plugin manifest version bumped to `0.2.3`.
- Fixed macOS release builds by moving native document-ingestion optional
  dependencies out of the Linux-only dependency section.

## [0.2.1] — 2026-05-27

Documentation-only patch on top of 0.2.0. No code changes.

### Changed

- `README.md` rewritten to lead with **install instructions for Claude
  Code + OpenAI CODEX** (the two MCP-aware coding agents this plugin
  primarily targets), each with a concrete `.mcp.json` /
  `~/.codex/config.toml` snippet plus a one-shot copy/paste invocation.
- Removed the broken `curl … releases/download/v0.2.0/…` instruction.
  The v0.2.0 release was crates.io-only — no GitHub release artifact
  existed for that tag, so the documented URL returned HTTP 404.
  Pre-built Linux x86_64 binary still ships at the v0.1.0 GH release;
  documented as a fallback with the honest caveat that it's stale vs
  the published crate.
- Install section reordered: `cargo install heliosdb-codekb-mcp` is
  now the only first-class recommendation. Pre-built binary is
  demoted to "alternative" with the version-staleness warning.

## [0.2.0] — 2026-05-27

First substantive feature release after 0.1.0. Headline: **−37.2% model
tokens vs no-MCP on the `/home/gpc/HDB/Full` corpus** with
`qwen3-coder:30b` (15 questions, MCP won 8/15, biggest wins −76k / −69k /
−47k tokens on broad-architecture queries). Full report:
[`MCP_ECOSYSTEM_BENCHMARK_REPORT_2026-05-27.md`](./MCP_ECOSYSTEM_BENCHMARK_REPORT_2026-05-27.md).

### Added

- **Compact `helios(action, args)` mega-tool is now the default `serve`
  mode.** `tools/list` returns one entry (~720 bytes) instead of 12
  (~6 KB) — an **88% smaller catalogue payload** that propagates into
  every subsequent agent turn's prompt-cache window. `--no-mega-tool`
  reverts to the per-tool surface when a client needs explicit schemas.
- **`helios_ask` question router** — single entry point that picks
  the smallest useful wrapper (repo summary / outline / symbol card /
  doc drill) and returns a compact answer card. Agents call
  `helios(action="ask", args={question})` and get back the result;
  no manual tool selection.
- **`helios.answer_card.v1` response shape** — standardised summaries +
  evidence + omission metadata + per-call token-budget tracking, so the
  agent sees a uniform "what I asked, what the server returned, what it
  dropped" envelope across every wrapper.
- **Six plugin-side wrapper tools** (`helios_repo_summary`,
  `helios_outline_first`, `helios_doc_drill`, `helios_semantic_filter`,
  `helios_git_summary`, `helios_symbol_card`) that compose multiple
  engine library calls into one distilled response.
- **Phase-2 LLM distillation at ingest** (`--with-llm-distill`) —
  opt-in pass that POSTs each symbol to an OpenAI-compatible chat
  endpoint (e.g. Tailscale-reachable Ollama / `qwen3-coder:30b`) for a
  one-sentence purpose summary, stored in
  `_hdb_plugin_symbol_cards.llm_summary`. **Batched** at 8 symbols per
  call (`--llm-distill-batch-size`), **PageRank-ordered** so
  `--llm-distill-max-symbols N` distills the most-cited code first.
- **Bulk-write distill** — `build_symbol_cards` /
  `build_repomap_cards` now use the linker's tempfile +
  `execute_batch` + `SET bulk_load_mode = true` pattern (smoke
  corpus: 8 min → 0.3 s, ~1600× speedup over the per-row execute_params
  path).
- **Per-process LRU wrapper cache** (`--wrapper-cache-size N`,
  default 0 = off). Repeat queries within a serve session short-circuit
  past the engine via FNV-1a hash of canonical arg-JSON.
- **Tool-surface gateway** (`src/mcp_trim.rs`,
  `src/main.rs::stdio_loop_with_gateway` + custom axum HTTP router):
  - `--profile {minimal|standard|full}` filters `tools/list`.
  - `--strip-tool-descriptions <int|all|none>` shortens advertised
    descriptions.
- **`fields=` projection** on `helios_symbol_card` and
  `helios_repo_summary` — agents request a subset of fields per call
  (smoke: 90% smaller per-call payload when only 1–2 fields are
  needed).
- **`--max-tool-result-bytes N`** flag — caps every string in a
  `tools/call` result at N bytes (UTF-8 char-boundary safe).
- **Self-hosted Ollama bench runner** (`bench/ollama_run.py` +
  `bench/ollama_compare.py`) — drives any OpenAI-compatible chat
  endpoint, removes the API-spend gate from comparison runs, supports
  `TRIALS`, `STEER`, `MCP_MEGA`, `MCP_PROFILE` env knobs.
- **`commands/codekb-tip.md` slash command** + expanded
  `skills/codekb-pro-features.md` with the compression-mode tool
  mapping.
- **Engine FR tracking doc** —
  [`ENGINE_FRS_FROM_CODEKB_2026-05-26.md`](./ENGINE_FRS_FROM_CODEKB_2026-05-26.md)
  — four FRs filed against `heliosdb-nano` (FK validation throughput,
  multi-row VALUES on user tables, SQL parser multibyte miscount,
  `tools/list verbose=false`). FR #1 unlocks the next bench iteration
  at scale.

### Changed

- **CLAUDE.md "No new tool surface here" rule relaxed** —
  composition wrappers (no primitive query tools) are now permitted
  in `src/wrappers.rs`.
- **`Phase::Distill` added** to the ingest pipeline checkpoint enum
  (`src/checkpoint.rs`). Resumes correctly after Walk / CodeIndex /
  GraphRag interruptions.
- **`[serve]` section in `~/.config/heliosdb-codekb-mcp/config.toml`**
  carries `profile`, `strip_tool_descriptions`, `mega_tool`,
  `wrapper_cache_size`. CLI flags still override.
- **First-run setup wizard** (`commands/codekb-setup.md`) defaults
  the new install to compact mode + asks about embeddings and LLM
  distill choices.

### Fixed

- `helios_doc_drill` now follows `DocSection → DocChunk PART_OF`
  edges directly instead of re-searching by title.
- RepoMap top-symbol `doc1l` lookup now uses qualified names (was
  occasionally pulling the wrong symbol's docstring on collisions).
- ASCII-sanitise text fields before SQL inserts to work around an
  engine SQL-parser multibyte byte/char counting bug (em-dashes,
  smart quotes, ellipses, arrows). Tracked as engine FR #3; the
  workaround is purely cosmetic — distilled cards lose typography.
- Pre-existing `_hdb_plugin_symbol_cards` row hash mismatches between
  ingests caused unnecessary re-writes; pair every INSERT with a
  DELETE-by-key in the bulk-upsert path so re-runs don't fail on
  PK conflicts when the existing-row map loaded as empty.

### Notes

- Engine pin remains `heliosdb-nano = ">=3.22.2, <4"`. Currently
  resolves to **3.31.2**. Bumping this when FR #1 (FK validation
  throughput) ships will be the next plugin release.
- Compact mode is the default for fresh installs only. Existing users
  with a saved `[serve]` section in their config keep their previous
  profile.
- The 37.2% Full-corpus result is single-trial (TRIALS=1) on
  `qwen3-coder:30b`. Multi-trial validation + Claude-Code agent
  validation are queued for the next release once FR #1 unblocks
  faster bench iteration.

## [0.1.0] — 2026-05-19

Initial release. x86_64 binaries only. MCP stdio + HTTP transports
around the embedded HeliosDB-Nano engine.
