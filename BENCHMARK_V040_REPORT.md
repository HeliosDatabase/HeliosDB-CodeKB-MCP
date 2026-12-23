# HeliosDB CodeKB-MCP: `v0.4.0` (`Nano 5.3.1`) End-to-End Benchmark Report

**Date:** 2026-12-22  
**Build Benchmarked:** `heliosdb-codekb-mcp 0.4.0` (`main` + post-`v0.4.0` MCP `2026-07-28` discrete 10-tool surface, surface-aware `initialize.instructions`, `content_mode` parity fix, updated `emit-agents-md`) linked against `heliosdb-nano 5.3.1`  
**Baseline Compared:** `v0.3.0` (`heliosdb-nano 5.0.0`, from [`NANO_V5_UPGRADE_BENCHMARK_REPORT.md`](./NANO_V5_UPGRADE_BENCHMARK_REPORT.md))

---

## 1. Executive Summary

| Metric | `v0.3.0` (`Nano 5.0.0`) | `v0.4.0` (`Nano 5.3.1` + discrete) | Notes / Delta |
| --- | ---: | ---: | --- |
| Release binary size | `67,433,552 B` (stripped/opt) | `72,848,784 B` (unstripped) | `+tree-sitter-bash`, frontmatter, artifacts, drift, atlas, discrete MCP |
| `self` cold ingest (fast) | `1,651.50 ms` (`57` files / `854` sym) | `2,494.02 ms` (`84` files / `1,275` sym) | Corpus grew `+47%` files / `+49%` symbols + `192` artifacts |
| `self` no-op re-ingest | `529.50 ms` | `860.82 ms` | Load avg `~20.6 → 14.5` + larger corpus |
| `self` `--only-paths src/wrappers.rs` | `320.35 ms` | `698.93 ms` | Load avg + larger file + atlas refresh |
| `self` `--with-embeddings` | `8,268.73 ms` (`854` sym vecs) | `57,693.14 ms` (`991` sym + `312` doc vecs) | Adds `DocChunk` vector index (`0xC0DE_0002`) under host load `~20` |
| **Worktree CoW overlay** (`feat_bench-wt`) | N/A | **`2,152.19 ms`** (`0` extra KB bytes) | `main`: `1,497.92 ms` / `14,612,785 B`; after overlay: `14,612,785 B` |
| **Cross-branch `diff_ast`** | N/A | **`9.623 ms`** (`602 B`) | Exact `{change: "added", kind: "function", qualified: "bench_worktree_marker"}` |
| `Lite` cold ingest (fast, `1,151` files seen) | `43,327.85 ms` (`929` code) | `59,749.72 ms` (`1,053` code) | `+124` shell/code files (`tree-sitter-bash`), `+68%` `MENTIONS`, `2,293` artifacts, load `~20` |
| `Lite` no-op re-ingest | `31,726.99 ms` | `41,905.91 ms` | Under load avg `~15–20` |
| `Lite` uncompacted KB disk size (fast) | `273,131,849 B` | `301,065,904 B` | `+10.2%` (`+124` code files, `+30,474` `MENTIONS`, `2,293` artifacts, atlas) |
| `Lite` `--with-embeddings` | Not measured on `Lite` (`Full`: `3,051 s`) | `1,001.15 s` (`259,274,133 B`) | `24,908` PQ-HNSW sym vecs (`2.39 MB` RAM) + `3,049` PQ-HNSW doc vecs (`292.7 KB` RAM) |
| `Lite` HTTP startup (`wc256` / `mega` / `discrete`) | `455.29` / `455.13 ms` / N/A | `707.21` / `656.90` / **`557.62 ms`** | `discrete` is the fastest startup profile |
| `Lite` idle `VmRSS` (`wc256` / `mega` / `discrete`) | `185,496` / `186,008 kB` / N/A | `195,972` / `195,824` / **`195,120 kB`** | `+5%` RSS (~10 MB) for richer graph/atlas metadata |
| `Lite` cached p50 (`wc256` / `discrete`) | `0.396–0.443 ms` / N/A | **`0.372–0.610 ms`** / **`0.436–0.832 ms`** | `98.0%` wrapper cache hit rate |
| `Lite` `--max-tool-result-bytes 3072` (5-call `mega`) | N/A (`Full` `cap=2048`: `-48.7%`) | `37,532 B` → **`15,210 B`** (**`-59.5%`**) | `ask_wal`: `-82.4%`, `atlas`: `-44.8%`, `Cargo.toml`: `-44.8%`, `doc_lookup_fm`: `837 B` |
| Prose/Runbook KB hygiene + recall | `B1 ask` `1/6` (v2 feedback) | **3/3 hygiene + 6/6 recall PASS** | `0.71–4.76 ms` uncached across `fanout`, `doc_meta`, diversity, `frontmatter`, `atlas`, `drift` |

