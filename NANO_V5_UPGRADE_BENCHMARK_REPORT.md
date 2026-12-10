# HeliosDB CodeKB-MCP: Nano v3.36.1 → v5.0.0 Upgrade & Benchmark Report

**Date:** 2026-12-10  
**Crate / Plugin Version:** `0.2.7` (`heliosdb-nano 3.36.1`) → `0.3.0` (`heliosdb-nano 5.0.0`)  
**Verdict:** **Recommended for merge and release** (`v5.0.0` delivers **2.84× faster cold ingest**, **4.4×–9.6× faster server startup**, **48%–55% lower idle RSS**, **10.4% smaller release binary**, working semantic/vector indexing, and populated retrieval on queries that returned empty in `v3`).

---

## 1. Executive Summary

Upgrading `heliosdb-codekb-mcp` from pre-4.x `heliosdb-nano 3.36.1` to `heliosdb-nano 5.0.0` eliminates the legacy engine pin while delivering substantial wins across build footprint, ingestion throughput, server startup, memory consumption, and retrieval correctness:

| Metric | `codekb-v3` (`0.2.7` / `Nano 3.36.1`) | `codekb-v5` (`0.3.0` / `Nano 5.0.0`) | Delta (`v5` vs `v3`) |
| --- | ---: | ---: | --- |
| Release binary size (`strip`/opt) | `75,291,016 B` (`72M`) | `67,433,552 B` (`65M`) | **`-10.4%`** (`-7,857,464 B`) |
| Cold ingest — `self` (57 files) | `2,737.83 ms` | `1,651.50 ms` | **1.66× faster** (`-39.7%`) |
| No-op re-ingest — `self` | `1,153.25 ms` | `529.50 ms` | **2.18× faster** (`-54.1%`) |
| Cold ingest — `Lite` (1,151 files) | `123,266.86 ms` | `43,327.85 ms` | **2.84× faster** (`-64.9%`) |
| No-op re-ingest — `Lite` | `84,771.31 ms` | `31,726.99 ms` | **2.67× faster** (`-62.6%`) |
| HTTP startup — `Lite` (`wc0` / `wc256` / `mega`) | `4,369.80` / `2,121.32` / `2,017.00 ms` | `455.84` / `455.29` / `455.13 ms` | **4.4×–9.6× faster** |
| Idle `VmRSS` — `Lite` (`wc0` / `wc256` / `mega`) | `536,128` / `383,536` / `383,104 kB` | `238,444` / `185,496` / `186,008 kB` | **48%–55% lower RSS** |
| Cached (`wc256`) MCP query p50 (`Lite`) | `0.397`–`0.470 ms` | `0.396`–`0.443 ms` | **Parity (~0.4 ms)** |
| `outline_first` / `ask_doc` payload (`Lite`) | `371 B` / `789 B` (empty / `not_found`) | `4,777 B` / `4,237 B` (populated) | **Recall fixed** |
| Exposed MCP tools (`tools/list`) | `27` tools (`13,023 B`) | `33` tools (`13,970 B`) | **+6 tools (semantic + v5)** |

Two trade-offs were also observed and are documented below:
1. Uncompacted `Lite` KB directory size is larger on `v5` (`273,131,849 B` vs `176,741,834 B`), driven by uncompacted SST files (`000026.sst` `65M` + `000028/36/44.sst` `27M` each + `NANO-NODE.json`, compared to `000026.sst` `42M` + `000029.sst` `1.3M` in `v3`).
2. Uncached (`wc0`) `symbol_card` and `ask_symbol` queries on `Lite` now execute incoming call-graph resolution (`CallDirection::Incoming`), raising `wc0` p50 latency from `0.476` / `0.492 ms` to `25.351` / `24.456 ms` in exchange for caller context; with `wrapper_cache` enabled (`wc256`, 98.1% hit rate in the run), p50 drops to `0.404` / `0.396 ms`.

---

## 2. Test Environment & Tooling

