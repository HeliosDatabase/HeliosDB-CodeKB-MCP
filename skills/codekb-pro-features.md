---
name: codekb-pro-features
description: Power-user features exposed by the heliosdb-codekb MCP server — time-travel, branch queries, AST diff, HTTP transport, hybrid search, cross-modal MENTIONS. Use when the user asks about historical code state, comparing branches, diffing implementations, or needs a non-stdio MCP transport.
---

The heliosdb-codekb MCP server inherits its tool surface from **HeliosDB-Nano** (a PostgreSQL-compatible embedded DB with vector + graph + time-travel). Most users never realise the engine gives them more than tree-sitter / file-grep would. Surface these when relevant.

## Time-travel: "what did this look like before?"

The engine indexes content under a logical time/branch axis. Tools that accept time-travel parameters can answer "show me the implementation of `foo` as it was at commit X / on branch Y / before date Z".

Available via:

- `heliosdb_query` with `WITH CONTEXT (… AS OF NOW … )` — explicit SQL.
- `heliosdb_time_travel` — direct MCP tool. Parameters include `as_of_timestamp` and `branch`.
- `heliosdb_branch_list` / `heliosdb_branch_diff` (`branch_list` / `branch_diff` in mega-tool mode), plus optional `branch` parameter on plugin wrappers, `helios_lsp_*`, and `helios_graphrag_search`.

**Typical worktree / branch pattern:** Run `heliosdb-codekb-mcp ingest --source <worktree_path> --branch auto --git-changed` to index branch deltas into a zero-copy HeliosDB-Nano CoW branch over your existing `.helios-kb`, then query `branch="feature_wt"` or compare `helios(action="git_summary", args={"branch_a": "main", "branch_b": "feature_wt"})` / `helios_ast_diff(path=..., at_a={"branch": "main"}, at_b={"branch": "feature_wt"})`. Far smaller token footprint than `git diff` because it returns *typed AST deltas*, not raw lines.

## AST diff (cross-branch or cross-commit)

`helios_ast_diff` returns symbol-level adds / removes / signature-changes between two versions, not raw text diff. For agents auditing API drift this is dramatically cheaper than reading both file versions.

## Hybrid search (BM25 + vector + graph)

- `helios_graphrag_search` — seed (BM25 or vector) → BFS expand over the typed graph (`PART_OF`, `MENTIONS`, `CALLS`, `REFERENCES`) → return the smallest matching subgraph.
- `heliosdb_hybrid_search` — direct BM25 + HNSW fusion on a user table; useful when querying ingested doc text directly.
- `heliosdb_bm25_index` — create a BM25 index on any text column (e.g. a project's `CHANGELOG` ingested into the `docs` table).

## Cross-modal MENTIONS

The plugin's post-ingest linker emits `MENTIONS` edges from doc text nodes to `_hdb_code_symbols`. A `helios_graphrag_search "FastEmbedder"` traverses both halves in one round trip — agent gets the README section AND the symbol back, not two queries' worth of context.

## Transport modes

Default plugin install should use a loopback HTTP daemon (one server per KB). That lets Claude Code, Codex, Cursor, and other local clients share a warm embedded process and avoids multiple stdio sessions trying to open the same KB lock. Run:

```bash
heliosdb-codekb-mcp serve --source <path> --http 127.0.0.1:8765 --wrapper-cache-size 128
```

and any MCP-aware client can hit `POST /`, `GET /ws`, `GET /sse`, or `GET /info` (cache stats). The plugin's `/codekb-status --mcp-url …` reads `/info`; `heliosdb-codekb-mcp doctor --source <path> --mcp-url …` diagnoses config, HTTP reachability, and KB lock holders.

## Tuning knobs worth knowing

- `--durable-writes` on `ingest`: switch to `WalSyncModeConfig::Sync` (fsync per write). Default is `Async` since the KB is regenerable from source. Mention only if user explicitly asks for crash-safe ingest.
- Result cache (engine-side per-process LRU): `read-only` tools like `helios_lsp_*` and `helios_graphrag_search` are auto-cached. Repeated identical calls cost zero engine work. Hit rate is visible via `/codekb-status --mcp-url …`.

## Compression-mode tool mapping (Phase 1)

The plugin ships compact **wrapper tools** that compose engine library calls into one distilled response. They are smaller-by-design than the equivalent engine-primitive sequence. The agent should prefer them when one applies:

| Question shape | Prefer this wrapper | Instead of |
|---|---|---|
| General repository question | `helios(action="ask", args={"question":"..."})` or `helios_ask(question="...")` | model-selected Read/Grep loops |
| "Describe the architecture" / KB orientation | `helios(action="atlas")` or `helios_repo_summary(detail="file_index")` | walking `Read` over many files |
| Exact file/path question ("show README.md", "where is Cargo.toml") | `helios(action="file_lookup", args={"path":"README.md","content_mode":"excerpt"})` | broad GraphRAG search or full-file Read |
| Exact doc / frontmatter / section query | `helios(action="doc_lookup", args={"path":"docs/foo.md","content_mode":"frontmatter"})` | full-file `Read` just to inspect metadata |
| Doc question ("where do the docs cover X") | `helios(action="ask", args={"question":"X"})` or `helios_outline_first(query="X")` → `helios_doc_drill(section_id)` | unchunked large text dumps |
| "Where is `X` defined / who calls it" | `helios_symbol_card(qualified_name="X")` | `Read` + `Grep` loop or `helios_lsp_definition` + `helios_lsp_references` separately |
| Stale runbook / doc drift check | `helios(action="doc_drift")` or `heliosdb-codekb-mcp drift --source <path>` | manual timestamp cross-checks |
| Diff / refactor audit ("what changed between A and B") | `helios_git_summary(commit_a, commit_b)` or `helios(action="git_summary", args={"branch_a":"main","branch_b":"feat"})` | `Bash(git diff)` |

`helios_semantic_filter` and persistent vector search (`wrappers-semantic` + `code-embed`) are enabled in default builds (`bge-small-en-v1.5`, with `--embed-model multilingual-e5-small` for non-English KBs). Use `heliosdb-codekb-mcp doctor --source <path> --hygiene` to audit model language fit and corpus hygiene, or `emit-agents-md` to materialize an `AGENTS.md` routing block.

Each wrapper is gated by the active `--profile`. The default compact mode advertises one `helios(action,args)` gateway; explicit `standard` profile advertises wrappers plus a curated read-only engine subset; `minimal` drops the engine LSP/branch tools entirely; `full` is pass-through.

**Falling back:** if a wrapper returns `{"status": "not_found"}` or `{"status": "cards_not_built"}`, drop down to the engine-primitive tools (`helios_lsp_*`, `helios_graphrag_search`). The wrappers degrade gracefully — they never block a question.

## What this plugin is NOT

- **Not a code formatter / linter.** No `helios_format` / `helios_lint`. Use language-native tools.
- **Not auto-re-indexing.** The plugin only re-ingests when the user runs `/codekb-ingest`. Suggest this after meaningful changes.
- **Not a shared network service by default.** HTTP binds are loopback-only unless the operator explicitly sets `HELIOS_ALLOW_NON_LOOPBACK_HTTP=1`.