---

## 2. Test Environment & Fairness Notes

- **Host:** Linux (`AMD EPYC 7371`, 32 vCPUs, `125 GiB` RAM), RHEL 9 / `glibc 2.34`.
- **Host load during Suite 1:** `loadavg_start = [20.62, 21.54, 20.01]`, `loadavg_end = [14.45, 16.13, 17.59]` due to concurrent builds on the shared host (whereas the `v0.3.0` baseline ran on an unloaded host). Wall-time deltas on `self` and `Lite` should be read with this contention in mind.
- **ONNX Runtime:** Dynamic link against ONNX Runtime `1.24.4` (`ORT_PREFER_DYNAMIC_LINK=1`).
- **New `v0.4.0` work performed during ingest:**
  1. **`tree-sitter-bash` AST indexing:** On `Lite` (`1,151` files seen), indexed code files rose from `929` → **`1,053`** (`+124`), symbols from `27,047` → `27,721`, and refs from `142,348` → `146,928`.
  2. **Inherited YAML frontmatter & deterministic breadcrumbs:** Strips leading YAML frontmatter into document-level `doc_meta` and prepends `[Title | Heading Path | artifacts: ...]` to embedded `DocChunk` nodes.
  3. **Operational `Artifact` & `DOC_LINKS_TO` linking:** Extracted `2,293` `Artifact` nodes, `3,696` refs, `25` doc links, and `464` resolved targets on `Lite` (`192` / `691` / `19` / `39` on `self`).
  4. **Expanded cross-modal `MENTIONS` linking:** `75,098` `MENTIONS` edges on `Lite` (vs `44,624` in `v0.3.0`, `+68.3%`).
  5. **Unified PageRank KB `atlas`:** Computed over `DocSection + Artifact + CodeSymbol` (`48` iters, converged on `Lite`).
  6. **Persistent `DocChunk` PQ-HNSW vector index (`0xC0DE_0002`):** In `--with-embeddings` mode, embeds all `DocChunk` nodes (`312` on `self`, `3,049` on `Lite`) in addition to symbol `body_vec` vectors.
  7. **Data-blob hygiene guard:** Automatically skipped `1` oversized structured data blob (`>64 KiB`) on both `self` and `Lite`.

---

## 3. Suite 1: Ingestion, Worktree CoW, and HTTP Latency

### 3.1 `self` (`/home/admin/HDB/heliosdb-codekb-mcp`) & CLI Helpers

| Operation | Wall Clock | Details |
| --- | ---: | --- |
| Fast cold ingest | `2,494.02 ms` (`1,557 ms` internal) | `84` seen, `62` code, `16` text, `27` md, `1,275` sym, `9,498` refs, `192` artifacts, `2,044` `MENTIONS`, `19,248,889 B` |
| No-op re-ingest | `860.82 ms` | Content-hash gated |
| `--only-paths src/wrappers.rs` | `698.93 ms` | Incremental single-file refresh |
| `--with-embeddings` | `57,693.14 ms` (`56,587 ms` internal) | `991` sym vecs (`dim=384, pq=false, 1.52 MB` RAM) + `312` doc vecs (`dim=384, pq=false`), `18,309,704 B` |
| `emit-agents-md` | `43.93 ms` | `2,199 B` managed block |
| `drift --json` | `71.07 ms` | `14,998 B` JSON output |
| `doctor --hygiene` | `98.44 ms` | Clean exit `0` |

### 3.2 Zero-Copy Git Worktree CoW Branch Overlay (Isolated Clone of `self`)

| Step | Wall Clock | KB Disk Size | Result |
| --- | ---: | ---: | --- |
| Main repo `init --mode co-located --ingest` | `1,497.92 ms` | `14,612,785 B` | `main` branch populated |
| Linked worktree `feat/bench-wt` → `ingest --branch auto --git-changed` | **`2,152.19 ms`** | **`14,612,785 B`** (`+0 B`) | `1` file / `11` sym layered onto `feat_bench-wt` |
| `status --source <worktree> --branch auto` | `72.89 ms` | — | Lists `branches: main, feat_bench-wt` |
| MCP `get_kb_status(include_branches=true)` | `13.57 ms` | — | `1,844 B` |
| MCP `diff_ast(path="src/checkpoint.rs", branch_a="main", branch_b="feat_bench-wt")` | **`9.623 ms`** | — | `602 B`, `changes: [{change: "added", kind: "function", qualified: "bench_worktree_marker", line_b: 110}]` |