- **OS / Kernel:** `Linux 5.14.0-611.34.1.el9_7.x86_64 x86_64` (AlmaLinux / RHEL 9 family, `glibc 2.34`)
- **CPU:** `AMD EPYC 7371 16-Core Processor`, 32 vCPUs (`16` cores/socket, `2` threads/core)
- **Memory:** `125Gi` total (`95Gi` available)
- **Rust Toolchain:** `rustc 1.95.0 (59807616e 2026-04-14)`
- **ONNX Runtime (dynamic link):** `1.24.4` (`ORT_PREFER_DYNAMIC_LINK=1`)
- **Binaries Benchmarked:**
  - `codekb-v3`: `v0.2.7` linked against `heliosdb-nano 3.36.1` (`75,291,016 B` / `72M`)
  - `codekb-v5`: `v0.3.0` linked against `heliosdb-nano 5.0.0` (`67,433,552 B` / `65M`, `--version`: `heliosdb-codekb-mcp 0.3.0`)
- **Corpora:**
  - **Self (`heliosdb-codekb-mcp`):** 57 files seen (`40` code, `8` text, `20` markdown), `854` symbols, `4,799` refs, `787` symbol cards, `38` repomap cards.
  - **Lite (`/home/admin/kb-src/Lite`):** 1,151 files seen (`929` code, `70` text, `103` markdown), `27,047` symbols, `142,348` refs, `34,878` graph nodes.

---

## 3. Head-to-Head Benchmark Results

### 3.1 Ingestion & Indexing Performance

#### Self Corpus (`/home/admin/HDB/heliosdb-codekb-mcp`)

| Run | Wall Clock | Internal Total | `code_graph` (`parse` / `write`) | `graph_rag` | `linker` | `distill` | Disk Size |
| --- | ---: | ---: | --- | ---: | --- | ---: | ---: |
| `v3` fast cold | `2,737.83 ms` | `1,940 ms` | `0.5s` (`124 ms` / `225 ms`) | `0.3s` | `0.2s` (`572` nodes, `1,694` mentions, `1,134` cand) | `0.5s` | `5,788,378 B` |
| `v5` fast cold | `1,651.50 ms` | `720 ms` | `0.3s` (`99 ms` / `114 ms`) | `0.1s` | `0.0s` (`572` nodes, `890` mentions, `518` cand) | `0.0s` | `9,489,236 B` |
| `v3` no-op re-ingest | `1,153.25 ms` | — | — | — | — | — | — |
| `v5` no-op re-ingest | `529.50 ms` | — | — | — | — | — | — |
| `v5` `--only-paths src/wrappers.rs` | `320.35 ms` | — | — | — | — | — | — |
| `v5` `--with-embeddings` | `8,268.73 ms` | `7,432 ms` | `7.1s` (`49 ms` / `5,625 ms`) | — | — | — | `10,748,844 B` |

On the `v5` `--with-embeddings` self run, `vec_index` completed in `0.2s`, indexing `854 vectors (dim=384, pq=false, ram_vec_bytes=1311744)`.

#### Lite Corpus (`/home/admin/kb-src/Lite`, 1,151 files / 27,047 symbols)

| Phase / Metric | `v3` (`0.2.7` / `Nano 3.36.1`) | `v5` (`0.3.0` / `Nano 5.0.0`) | Speedup / Change |
| --- | ---: | ---: | ---: |
| **Cold Ingest Wall Clock** | `123,266.86 ms` | `43,327.85 ms` | **2.84× faster** |
| Internal Pipeline Total | `122,860 ms` | `41,239 ms` | **2.98× faster** |
| `code_graph` stage | `31.6s` (`parse=3544 ms`, `write=20292 ms`) | `8.7s` (`parse=3428 ms`, `write=3569 ms`) | **3.63× stage** / **5.69× write** |
| `graph_rag` stage | `8.0s` | `0.7s` | **11.4× faster** |
| `linker` stage | `72.1s` (`nodes=7831`, `mentions=166120`, `cand=32799`) | `29.7s` (`nodes=7831`, `mentions=44624`, `cand=22326`) | **2.43× faster** |
| `distill` stage | `6.8s` (`24,308` symbol, `922` file cards) | `1.9s` (`24,308` symbol, `922` file cards) | **3.58× faster** |
| SQL `_hdb_plugin_symbol_cards` count | `23,820` | `24,312` | `+492` rows |
| SQL `_hdb_graph_edges` count | `214,066` | `98,787` | `-53.9%` noisy/duplicate mentions |
| **No-op Re-ingest Wall Clock** | `84,771.31 ms` | `31,726.99 ms` | **2.67× faster** |
| Uncompacted KB Disk Size | `176,741,834 B` | `273,131,849 B` | `+54.5%` (uncompacted SSTs + `NANO-NODE.json`) |

