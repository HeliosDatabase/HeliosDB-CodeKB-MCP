# heliosdb-codekb-mcp

[![HeliosDB CodeKB MCP server](https://glama.ai/mcp/servers/HeliosDatabase/HeliosDB-CodeKB-MCP/badges/score.svg)](https://glama.ai/mcp/servers/HeliosDatabase/HeliosDB-CodeKB-MCP)
[![mcptry](https://mcptry.com/badge/io.github.HeliosDatabase/heliosdb-codekb-mcp)](https://mcptry.com/servers/io.github.HeliosDatabase/heliosdb-codekb-mcp)

Local MCP server for code+docs knowledge bases. Embeds
[HeliosDB-Nano](https://crates.io/crates/heliosdb-nano) as a Rust
library (`code-graph`, `graph-rag`, `mcp-endpoint`, `code-embed`
features) and exposes its LSP-shaped + GraphRAG tools to Claude Code,
Cursor, Codex, Aider, and any other MCP-aware agent. The recommended
transport is a loopback HTTP daemon (`127.0.0.1`) so local clients share
one warm embedded KB process instead of starting competing stdio
processes.

**What this buys you:** fewer broad-repo discovery turns, smaller
tool payloads, reusable code/doc context across Claude Code and Codex,
and evidence-carrying answers instead of ad hoc `Read`/`Grep` tours.
It is strongest on monorepos and portfolio-scale work where the agent
would otherwise repeatedly rediscover the same architecture, docs, and
file map.

**Current release (`0.5.0` / HeliosDB-Nano 5.3.1):** Combines CodeKB's AST/GraphRAG/prose engine with a clean-room **Context Mode** runtime — keeping large logs, builds, CSV/JSON/HTML payloads, and tool dumps out of the context window via a workspace-confined sandbox (`run_sandbox`, `batch_execute`, SSRF-safe `index_content`), a lock-free concurrent per-project Context Store (`search_context`), priority-decayed compaction memory (`resume_session`, `get_context_stats`), **16 discrete MCP `2026-07-28` tools** (`--profile codekb` keeps the original 10), **4 MCP resources** (`helios://atlas`, `helios://doc-drift`, `helios://session-state`, `helios://context-stats`), **native Rust fail-open lifecycle hooks** (`hook --agent claude-code|codex|gemini`), and surgical multi-agent `setup` / `context` / `doctor --json` UX ([`v0.5.0` report](./docs/V0.5.0_REPORT.md), [`v0.4.0` benchmark report](./BENCHMARK_V040_REPORT.md), [changelog](./CHANGELOG.md)).

> **v0.5.0 Context-Window Savings Benchmark** (12 deterministic workloads, `bench/v050_context_savings.py`): **1,126,726 B raw → 1,067,566 B (`v0.4.1`, 5.3% saved) → 10,731 B (`v0.5.0`, 99.0% saved; ~278,998 tokens saved vs raw, ~264,208 vs `v0.4.1`)**. Native Rust `hook --agent claude-code` latency: **p50 = 9.39 ms, p95 = 9.84 ms** (20 runs). See [`docs/V0.5.0_REPORT.md`](./docs/V0.5.0_REPORT.md) for the full breakdown.

## Feature Guides & Benchmarks

Start here to configure and get the most out of `v0.4.0`:

| Guide | What it covers |
| --- | --- |
| [**`v0.5.0` Release & Benchmark Report**](./docs/V0.5.0_REPORT.md) | Clean-room Context Mode architecture, 16 tools & 4 MCP resources, fail-open hooks, compaction memory, 12-workload benchmark (`-99.0%`), and hook latency (`p50 = 9.39 ms`) |
| [**Prose & Runbook KBs**](./docs/guides/prose-and-runbook-kbs.md) | Non-Git `.gitignore`, `.heliosignore`, `>64 KiB` data-blob guard, inherited YAML `doc_meta`, bounded `content_mode`/`line_range`, breadcrumbs, `--embed-model multilingual-e5-small`, `doctor --hygiene` |
| [**KB Atlas, Artifacts & `AGENTS.md`**](./docs/guides/atlas-artifacts-and-agents-md.md) | Operational `Artifact` extraction, `REFERENCES_ARTIFACT` & `DOC_LINKS_TO` edges, 1-call reverse fan-out, unified PageRank `atlas`, idempotent `emit-agents-md` |
| [**Stale-Doc Drift & CI Gating**](./docs/guides/doc-drift-and-ci.md) | `--mode hybrid` Code ↔ Runbook binding, native `.sh`/`.bash`/`.zsh` AST, `drift --json --fail-on-drift` CI snippet, `doc_drift` MCP action |
| [**Zero-Copy Git Worktree Branches**](./docs/guides/git-worktree-branches.md) | `ingest --branch auto --git-changed`, automatic `git-common-dir` KB resolution, branch-scoped MCP queries, zero-checkout cross-branch `diff_ast` |
| [**Agent Integration & Tool Surfaces**](./docs/guides/agent-integration-and-surfaces.md) | `discrete` (10 tools) vs `--legacy-compact-tool` vs `--profile`, `initialize.instructions`, Claude Code / Codex / `npx` configs, `--max-tool-result-bytes 3072`, starter `AGENTS.md` |
| [**`v0.4.0` Benchmark Report**](./BENCHMARK_V040_REPORT.md) | End-to-end `v0.4.0` vs `v0.3.0` results on `self` & `Lite`, worktree CoW timings, live PQ-HNSW + `cap=3072` (`-59.5%` wire), and `6/6` Prose/Runbook recall audit |

**Benchmark context:** v0.2.1 headline (qwen3-coder:30b on
`/home/gpc/HDB/Full`): **−37.2 % model tokens vs no-MCP across 15 dev
questions** (full report
in [`MCP_ECOSYSTEM_BENCHMARK_REPORT_2026-05-27.md`](./MCP_ECOSYSTEM_BENCHMARK_REPORT_2026-05-27.md)).
Biggest single-question wins: **−76 k, −69 k, −47 k tokens** on
broad-architecture queries. See [Honest caveats](#honest-caveats) for
the workloads where Read+Grep is still cheaper.

On the newer `/home/app/Helios` portfolio re-test for v0.2.4/v0.2.5, the best
full run observed **−28.7 % model tokens** with a warm loopback HTTP MCP
daemon. A later routing run measured **−19.4 %**. That is still a real
improvement, but not a universal win; exact narrow lookups can still be
cheaper with raw local search.

## Why it improves answer quality, not just token count

The bench measures cost. But the reason MCP wins on broad questions
isn't just compression — it's that the wrapper layer **gives the model
better-grounded raw material to reason from**. Every quality lever
also reduces tokens; both directions point the same way.

| Quality lever | What changes for the agent |
|---|---|
| **Pre-distilled answer cards** (`helios.answer_card.v1`) | Every wrapper response carries a `summary` + `evidence` array (file:line citations, qualified symbol names, doc-section IDs) + `omitted` metadata. The model doesn't have to remember where it found something across N turns — the citation rides with the answer. Less hallucinated provenance, fewer "I think this was in some file…" lapses. |
| **`helios_ask` question router** | One entry point that inspects the question and picks the right sub-wrapper (repo summary / outline-first / symbol card / doc drill). Stops the model from going down the wrong path (e.g. grep when it should outline-first). On the Full bench this picked correctly on most questions; the report calls out where it didn't and what would fix it. |
| **Exact file/doc lookup wrappers** | `helios_file_lookup` and `helios_doc_lookup` answer "show README.md", "where is Cargo.toml", and direct filename questions from the KB's compact ingest tables before falling back to GraphRAG. This removes a major regression path from earlier benches: exact file questions no longer need broad graph traversal. |
| **LLM-distilled symbol summaries** (Phase 2 ingest) | Each public symbol gets a one-sentence purpose summary generated ONCE at ingest by a code-aware model (e.g. `qwen3-coder:30b`), stored in `_hdb_plugin_symbol_cards.llm_summary`, reused across every agent query. A Haiku 4.5 query against a qwen-distilled card often produces a more accurate answer than Haiku reading the raw body and re-deriving the purpose itself. |
| **Cross-modal `MENTIONS` edges** | When the agent searches "FastEmbedder", the response includes the symbol AND the doc passages that name it. The agent verifies the doc claim against the actual code in one round-trip instead of having to grep both surfaces independently and stitch results. |
| **PageRank-ranked file index** | `helios_repo_summary` orders files by the symbol-graph PageRank, so the agent investigates the load-bearing implementation files before tests or examples. Without this, "describe the architecture" agents reliably waste 5–10 turns walking peripheral code. |
| **Typed AST diff for "what changed"** | `helios_ast_diff` / `helios_git_summary` return structured `{added,removed,moved,signature_changed}` rows, not raw line diffs. The model parses 200 bytes of structured rows instead of pages of `+/-` lines, with the same information density. |
| **Bounded-by-design responses** | Wrappers cap result counts (`max_callers=5`, `max_chunks=10`, `fields=[…]` projection). The model never gets a half-truncated response with `…[truncated]` and has to guess what came next — every response is complete relative to its declared bounds. |
| **Inherited YAML frontmatter & bounded lookup** | Leading YAML frontmatter is stripped from chunk vectors and attached as `doc_meta` on every chunk hit. `lookup_file_or_doc` / `doc_lookup` support `content_mode` (`frontmatter` \| `excerpt` \| `metadata_only` \| `full`) and `line_range`, so metadata checks cost ~0.8–1.4 KB instead of full-file reads. |
| **Operational `Artifact` fan-out & KB `atlas`** | Markdown ingestion extracts playbooks/scripts/CLI flags as `Artifact` nodes (`REFERENCES_ARTIFACT`, `DOC_LINKS_TO`) and materializes a unified PageRank KB `atlas` (`emit-agents-md` exports an idempotent `AGENTS.md` routing block for turn-1 orientation). |
| **Stale-doc `doc_drift` detection** | Intersects runbook `updated_at` timestamps with `REFERENCES_ARTIFACT` / `MENTIONS` edges pointing to modified scripts or source files (including `.sh`/`.bash`/`.zsh` via `tree-sitter-bash`). |
| **Zero-copy Git worktree CoW branches** | Layers parallel `git worktree` deltas onto HeliosDB-Nano `5.3.1` copy-on-write branches (`+0 B` extra KB disk in our benchmark clone) with branch-scoped MCP queries and `9.6 ms` cross-branch `diff_ast`. |
| **Surface-aware MCP `2026-07-28` discovery** | Both `initialize` and `server/discover` automatically emit surface-specific `instructions` so newly connected agents discover `content_mode`, `max_chunks_per_doc`, `branch`, and CLI helpers immediately. Default `tools/list` exposes 10 orthogonal `verb_noun` tools; pass `--legacy-compact-tool` for the single `helios(action, args)` dispatcher (`1.38 KB` `tools/list`). |

## When the plugin earns its keep

| Scenario | What you get |
|---|---|
| **Broad architecture / cross-cutting questions** | "Describe the WAL flushing path", "where does foreign-key validation happen", "what modules depend on storage" — these are the questions where MCP saved 47-76 k tokens per question on the Full bench. Read+Grep here sends the agent on a 20+ turn grep tour; MCP lands in 3-6 turns with citations. |
| **Cross-modal queries** ("which doc section mentions the `FastEmbedder` symbol?") | `Read`+`Grep` literally can't answer in one shot. The plugin's text → code `MENTIONS` edges traverse both sides in one tool call. |
| **"What did this look like before"** (time-travel / branch / commit diff) | `helios_ast_diff`, `heliosdb_branch_*`, `heliosdb_time_travel` answer "what did this symbol look like at commit X / on branch Y" with typed AST deltas. Read+Grep would need a checkout + reindex + grep cycle. |
| **Catastrophe prevention on multi-turn tours** | On the canonical Haiku bench, Opus hit its budget cap on 5/10 questions WITHOUT MCP (no answer); Haiku burned 22-32 grep+read turns on the same questions. WITH MCP, the same questions land in 3-6 turns. This stabilises the *tail*, not always the median. |
| **Doc-heavy workflows** | Heading-chunked `.md` ingest means `helios_graphrag_search` returns the matching `DocSection` instead of the full file. Doc retrieval shrinks to one section per question. |
| **Exact path questions** | `helios_file_lookup` / `helios_doc_lookup` return bounded KB snippets and evidence for known paths, avoiding both full-file `Read` payloads and broad graph searches. |

## Honest caveats

- **Single-file targeted lookups are competitive (and sometimes cheaper) via raw `Read+Grep` when the agent already knows the exact file and only needs a short span.** CodeKB MCP pays off on cross-file discovery, dependency traversal (`search_graph_context`, `get_call_hierarchy`), cross-modal code-to-doc links, and AST diffs (`diff_ast`).
- **Symbol-card population is content-hash-gated.** If `helios_symbol_card` returns `{"status": "not_found"}`, re-run `ingest` to backfill the cards. The Full benchmark report has a "Recommended Next Work" section calling out the cases where card coverage matters most.
- **Cold-start cost is low in `0.4.0`, and persistent HTTP wins on repeat queries.** A warm HTTP daemon starts in `558 ms` (`discrete`), `657 ms` (`mega`), or `707 ms` (`wc256`) on the 1,151-file `Lite` corpus (`~195 MB` idle `VmRSS`) and serves cached wrapper queries at `0.37–0.83 ms` p50 (`98.0%` hit rate with `--wrapper-cache-size 128`).
- **Nano `5.3.1` ingest speed and `--with-embeddings` trade-offs.** Fast cold ingest on `Lite` (`1,151` files seen, `1,053` code files incl. `.sh`/`.bash`/`.zsh`) completes in `~43 s` unloaded (`v0.3.0`) to `~60 s` under heavy host load (`v0.4.0`, load avg `~20`, with `+68%` more `MENTIONS` edges, `2,293` `Artifact` nodes, and PageRank `atlas`). Blocking `--with-embeddings` (symbol + `DocChunk` PQ-HNSW vectors) takes `16m41s` on `Lite`, so use `--background-quality` for repos `>~1k` files. See [`BENCHMARK_V040_REPORT.md`](./BENCHMARK_V040_REPORT.md) and [`NANO_V5_UPGRADE_BENCHMARK_REPORT.md`](./NANO_V5_UPGRADE_BENCHMARK_REPORT.md) for full measurements.
- **Engine-side FRs & upgrade tracking.** Historical `3.x` bottlenecks live in [`ENGINE_FRS_FROM_CODEKB_2026-05-26.md`](./ENGINE_FRS_FROM_CODEKB_2026-05-26.md); current `v0.4.0` / Nano `5.3.1` benchmarks live in [`BENCHMARK_V040_REPORT.md`](./BENCHMARK_V040_REPORT.md).

Use the plugin when the cross-modal / time-travel / catastrophe-prevention / answer-grounding value matters. The aggregate token win on broad workloads (−37 % on Full) is a bonus; the per-answer quality lift is the durable value.

## Install

### Step 1 — install or run `heliosdb-codekb-mcp`

**Quickest via npm (`npx`, zero `postinstall` scripts — works with `--ignore-scripts`):**

```bash
npx -y @heliosdb/codekb-mcp --version
```

**Or install from crates.io via Cargo:**

```bash
cargo install heliosdb-codekb-mcp
# binary lands at ~/.cargo/bin/heliosdb-codekb-mcp
```

Current release:
**[`0.5.0`](https://crates.io/crates/heliosdb-codekb-mcp)** (targeting
`heliosdb-nano 5.3.1`, published on crates.io, npm `@heliosdb/codekb-mcp`,
Official MCP Registry `io.github.HeliosDatabase/heliosdb-codekb-mcp`,
GitHub Releases, and `ghcr.io/heliosdatabase/heliosdb-codekb-mcp`).
Default features (`native-binary-docs`, `code-embed`, `wrappers-semantic`)
require **Rust >= 1.92**; on older toolchains, RHEL 8 / glibc `<= 2.28`,
or **macOS Intel (`x86_64-apple-darwin`)** — where upstream `ort-sys`
omits prebuilt ONNX binaries — build with
`--no-default-features --features native-binary-docs,wrappers-semantic`
(Apple Silicon `aarch64-apple-darwin` includes full ONNX `code-embed`).
First build pulls `heliosdb-nano` and takes several minutes; subsequent
updates are cached.

<details>
<summary>Alternative: pre-built binary</summary>

Stripped binaries and `.sha256` checksums are attached to the `v0.5.0`
GitHub Release for `linux-x86_64`, `linux-x86_64-manylinux_2_28`
(verified `max GLIBC <= 2.28` for RHEL 8+ / AlmaLinux 8+ / Oracle Linux 8+),
`linux-aarch64`, `macos-aarch64` (Apple Silicon with ONNX `code-embed`),
and `macos-x86_64` (Intel Mac; `linux-x86_64-manylinux_2_28` and
`macos-x86_64` omit `code-embed` due to glibc/upstream `ort-sys` limits
and use BM25 + lexical ranking):

```bash
curl -L \
  https://github.com/HeliosDatabase/HeliosDB-CodeKB-MCP/releases/download/v0.5.0/heliosdb-codekb-mcp-linux-x86_64 \
  -o ~/.local/bin/heliosdb-codekb-mcp
chmod +x ~/.local/bin/heliosdb-codekb-mcp
# Optional but recommended: verify against the release .sha256 asset
curl -sL https://github.com/HeliosDatabase/HeliosDB-CodeKB-MCP/releases/download/v0.5.0/heliosdb-codekb-mcp-linux-x86_64.sha256
```

</details>

<details>
<summary>Alternative: container image (GHCR)</summary>

Multi-arch images (`linux/amd64`, `linux/arm64`) are published at
`ghcr.io/heliosdatabase/heliosdb-codekb-mcp`:

```bash
# HTTP daemon bound to host loopback, mounting your repo read-only and persisting the KB in /data:
docker run -d --name helios-codekb \
  -p 127.0.0.1:8765:8765 \
  -v /abs/path/to/your/project:/workspace:ro \
  -v helios-codekb:/data \
  -e HELIOS_AUTO_INGEST=1 \
  ghcr.io/heliosdatabase/heliosdb-codekb-mcp:0.5.0

# Or run stdio MCP directly against a pre-indexed /data volume:
docker run --rm -i \
  -v /abs/path/to/your/project:/workspace:ro \
  -v helios-codekb:/data \
  ghcr.io/heliosdatabase/heliosdb-codekb-mcp:0.5.0 serve
```

</details>

<details>
<summary>Alternative: build from source</summary>

```bash
git clone https://github.com/HeliosDatabase/HeliosDB-CodeKB-MCP
cd heliosdb-codekb-mcp
cargo build --release
# Or without in-process ONNX embeddings:
# cargo build --release --no-default-features --features native-binary-docs,wrappers-semantic
# binary: ./target/release/heliosdb-codekb-mcp
```

</details>

### Step 2 — index your project

Once per source-tree you want indexed:

```bash
heliosdb-codekb-mcp init --source /abs/path/to/your/project \
  --mode co-located --ingest
```

`co-located` puts the KB at `<project>/.helios-kb` (auto-gitignored).
See [KB-location modes](#kb-location-modes) for `global` / `hybrid`.

### Step 3 — wire it into your agent

The binary is now ready. Pick your agent below.

This repository also ships ready-to-merge templates under
[`install/`](./install/) for the `/home/app/Helios` portfolio KB:
`install/claude-code.mcp.json` and `install/codex.config.toml`.

#### Start the local MCP daemon

Run one server per KB and keep it running for all local agents:

```bash
heliosdb-codekb-mcp serve --source /abs/path/to/your/project \
  --http 127.0.0.1:8765 --wrapper-cache-size 128
```

The HTTP transport refuses non-loopback binds by default. To expose it
outside the machine, set `HELIOS_ALLOW_NON_LOOPBACK_HTTP=1`
intentionally and only on a trusted network.

#### Claude Code (`claude-code`)

**Per-project `.mcp.json`**:

```json
{
  "mcpServers": {
    "helios": {
      "type": "http",
      "url": "http://127.0.0.1:8765/"
    }
  }
}
```

By default (`mega_tool = false`), the server advertises **16 discrete
orthogonal tools** — the 10 CodeKB tools (`search_code_hybrid`,
`search_graph_context`, `lookup_file_or_doc`, `get_symbol_definition`,
`find_symbol_references`, `get_call_hierarchy`, `diff_ast`,
`index_repository`, `refresh_git_changes`, `get_kb_status`) plus the
6 Context Mode tools (`run_sandbox`, `batch_execute`, `index_content`,
`search_context`, `resume_session`, `get_context_stats`) — and **4 MCP
resources** (`helios://atlas`, `helios://doc-drift`,
`helios://session-state`, `helios://context-stats`) with strict JSON Schema
2020-12 `inputSchema`/`outputSchema` and MCP annotations. Pass
`--profile codekb` to expose only the 10 static CodeKB tools, or
`--legacy-compact-tool` (`--mega-tool`) for the single `helios(action, args)`
dispatcher.

#### Default 16-tool MCP surface

| Tool | Purpose | Read-only |
|---|---|---|
| `search_code_hybrid` | BM25 + PQ-HNSW semantic code/symbol search | Yes |
| `search_graph_context` | Multi-hop GraphRAG / dependency context retrieval | Yes |
| `lookup_file_or_doc` | Exact file/line slice, doc outline, or Markdown/PDF section | Yes |
| `get_symbol_definition` | AST/LSP jump-to-definition by symbol name/path | Yes |
| `find_symbol_references` | AST/LSP workspace symbol references | Yes |
| `get_call_hierarchy` | Incoming/outgoing callers & callees graph | Yes |
| `diff_ast` | Structural AST diff between commits/branches/files | Yes |
| `index_repository` | Index or re-index workspace directory (path-boundary checked) | No |
| `refresh_git_changes` | Incremental git-diff delta re-index (path-boundary checked) | No |
| `get_kb_status` | KB health, indexed file/symbol counts, Nano `5.3.1` & cache stats | Yes |
| `run_sandbox` | Workspace-confined script/command runner; auto-indexes `> 16 KiB` outputs | No |
| `batch_execute` | Multi-command runner under one shared deadline with deduped queries | No |
| `index_content` | Losslessly indexes pasted text, HTML, JSON arrays, or SSRF-safe URLs | No |
| `search_context` | BM25, JSON-row, timeline, card, or ordered byte read-back over Context Store | Yes |
| `resume_session` | Restores oversized `<codekb_session_state>` items by `#seq` pointer | Yes |
| `get_context_stats` | Per-project raw vs returned bytes, savings %, sources, and lost bets | Yes |

#### Choosing your MCP tool surface

Both `initialize` and `server/discover` automatically emit surface-aware `instructions` matching the active mode:

| Surface | Flag / config | Best for |
| --- | --- | --- |
| **`discrete`** *(default)* | *(none)* or `--profile discrete` (16 tools + 4 resources) | Full CodeKB + Context Mode with strict JSON Schema 2020-12 clients and MCP registries |
| **`codekb`** | `--profile codekb` (10 tools + 2 resources) | Static CodeKB-only surface when you don't want sandbox/context tools |
| **Legacy compact** | `--legacy-compact-tool` (`--mega-tool`, 1 tool) | Small/local models (`7B–32B`); exposes both CodeKB and Context actions (`1,381 B` baseline in `v0.4.1`) |
| **`standard` / `minimal` / `full`** | `--profile <name>` | Per-tool schemas for `helios_*` wrappers plus optional engine LSP/SQL/branch tools |

See [Agent Integration & Tool Surfaces](./docs/guides/agent-integration-and-surfaces.md) for client snippets and tuning (`--max-tool-result-bytes 3072` cuts `5`-call `mega` wire payload by `-59.5%`).

**As a Claude Code plugin** (gets you the `/codekb-setup`,
`/codekb-ingest`, `/codekb-status` slash commands + the
`codekb-pro-features` skill on top of the MCP server):

```bash
# One-time install from the repo's plugin manifest
claude --plugin-dir /abs/path/to/heliosdb-codekb-mcp
```

Or, after a plugin marketplace publish:
`/plugin install heliosdb-codekb-mcp`. First run `/codekb-setup`
walks through binary install / embeddings / ingest in one flow.

#### OpenAI CODEX (`codex` CLI)

Add the server to `~/.codex/config.toml`:

```toml
[mcp_servers.helios]
url = "http://127.0.0.1:8765/"
```

To switch projects, run a different loopback port and add another named
server (`helios-foo`, `helios-bar`, …). Verify the server is registered
with:

```bash
codex --print mcp_servers
```

Then start a session as usual; the `helios(action, args)` tool should
appear in the tool list. If CODEX reports the server is unreachable,
run:

```bash
heliosdb-codekb-mcp doctor --source /abs/path/to/your/project \
  --mcp-url http://127.0.0.1:8765
```

#### Cursor / Continue / other MCP clients

```bash
heliosdb-codekb-mcp serve --source /abs/path \
  --http 127.0.0.1:8765 --wrapper-cache-size 128
```

Then point the client at:

| Route               | Method              | Purpose                                      |
|---------------------|---------------------|----------------------------------------------|
| `POST /`            | JSON-RPC 2.0        | Standard MCP `2026-07-28` request channel    |
| `POST /mcp`         | JSON-RPC 2.0        | MCP Streamable HTTP POST endpoint            |
| `GET /mcp`, `DELETE /mcp` | `405` (`Allow: POST`) | Stateless HTTP 405 enforcement           |
| `GET /ws`           | WebSocket upgrade   | Bidirectional JSON-RPC stream                |
| `GET /sse`          | Server-sent events  | Progress notifications                       |
| `GET /info`         | JSON                | One-shot discovery + cache stats             |
| `GET /health`       | JSON                | Liveness probe (`status`, `nano_version`)    |

The HTTP gateway supports MCP `2026-07-28` (`server/discover`, `params._meta`,
`resultType: "complete"`, deterministic `ttlMs`/`cacheScope`, and
`MCP-Protocol-Version`/`Mcp-Method`/`Mcp-Name` consistency checks returning
JSON-RPC `-32020`) and honours `--legacy-compact-tool` (`--mega-tool`),
`--no-mega-tool`, `--profile`, `--strip-tool-descriptions`,
`--wrapper-cache-size`, and `--max-tool-result-bytes` identically to stdio.

### Step 4 — verify

```bash
heliosdb-codekb-mcp status --source /abs/path/to/your/project
```

You should see `kb-on-disk : exists` and a non-zero row count. Since `0.3.0+`
(`0.5.0` current), `status --source <path> [--branch auto]` opens the KB read-only
(`open_read_only`) so you can inspect live row counts, CoW branches, and vector-index
metadata even while `serve --http` is running. If `status` reports an interrupted
ingest, just re-run `heliosdb-codekb-mcp ingest --source <path>` — the checkpoint
resumes from the last completed phase.

## What it is

Three things at once:

1. **A user-level config tool.** Run `init --source <PATH> --mode
   <co-located|global|hybrid>` once per source-directory you want
   indexed.  The choice persists in
   `${XDG_CONFIG_HOME:-~/.config}/heliosdb-codekb-mcp/config.toml`.
2. **A KB resolver.** Given a source path, finds the right KB
   directory using the persisted config (with longest-prefix match
   for hybrid setups that span multiple sub-trees).
3. **The local MCP server.** `serve --source <PATH>` opens an
   `EmbeddedDatabase` rooted at that source's KB. Prefer
   `--http 127.0.0.1:<port>` for Claude Code/Codex multi-session use;
   stdio remains available as a fallback. Most query tools
   (`helios_lsp_*`, `helios_graphrag_search`, `helios_ast_diff`, …)
   come from the engine library, while this binary owns config,
   transport, compact wrappers, and answer-card shaping.

## KB-location modes

| Mode         | Where the KB lives                                       | Use when                                    |
|--------------|----------------------------------------------------------|---------------------------------------------|
| `co-located` | `<source>/.helios-kb` (auto-added to `.gitignore`)       | Single repo, KB travels with the code.       |
| `global`     | `${XDG_DATA_HOME}/helios-kb/<slug>` (slug = source path) | Many independent projects on one machine.   |
| `hybrid`     | An explicit `--kb <PATH>` you can register many sources to | Multi-repo aggregate (e.g. `~/Helios/*`).   |

## Document ingestion (default tier — no Docling)

Out of the box, ingestion uses pure-Rust crates.  Single static
binary, no Python, no Docker.  Covers ~80% of real-world content:

| Format                                | Backend                  |
|---------------------------------------|--------------------------|
| `.rs` / `.py` / `.ts` / `.tsx` / `.js` / `.go` / `.sql` / `.sh` / `.bash` / `.zsh` | tree-sitter via the engine's `code-graph` |
| `.md` / `.txt`                         | tree-sitter Markdown / generic text |
| `.pdf` (born-digital)                  | [`pdf-extract`](https://crates.io/crates/pdf-extract) |
| `.docx`                                | [`docx-rs`](https://crates.io/crates/docx-rs) |
| `.xlsx`                                | [`calamine`](https://crates.io/crates/calamine) |

## Document ingestion (`--features docling`)

Build with `--features docling` and the binary additionally routes:

| Format                              | Backend (via engine `graph_rag::ingest_*`) |
|-------------------------------------|--------------------------------------------|
| Scanned / OCR-required PDFs         | Docling layout + OCR                       |
| Multi-column scientific PDFs        | Docling table & formula extraction         |
| `.pptx` / complex Office            | Docling Office pipeline                    |
| Audio (`.mp3` / `.wav` / `.m4a`)    | Docling Whisper-pipeline                   |
| Images (`.png` / `.jpg` / `.tiff`)  | Docling OCR                                |

This tier requires a `docling-serve` HTTP endpoint to be running
(host-managed, or via the `helios-code-graph` plugin's bundled
compose stack).

## Day-2 operations

After Install:

```bash
# Refresh the KB after meaningful source changes
heliosdb-codekb-mcp ingest --source /abs/path/to/your/project

# Incremental refresh for modified/untracked git files or explicit paths (0.3.0+)
heliosdb-codekb-mcp ingest --source /abs/path/to/your/project --git-changed
heliosdb-codekb-mcp ingest --source /abs/path/to/your/project \
    --only-paths src/wrappers.rs,src/ingest.rs

# Zero-copy Git worktree CoW branch overlay (0.4.0+)
heliosdb-codekb-mcp ingest --source /abs/path/to/git/worktree --branch auto --git-changed

# Inspect / diagnose / drift / AGENTS.md
heliosdb-codekb-mcp status                              # global summary
heliosdb-codekb-mcp status --source /abs/path [--branch auto]
heliosdb-codekb-mcp status --source /abs/path \
    --mcp-url http://127.0.0.1:8765                     # live cache stats (HTTP mode)
heliosdb-codekb-mcp doctor --source /abs/path --hygiene \
    --mcp-url http://127.0.0.1:8765                     # config, lock holders, corpus hygiene, HTTP probe
heliosdb-codekb-mcp emit-agents-md --source /abs/path --out AGENTS.md
heliosdb-codekb-mcp drift --source /abs/path --fail-on-drift
heliosdb-codekb-mcp config show                         # raw TOML config

# Re-ingest with LLM distillation (one-sentence symbol summaries via
# a self-hosted Ollama / qwen3-coder endpoint). Opt-in; slow first
# pass, incremental after.
heliosdb-codekb-mcp ingest --source /abs/path \
    --with-llm-distill \
    --llm-distill-endpoint http://ollama:11434 \
    --llm-distill-model qwen3-coder:30b \
    --llm-distill-batch-size 8
```

## Flagship `v0.4.0` Workflows (Quick Start)

### Prose, Runbook KBs & Multilingual Search
- Honors `.gitignore` outside Git repos (`require_git(false)`) and `.heliosignore`; skips lockfiles and structured data blobs `> 64 KiB` unless `--include-data-files` is set.
- Strips leading YAML frontmatter into inherited `doc_meta` on every chunk; supports bounded `content_mode` (`frontmatter` | `excerpt` | `metadata_only` | `full`) and `line_range`.
- Use `--embed-model multilingual-e5-small` for non-English/mixed docs (pinned to `${XDG_CACHE_HOME:-~/.cache}/heliosdb-codekb-mcp/models`). → [Full guide](./docs/guides/prose-and-runbook-kbs.md)

### KB Atlas, Operational Artifacts & `AGENTS.md`
- Extracts scripts, playbooks, CLI flags, and Markdown links into `Artifact` nodes (`REFERENCES_ARTIFACT`, `DOC_LINKS_TO`) for 1-call reverse fan-out, and computes a unified PageRank KB `atlas`.
- Materialize a turn-1 navigation block idempotently into `AGENTS.md`: `heliosdb-codekb-mcp emit-agents-md --source /abs/path --out AGENTS.md`. → [Full guide](./docs/guides/atlas-artifacts-and-agents-md.md)

### Stale-Doc Drift Detection in CI
- Bind separate code/script repos (including `.sh`/`.bash`/`.zsh` via `tree-sitter-bash`) and runbook exports in `--mode hybrid`, then gate PRs with `heliosdb-codekb-mcp drift --kb /abs/path/to/shared-kb --json --fail-on-drift`. → [Full guide](./docs/guides/doc-drift-and-ci.md)

### Zero-Copy Git Worktree CoW Branches
- Layer a linked `git worktree` onto a lightweight Nano `5.3.1` CoW branch inside the primary repo's `.helios-kb`: `heliosdb-codekb-mcp ingest --source /path/to/worktree --branch auto --git-changed`.
- Query any branch via `branch="..."` or run zero-checkout cross-branch `diff_ast(branch_a="main", branch_b="feat_wt")`. → [Full guide](./docs/guides/git-worktree-branches.md)

## Ingest tiers

Three knobs, picked at `init --ingest` or `ingest` time, scaling
quality vs. wall time (baseline pilot times below are from
`~/Helios/Nano`, 666 files / 18 k symbols / 115 k refs on `0.2.x`;
see [BENCHMARK_V040_REPORT.md](./BENCHMARK_V040_REPORT.md) and
[NANO_V5_UPGRADE_BENCHMARK_REPORT.md](./NANO_V5_UPGRADE_BENCHMARK_REPORT.md)
for `0.4.0` / Nano `5.3.1` and `0.3.0` / Nano `5.0.0` numbers on `Lite`):

| Tier                       | Flag                    | Pilot wall   | What lights up                                  |
|----------------------------|-------------------------|--------------|-------------------------------------------------|
| **fast** (default)         | *(none)*                | **26 s**     | BM25 + hop-distance ranking on `helios_graphrag_search` (and lexical fallback on `helios_semantic_filter`) |
| **quality** (blocking)     | `--with-embeddings`     | 3 m 15 s     | Adds in-process FastEmbedder body vectors + persistent PQ-HNSW index (`--vector-compression auto\|pq\|none`) for `helios_semantic_filter` and paraphrase queries |
| **background-quality**     | `--background-quality`  | **26 s parent** + ~2 m 50 s detached child | User-wait stays at 26 s; paraphrase quality lifts when the child finishes |

Recommended for repos `>~1 000 files`: `--background-quality`.
Track via `status --source X` ("quality phase : running pid X" →
"complete — took Y").

## Resume on interrupt

`ingest` writes `<kb_dir>/.ingest-state.json` at each phase
transition (`walk → code_index → graph_rag`).  If a process is
killed mid-flight (Ctrl-C, OOM, reboot), the next `ingest` reads
the file at startup and skips already-completed phases — the
walk is skipped if `phase >= code_index`.  Per-file resume *inside*
`code_index` is the engine's content-hash gate.  Cleared on
successful completion; surfaced by `status --source X` as
`ingest resume : interrupted at phase = ...` until then.

## Generated-file skip

Two layers, both honoured during the walk:

- **`@generated` content-marker scan** of the first 4 KiB
  (Facebook / Google / Bazel / Go convention).
- **`<root>/.gitattributes` linguist-generated globs** —
  patterns flagged with `linguist-generated`,
  `linguist-generated=true`, or `linguist-generated=set` are
  matched against relative paths and skipped.  Long-tail
  coverage of generated files (`*.pb.rs`, `codegen/**`,
  vendored bundles) that don't carry an in-file marker.

## CLI surface

```text
heliosdb-codekb-mcp <SUBCOMMAND>

  init     --source PATH [--mode co-located|global|hybrid] [--kb PATH]
           [--ingest] [--include-binary-docs BOOL]
           [--force] [--durable-writes]
           [--with-embeddings] [--background-quality]
           [--embed-model PRESET] [--vector-compression auto|pq|none]
           [--include-data-files] [--max-data-file-bytes N]
           [--with-llm-distill] [--llm-distill-* ...]
           [--skip-linker] [--skip-cross-file-resolve]
           [--skip-code-refs] [--skip-code-graph]

  ingest   --source PATH [--kb PATH] [--branch NAME|auto] [--from-branch NAME] [--reset-branch]
           [--include-binary-docs BOOL] [--force] [--durable-writes]
           [--with-embeddings] [--background-quality]
           [--embed-model PRESET] [--vector-compression auto|pq|none]
           [--include-data-files] [--max-data-file-bytes N]
           [--only-paths PATH,...] [--git-changed] [--git-base REF]
           [--with-llm-distill] [--llm-distill-* ...]
           [--skip-linker] [--skip-cross-file-resolve]
           [--skip-code-refs] [--skip-code-graph]

  serve    --source PATH [--http <ADDR>] [--max-tool-result-bytes N]
           [--profile discrete|codekb|minimal|standard|full]
           [--strip-tool-descriptions MODE]
           [--legacy-compact-tool | --mega-tool | --no-mega-tool]
           [--wrapper-cache-size N]

  status   [--source PATH] [--branch NAME|auto] [--mcp-url <URL>]

  doctor   [--source PATH] [--branch NAME|auto] [--hygiene] [--mcp-url <URL>] [--json]

  setup    [--agents LIST] [--source PATH] [--http-url <URL>]
           [--no-hooks] [--dry-run] [--remove] [--yes]

  hook     --agent claude-code|codex|gemini [--tool-prefix PREFIX] [--context-dir DIR]

  context  stats | search | resume | purge

  emit-agents-md [--source PATH] [--kb PATH] [--branch NAME|auto] [--out FILE]

  drift    [--source PATH] [--kb PATH] [--branch NAME|auto] [--limit N] [--path-prefix P] [--json] [--fail-on-drift]

  config   show | set-default-mode <MODE> | path |
           set-serve [--profile PROFILE] [--strip-tool-descriptions MODE]
                     [--legacy-compact-tool | --mega-tool | --no-mega-tool]
                     [--wrapper-cache-size N]
```

## Why a separate binary

HeliosDB-Nano is a generic database; baking one specific MCP
transport into its binary would adapt the engine to one consumer.
This crate keeps that boundary clean: the engine stays generic and
publishable to crates.io for any downstream consumer; this binary
holds the MCP packaging, transport, and per-source KB-location
ergonomics.

## MCP Registry

- MCP Registry name: `mcp-name: io.github.HeliosDatabase/heliosdb-codekb-mcp`

## License

Apache-2.0 — see [LICENSE](LICENSE).