### 3.3 `Lite` (`/home/admin/kb-src/Lite`, `1,151` files seen)

| Phase / Metric | `v0.3.0` (`Nano 5.0.0`) | `v0.4.0` (`Nano 5.3.1`) | Notes |
| --- | ---: | ---: | --- |
| **Cold Ingest Wall (fast)** | `43,327.85 ms` | `59,749.72 ms` (`57,001 ms` internal) | Host load `~20`; `+124` code files |
| `walk` stage | — | `6.6 s` | `1,053` code, `71` text, `103` md, `1` blob skipped |
| `code_graph` stage | `8.7 s` (`parse=3.43s, write=3.57s`) | `9.7 s` (`parse=3.65s, write=4.26s`) | Near-parity despite `+124` code files |
| `graph_rag` stage | `0.7 s` | `0.5 s` | Breadcrumb `DocSection` + `PART_OF` (`5,792` nodes) |
| `linker` stage (`MENTIONS`) | `29.7 s` (`44,624` edges) | `36.8 s` (`75,098` edges) | `+68.3%` more cross-modal edges |
| `artifacts/docs` + `atlas` | N/A | `2,293` artifacts, `3,696` refs, `25` doc links, `464` resolved | Included in ingest |
| `distill` stage | `1.9 s` (`24,308` sym, `922` file) | `2.0 s` (`22,874` sym, `1,011` file) | `pagerank 48 iters, converged=true` |
| **No-op Re-ingest Wall** | `31,726.99 ms` | `41,905.91 ms` | Content-hash gated under load |
| **`emit-agents-md` / `drift --json`** | N/A | `485.05 ms` (`2,487 B`) / `941.21 ms` (`72 B`) | Fast read-only CLI |
| **`--with-embeddings` Wall** | Not run on `Lite` | `1,001.15 s` (`992.5 s` internal) | `write=290.6 s`; `24,908` sym + `3,049` doc PQ-HNSW vecs; `259.3 MB` disk |

> On `Lite --with-embeddings`, `status` confirmed:
> - `vec index : 24908 vectors (pq=true, ram_bytes=2391168)` (`2.28 MiB` RAM)
> - `doc vecs  : 3049 vectors (pq=true, ram_bytes=292704)` (`285.8 KiB` RAM)

### 3.4 `Lite` HTTP Profiles (50 Iterations Each)

| Profile | Startup (`ms`) | Idle `VmRSS` | Post `VmRSS` | `instructions` Len | Wrapper Cache |
| --- | ---: | ---: | ---: | ---: | --- |
| `wc0` (`--profile standard --wrapper-cache-size 0`) | `1,162.59` | `230,412 kB` | `427,544 kB` | `485 B` | Disabled |
| `wc256` (`--profile standard --wrapper-cache-size 256`) | `707.21` | `195,972 kB` | `388,820 kB` | `485 B` | `98.0%` hit (`490/500`) |
| `mega` (`--legacy-compact-tool --wrapper-cache-size 128`) | `656.90` | `195,824 kB` | `360,996 kB` | `553 B` | `98.0%` hit (`196/200`) |
| **`discrete`** (default 10 tools, `--wrapper-cache-size 128`) | **`557.62`** | **`195,120 kB`** | **`304,392 kB`** | `764 B` | `98.0%` hit (`294/300`) |

**Key per-endpoint latencies & wire sizes (`Lite` fast KB):**