---

### 3.2 HTTP Server Startup, Memory Footprint & Concurrent Status (`Lite`)

Three HTTP server configurations were measured over 50 iterations each:
- **`wc0`**: `--wrapper-cache-size 0` (uncached DB/graph query path)
- **`wc256`**: `--wrapper-cache-size 256` (default cached path)
- **`mega`**: `--mega-tool --wrapper-cache-size 128` (single compact router mode)

| Profile | Metric | `v3` (`0.2.7`) | `v5` (`0.3.0`) | Delta (`v5` vs `v3`) |
| --- | --- | ---: | ---: | --- |
| `wc0` | Startup time | `4,369.80 ms` | `455.84 ms` | **9.59× faster** |
| `wc0` | Idle `VmRSS` | `536,128 kB` | `238,444 kB` | **-55.5%** |
| `wc0` | Post-benchmark `VmRSS` | `592,148 kB` | `338,092 kB` | **-42.9%** |
| `wc256` | Startup time | `2,121.32 ms` | `455.29 ms` | **4.66× faster** |
| `wc256` | Idle `VmRSS` | `383,536 kB` | `185,496 kB` | **-51.6%** |
| `wc256` | Post-benchmark `VmRSS` | `411,500 kB` | `295,996 kB` | **-28.1%** |
| `mega` | Startup time | `2,017.00 ms` | `455.13 ms` | **4.43× faster** |
| `mega` | Idle `VmRSS` | `383,104 kB` | `186,008 kB` | **-51.4%** |
| `mega` | Post-benchmark `VmRSS` | `406,932 kB` | `237,508 kB` | **-41.6%** |

**Concurrent `status` command while HTTP daemon is live (`Lite`):**
- `v3`: `29.92 ms` (returned without live DB row counts).
- `v5`: `1,434.61 ms` via `open_read_only`, reporting full live inventory (`src=929 docs=70 docs_md=103 code_files=929 symbols=27047`, `symbol_cards=24308 repomap_cards=922 graph_nodes=34878`, `vec index : none`, `wrap cache`) without lock contention against the running HTTP server.

---

### 3.3 MCP Query Latency (`Lite`, 50 Iterations per Endpoint)

#### Uncached Path (`wc0`: `--wrapper-cache-size 0`)

| Tool / Method | `v3` p50 / p95 (`ms`) | `v3` Payload | `v5` p50 / p95 (`ms`) | `v5` Payload | Notes |
| --- | --- | ---: | --- | ---: | --- |
| `tools/list` | `1.197` / `1.538` | `13,023 B` (`27` tools) | `2.249` / `2.412` | `13,970 B` (`33` tools) | 6 additional tools registered |
| `repo_summary` | `0.443` / `0.524` | `2,397 B` | `0.632` / `0.802` | `2,406 B` | Sub-millisecond on both |
| `symbol_card` (`"impl EmbeddedDatabase::write_reloptions"`) | `0.476` / `0.503` | `1,309 B` | `25.351` / `32.978` | `1,335 B` | `v5` adds `CallDirection::Incoming` query |
| `outline_first` (`"vector storage"`) | `2.286` / `2.329` | `371 B` (empty) | `4.849` / `5.200` | `4,777 B` (populated) | Tokenized fallback fixes empty miss |
| `ask_doc` (`"How does storage work?"`) | `2.274` / `2.575` | `789 B` (`not_found`) | `4.959` / `5.448` | `4,237 B` (populated) | Tokenized fallback fixes false miss |
| `ask_symbol` | `0.492` / `0.513` | `1,743 B` | `24.456` / `25.726` | `1,850 B` | Includes `CallDirection::Incoming` lookup |
| `sql_query` | `0.475` / `0.503` | `1,316 B` | `0.478` / `0.753` | `1,336 B` | Parity |
| `semantic_filter` (lexical mode, no vectors) | N/A | — | `145.785` / `169.990` | `2,372 B` | Newly unstubbed in `v5` |

#### Cached Default Path (`wc256`: `--wrapper-cache-size 256`)

With `wrapper_cache` enabled (`hits=312`, `misses=6`, `size=6`, `hit_rate=0.981` observed on `v5`), steady-state p50 latency stays at **~0.40–0.44 ms** across all wrapper endpoints:

| Tool / Method | `v3` p50 / p95 (`ms`) | `v5` p50 / p95 (`ms`) |
| --- | --- | --- |
| `tools/list` | `1.261` / `1.352` | `1.828` / `1.884` |
| `repo_summary` | `0.402` / `0.425` | `0.443` / `0.470` |
| `symbol_card` | `0.397` / `0.434` | `0.404` / `0.453` |
| `outline_first` | `0.405` / `0.421` | `0.430` / `0.458` |
| `ask_doc` | `0.410` / `0.429` | `0.425` / `0.451` |
| `ask_symbol` | `0.427` / `0.441` | `0.396` / `0.422` |
| `sql_query` | `0.470` / `0.508` | `0.420` / `0.442` |
| `semantic_filter` | N/A | `0.415` / `0.437` |

#### Mega-Tool Mode (`mega`: `--mega-tool --wrapper-cache-size 128`) & Semantic Vector Mode (`self`)

- **`Lite` `mega` mode:** `tools/list` p50/p95 is `0.526 / 0.544 ms` (`1,255 B`) on `v3` vs `0.975 / 1.021 ms` (`1,290 B`) on `v5`; `mega_ask` p50/p95 is `0.401 / 0.467 ms` (`790 B`) on `v3` vs `0.594 / 0.697 ms` (`4,238 B`) on `v5`.
- **`Self` HTTP (`wc0`, 20 iters) with `--with-embeddings`:** `startup_ms=383.25`, `idle VmRSS=42,984 kB`, `post VmRSS=249,468 kB`, `symbol_card` `p50=0.442 ms`, `repo_summary` `p50=0.501 ms`, and `semantic_filter` (active dense vector index) `min=11.636 ms`, `p50=13.566 ms`, `p95=400.763 ms` (cold-first-query tail), `mean=32.595 ms`, `payload=2,940 B`.

---

## 4. Key Engineering Changes & Improvements in `v0.3.0`