| Profile | Endpoint | `p50` (`ms`) | `p95` (`ms`) | Wire Bytes |
| --- | --- | ---: | ---: | ---: |
| `wc0` | `tools/list` (standard) | `2.913` | `3.322` | `19,785 B` |
| `wc0` | `atlas` | `0.716` | `0.997` | `6,786 B` |
| `wc0` | `doc_lookup` (`frontmatter`) | `0.586` | `0.633` | `814 B` |
| `wc0` | `doc_lookup` (`excerpt [1,40]`) | `0.670` | `0.691` | `2,710 B` |
| `wc0` | `doc_drift` | `350.813` | `375.480` | `549 B` |
| `wc0` | `ask` (hybrid NL doc query) | `377.794` | `408.306` | `19,608 B` |
| `wc0` | `symbol_card` | `25.614` | `98.014` | `1,470 B` |
| `wc0` | `semantic_filter` (lexical fallback) | `175.641` | `183.893` | `2,481 B` |
| `wc256` | `atlas` / `doc_drift` / `doc_lookup_fm` / `ask` | `0.469` / `0.372` / `0.383` / `0.577` | `0.492` / `0.391` / `0.421` / `0.652` | Same |
| `mega` | `tools/list` (1 tool) | `1.503` | `1.612` | **`1,381 B`** |
| `mega` | `ask` / `atlas` / `doc_drift` / `doc_lookup_fm` | `0.746` / `0.576` / `0.426` / `0.574` | `1.070` / `0.650` / `0.713` / `0.639` | Same |
| `discrete` | `tools/list` (10 tools, JSON Schema 2020-12) | `2.062` | `2.270` | `22,007 B` |
| `discrete` | `search_code_hybrid` | `0.832` | `1.274` | `6,719 B` |
| `discrete` | `search_graph_context` (`max_chunks_per_doc=2`) | `0.694` | `1.473` | `23,281 B` |
| `discrete` | `lookup_file_or_doc` (`frontmatter`) | `0.436` | `0.617` | `1,345 B` |
| `discrete` | `lookup_file_or_doc` (`metadata_only`) | `0.599` | `0.741` | `1,397 B` |
| `discrete` | `lookup_file_or_doc` (`excerpt [1,40]`) | `0.665` | `0.737` | `5,080 B` |
| `discrete` | `get_kb_status` (`include_branches=true`) | `0.547` | `0.876` | `1,685 B` |

**Concurrent read-only CLI while `wc256` HTTP daemon held the write lock:**
- `status --source /home/admin/kb-src/Lite --mcp-url ...`: **`1,716.20 ms`**, live table counts + `98.0%` wrapper cache hit rate.
- `doctor --source /home/admin/kb-src/Lite --hygiene --mcp-url ...`: **`3,287.84 ms`**, `hygiene OK`.

---

## 4. Suite 2C: Deterministic Wire-Payload & Prose/Runbook Recall Audit

### 4.1 `Lite --with-embeddings` (Live PQ-HNSW Vectors & `--max-tool-result-bytes 3072`)

| Surface | Call | Uncached Latency | Mode / Status | Wire Bytes | `cap=3072` Bytes | Delta |
| --- | --- | ---: | --- | ---: | ---: | ---: |
| `discrete` | `search_code_hybrid` | `702.42 ms` | `vector_persistent`, **`pq_active: true`** | `4,789 B` | — | — |
| `discrete` | `search_graph_context` | `421.98 ms` | `10` rows (`max_chunks_per_doc=2`) | `5,258 B` | — | — |
| `discrete` | `lookup_file_or_doc` (`frontmatter`) | `2.71 ms` | `count=1`, no body | `1,414 B` | — | — |
| `discrete` | `lookup_file_or_doc` (`metadata_only`) | `1.22 ms` | `count=1`, no body | `1,468 B` | — | — |
| `discrete` | `lookup_file_or_doc` (`excerpt [1,40]`) | `0.90 ms` | `count=1` | `5,202 B` | — | — |
| `discrete` | `lookup_file_or_doc` (`full Cargo.toml`) | `1.06 ms` | `count=1` | `12,510 B` | — | — |
| `mega` | `ask` (`"How does WAL flushing work?"`) | `985.23 ms` | `route: "hybrid_graph"` | `19,775 B` | **`3,490 B`** | **`-82.4%`** |
| `mega` | `atlas` | `1.74 ms` | OK | `6,809 B` | **`3,758 B`** | **`-44.8%`** |
| `mega` | `semantic_filter` | `266.82 ms` | `vector_persistent`, **`pq_active: true`** | `3,449 B` | `3,449 B` | `0.0%` |
| `mega` | `file_lookup` (`full Cargo.toml`) | `2.75 ms` | OK | `6,662 B` | **`3,676 B`** | **`-44.8%`** |
| `mega` | `doc_lookup` (`frontmatter`) | `1.41 ms` | OK, no body | `837 B` | `837 B` | `0.0%` |
| **5-call `mega` total** | | | | **`37,532 B`** (`~9,383 tok`) | **`15,210 B`** (`~3,803 tok`) | **`-59.5%`** |

*(Token estimate assumes `~4 bytes/token` for JSON payloads.)*

### 4.2 Enterprise Prose / Runbook KB (12 Runbooks, YAML Frontmatter, `.gitignore` without `.git`, `.heliosignore`, `>64 KiB` `_index.json`, `scripts/db_mem_opt.bash`)

| Check | Result | Latency | Wire Bytes | Observed Behavior |
| --- | --- | ---: | ---: | --- |
| Hygiene: `_index.json` (`>64 KiB`) | **PASS** | — | `549 B` | `count: 0` (auto-skipped) |
| Hygiene: `ignored_dir/skip.md` (`.gitignore`, non-git) | **PASS** | — | `565 B` | `count: 0` (`require_git(false)`) |
| Hygiene: `secret_notes/private.md` (`.heliosignore`) | **PASS** | — | `573 B` | `count: 0` |
| `R01`: `exacc_adhoc_cmd.yml` reverse fan-out | **PASS** | `4.31 ms` | `12,872 B` | `route: "artifact_fanout"`, **`6` referencing docs** in 1 call |
| `R02`: EN/DE AWR troubleshooting + provenance | **PASS** | `4.76 ms` | `13,904 B` | `route: "hybrid_graph"`, `6` hits with inherited `doc_meta.source_url` |
| `R03`: Broad prerequisites synthesis (`max_chunks_per_doc=2`) | **PASS** | `3.27 ms` | `21,179 B` | **`7` distinct runbooks** covered (no single-doc clustering) |
| `R04`: YAML frontmatter only (`01_sga_pga.md`) | **PASS** | **`0.71 ms`** | **`1,377 B`** | Full `doc_meta` (`id`, `source_url`, `updated_at`, `tags`), no body |
| `R05`: KB orientation (`atlas`) | **PASS** | `1.10 ms` | `5,452 B` | `8` hub docs + `7` top operational artifacts |
| `R06`: Stale-doc drift (`doc_drift` / `drift --json`) | **PASS** | `3.12 ms` | `2,766 B` | `2` stale docs (`01_sga_pga.md`, `07_hugepages_check.md`) via `RESOLVES_TO` → `scripts/db_mem_opt.bash` (`docs_checked=12, links_checked=2`) |

---

## 5. Live LLM Benchmark Availability Note (`olares1`)

A full live multi-turn token rerun against `olares1` (`http://100.64.0.13:11434`) could not be completed during this session because **all loaded Ollama models on `olares1` reported `size_vram: 0` (CPU-only)** in `/api/ps`:
- `qwen3:30b` (`33.16 GB`) timed out on both `L01` (`240 s`) and a minimal 16-token warmup ping (`60 s`, `0` bytes received).
- `qwen2.5:7b-instruct` (`5.22 GB`) completed `L01` (`816` tokens, `2` turns, `1` tool call, `384 B`, `32.55 s`) before timing out at `90 s` on multi-turn `L02`.

Rather than extrapolating from a single task, this report grounds `v0.4.0` payload/token comparisons strictly in **Suite 2C's deterministic wire measurements**. Historical live `qwen3:30b` benchmarks for `v0.3.0` vs `v0.2.7` vs `No-MCP` on `Full` (`-20.2%` to `-27.3%` tokens on Suite B content-options tasks) remain documented separately in the repo's benchmark history (`README.md` cites the canonical `Full` runs).

---

## 6. Operational Recommendations

1. **Use `--background-quality` for repos `>~1,000` files with embeddings:** On `Lite`, fast cold ingest completed in `~60 s` under heavy host load (`~43 s` unloaded in `v0.3.0`), whereas blocking `--with-embeddings` (symbols + `DocChunk` vectors) took `16m41s`.
2. **Always run with `--wrapper-cache-size 128` (default in `discrete`/`compact`):** Delivers `0.37–0.83 ms` p50 (`98.0%` hit rate) across all endpoints.
3. **Pass `--max-tool-result-bytes 3072` for local `7B–32B` models:** Cuts `5`-call `mega` wire payload by **`-59.5%`** without touching compact `frontmatter` lookups (`837 B`).
4. **Pick the right tool surface:**
   - Default **`discrete`** (10 tools, `22 KB` `tools/list`, JSON Schema 2020-12): best for modern cloud agents, MCP registries, and direct worktree refresh/diff via MCP.
   - **`--legacy-compact-tool`** (1 tool, **`1.38 KB`** `tools/list` — **`15.9×` smaller** catalogue): best for small/local models and native `ask` / `atlas` / `doc_drift` routing.