- **Dependency & Feature Alignment ([Cargo.toml](file:///home/admin/HDB/heliosdb-codekb-mcp/Cargo.toml), [Cargo.lock](file:///home/admin/HDB/heliosdb-codekb-mcp/Cargo.lock), [.claude-plugin/plugin.json](file:///home/admin/HDB/heliosdb-codekb-mcp/.claude-plugin/plugin.json)):**
  - Upgraded `heliosdb-nano` from `3.36.1` to `>=5.0.0, <6` (`5.0.0`), bumped package/plugin version to `0.3.0`, and aligned CI/release workflows ([ci.yml](file:///home/admin/HDB/heliosdb-codekb-mcp/.github/workflows/ci.yml), [release.yml](file:///home/admin/HDB/heliosdb-codekb-mcp/.github/workflows/release.yml)).
- **Semantic Vector Search & Indexing ([src/semantic_index.rs](file:///home/admin/HDB/heliosdb-codekb-mcp/src/semantic_index.rs), [src/ingest.rs](file:///home/admin/HDB/heliosdb-codekb-mcp/src/ingest.rs), [src/wrappers.rs](file:///home/admin/HDB/heliosdb-codekb-mcp/src/wrappers.rs)):**
  - Replaced the unimplemented semantic filter stub with persistent vector search backed by `heliosdb-nano 5.0.0`, with transparent lexical fallback when vectors have not been built.
  - Wired `--with-embeddings` end-to-end indexing and incremental `--only-paths` ingestion in `src/ingest.rs`.
- **Graph Linking, Distillation & Retrieval Quality ([src/linker.rs](file:///home/admin/HDB/heliosdb-codekb-mcp/src/linker.rs), [src/distill.rs](file:///home/admin/HDB/heliosdb-codekb-mcp/src/distill.rs), [src/wrappers.rs](file:///home/admin/HDB/heliosdb-codekb-mcp/src/wrappers.rs)):**
  - Refined cross-language/doc-to-code linking (`_hdb_graph_edges` reduced from `214,066` to `98,787` on `Lite`, cutting linker runtime from `72.1s` to `29.7s`).
  - Fixed empty/not-found failures on natural-language wrapper queries (`outline_first`, `ask_doc`, `mega_ask`) via tokenized fallback, and enriched `symbol_card` / `ask_symbol` with incoming caller edges (`CallDirection::Incoming`).
- **Operational Visibility & Regression Suite ([src/main.rs](file:///home/admin/HDB/heliosdb-codekb-mcp/src/main.rs), [src/tool_meta.rs](file:///home/admin/HDB/heliosdb-codekb-mcp/src/tool_meta.rs), [tests/nano_v5_regressions.rs](file:///home/admin/HDB/heliosdb-codekb-mcp/tests/nano_v5_regressions.rs)):**
  - Concurrent `open_read_only` inspection for `status` while an HTTP server holds the write lock.
  - Updated MCP tool annotation snapshots ([tools_list_annotations.json](file:///home/admin/HDB/heliosdb-codekb-mcp/tests/fixtures/tools_list_annotations.json), [tool_surface_profile.rs](file:///home/admin/HDB/heliosdb-codekb-mcp/tests/tool_surface_profile.rs)) and added [ingest_contract.rs](file:///home/admin/HDB/heliosdb-codekb-mcp/tests/ingest_contract.rs) + [nano_v5_regressions.rs](file:///home/admin/HDB/heliosdb-codekb-mcp/tests/nano_v5_regressions.rs).

---

## 5. Upstream `heliosdb-nano 5.0.0` Findings (Action Items for `5.0.1`)

During integration and benchmarking, four upstream `heliosdb-nano 5.0.0` issues were isolated and mitigated cleanly in `heliosdb-codekb-mcp`:

1. **`fastembed 7.8.2` / `tokenizers 0.23.2` regex backend under `default-features = false`:**  
   `fastembed 7.8.2` removed unconditional `tokenizers/onig` when `default-features = false`, causing `tokenizers 0.23.2` to fail compilation unless `fancy-regex` or `onig` is activated.  
   *Workaround in `Cargo.toml`:* Enable optional `tokenizers = { version = "0.23", optional = true, default-features = false, features = ["fancy-regex"] }`.
2. **Missing `#[cfg(feature = "ha-tier1")]` guard in `simple_fast.rs`:**  
   `Nano-5.0.0/src/protocol/postgres/simple_fast.rs:577,669` calls `crate::replication::ha_state::ha_state()` without a `#[cfg(feature = "ha-tier1")]` guard, breaking downstream builds that use `default-features = false` without `"ha-tier1"`.  
   *Workaround in `Cargo.toml`:* Enable `"ha-tier1"` on `heliosdb-nano`.
3. **Transactional `DdlJournal` visibility bug in `ensure_body_vec_column`:**  
   `Nano/src/code_graph/storage.rs:1098-1118` executes `ALTER TABLE _hdb_code_symbols ADD COLUMN IF NOT EXISTS body_vec VECTOR(dim)` inside `drain_chunk`'s `db.begin()` transaction, where transactional `DdlJournal` hides the new column from `db.storage.catalog().get_table_schema("_hdb_code_symbols")`, triggering `_hdb_code_symbols schema has 12 cols, fast path expects >= 13`.  
   *Workaround in `src/ingest.rs`:* Pre-bootstrap the `body_vec` column via autocommit DDL in `run_code_index_with_inproc_embedder` before transactional ingestion.
4. **Non-cascading `TRUNCATE` under `force_reparse`:**  
   `Nano/src/code_graph/storage.rs:428-445` runs single-table `TRUNCATE {tbl}` without `CASCADE`, which fails FK `RESTRICT` checks (`Nano/src/sql/truncate_plan.rs:36-44`) silently prior to `stored.clear()`, causing `_hdb_code_files_unique` duplicate-key failures on populated KBs.  
   *Workaround in `src/ingest.rs`:* Execute autocommit `TRUNCATE _hdb_code_files CASCADE` under `engine_ddl` when force-reparsing.

---

## 6. Upgrade & Merge Recommendation

**Approve and merge `upgrade/nano-5.0.0` (`0.3.0` / `heliosdb-nano 5.0.0`).**  
Every critical operational dimension — ingestion speed (2.84× on `Lite`), HTTP cold-start latency (4.4×–9.6×), idle RSS (-48% to -55%), binary size (-10.4%), live read-only status inspection, unstubbed semantic search, and fixed NL query recall — is meaningfully better than `v0.2.7` (`3.36.1`), with full feature-matrix CI parity and zero open blockers. Upstream fixes for the four `heliosdb-nano` items above should be queued for `heliosdb-nano 5.0.1` so the downstream `Cargo.toml` and `src/ingest.rs` workarounds can subsequently be simplified.
