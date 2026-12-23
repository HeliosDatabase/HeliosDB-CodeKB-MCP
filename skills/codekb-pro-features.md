---
name: codekb-pro-features
description: Power-user features exposed by heliosdb-codekb-mcp v0.4.0 — inherited YAML frontmatter doc_meta, bounded content_mode/line_range, cross-modal Artifact/DOC_LINKS_TO/MENTIONS edges, KB atlas, doc_drift, zero-copy Git worktree CoW branches, AST diff, and HTTP transport. Use when guiding agents or configuring code+docs KBs.
---

`heliosdb-codekb-mcp` v0.4.0 embeds **HeliosDB-Nano 5.3.1** (SQL + BM25 + PQ-HNSW vector + typed graph + copy-on-write branching) and serves MCP `2026-07-28` with automatic surface-aware `instructions` on `initialize` and `server/discover`.

## Default 10 discrete MCP tools (`discrete`)

Prefer these exact tools on the default server surface:

| Task | Tool & key parameters |
|---|---|
| Conceptual / hybrid symbol search | `search_code_hybrid(query="...", lang?, kind?, path_glob?, branch?)` |
| Broad architecture / prose / cross-modal context | `search_graph_context(seed_text="...", hops=1..2, max_chunks_per_doc=2, edge_kinds?, branch?)` |
| Operational artifact reverse fan-out | `search_graph_context(seed_text="exacc_adhoc_cmd.yml", seed_kinds=["Artifact"], edge_kinds=["REFERENCES_ARTIFACT", "DOC_LINKS_TO"])` |
| YAML frontmatter check (`id`, `source_url`, `updated_at`) | `lookup_file_or_doc(path="runbooks/x.md", content_mode="frontmatter")` |
| Metadata-only stat check (no body) | `lookup_file_or_doc(path="src/x.rs", content_mode="metadata_only")` |
| Exact line slice / bounded excerpt | `lookup_file_or_doc(path="src/x.rs", content_mode="excerpt", line_range=[10, 60])` |
| Symbol definition / references / call tree | `get_symbol_definition`, `find_symbol_references`, `get_call_hierarchy(direction="incoming\|outgoing")` |
| Structural AST diff across branches/commits | `diff_ast(path?, branch_a="main", branch_b="feat_wt")` |
| Refresh worktree changes or inspect branches | `refresh_git_changes(branch?)`, `index_repository(path?, branch?)`, `get_kb_status(include_branches=true)` |

## Legacy compact / standard wrapper tools (`--legacy-compact-tool` or `--profile standard`)

When started with `--legacy-compact-tool` (alias `--mega-tool`) or `--profile standard`, the server exposes high-level router/orientation wrappers:

| Question shape | Action (`helios(action, args)`) or `helios_*` tool |
|---|---|
| General repository or runbook question | `helios(action="ask", args={"question": "...", "max_chunks_per_doc": 2})` |
| KB orientation (hub docs, shared artifacts, clusters) | `helios(action="atlas", args={"section": "all", "limit": 12})` |
| YAML frontmatter / bounded doc slice | `helios(action="doc_lookup", args={"path": "docs/x.md", "content_mode": "frontmatter"\|"excerpt", "line_range": [12, 40]})` |
| Stale runbook / doc drift check | `helios(action="doc_drift", args={"limit": 25, "path_prefix": "runbooks/"})` |
| Symbol signature + callers + callees | `helios_symbol_card(qualified_name="X")` |
| Semantic symbol search | `helios(action="semantic_filter", args={"query": "..."})` |
| Cross-branch / commit structural diff | `helios(action="git_summary", args={"branch_a": "main", "branch_b": "feat_wt"})` |
| Raw database branch inspection | `helios(action="branch_list")`, `helios(action="branch_diff", args={"source": "main", "target": "feat_wt"})` |

## Zero-copy Git worktree & CoW branches

Index changes on a linked `git worktree` without duplicating `.helios-kb`:

```bash
heliosdb-codekb-mcp ingest --source <worktree_path> --branch auto --git-changed
```

Linked worktrees resolve the primary repository KB automatically via `git rev-parse --git-common-dir`, sanitize the branch name (e.g., `feature/wt` → `feature_wt`), and layer only changed files onto a CoW branch. Query with `branch="feature_wt"` or compare via `diff_ast(branch_a="main", branch_b="feature_wt")`.

## Prose, runbooks, drift & hygiene

- **Non-Git folders & `.heliosignore`:** `.gitignore` is honored outside `.git` (`require_git(false)`); `.heliosignore` adds KB-specific exclusions.
- **Data-blob guard:** Lockfiles and `.json`/`.jsonl`/`.csv`/`.xml` blobs `> 64 KiB` are skipped unless `--include-data-files` or `--max-data-file-bytes N` is passed.
- **Inherited frontmatter & breadcrumbs:** Leading YAML frontmatter is stripped from chunk vectors and attached as `doc_meta` on every chunk; chunks carry `[Title | Heading Path | artifacts: ...]` prefixes deterministically.
- **Multilingual ONNX:** Default is `bge-small-en-v1.5`; pass `--embed-model multilingual-e5-small` for non-English/mixed docs (pinned to `${XDG_CACHE_HOME:-~/.cache}/heliosdb-codekb-mcp/models`).
- **Native shell AST:** `.sh`, `.bash`, and `.zsh` scripts are parsed with `tree-sitter-bash` and bind to Markdown `Artifact` edges in `--mode hybrid` KBs.
- **CLI helpers:**
  - `heliosdb-codekb-mcp emit-agents-md --source <path> --out AGENTS.md` (idempotent managed atlas block)
  - `heliosdb-codekb-mcp drift --source <path> --json --fail-on-drift` (CI stale-doc gate)
  - `heliosdb-codekb-mcp doctor --source <path> --hygiene` (blob skew, language/embedder fit, zero cross-doc edges, stray `.fastembed_cache`)

## Transport & tuning

Run one warm loopback HTTP daemon per KB so local clients share one embedded database and LRU cache:

```bash
heliosdb-codekb-mcp serve --source <path> --http 127.0.0.1:8765 --wrapper-cache-size 128 --max-tool-result-bytes 3072
```

- Routes: `POST /`, `POST /mcp`, `GET /ws`, `GET /sse`, `GET /info`, `GET /health` (`GET`/`DELETE /mcp` return `405 Allow: POST`).
- Non-loopback binds are refused unless `HELIOS_ALLOW_NON_LOOPBACK_HTTP=1` is set intentionally.
- `--max-tool-result-bytes 3072` keeps local 30B-class model contexts lean when callers request full excerpts.

## What this plugin is NOT

- **Not a formatter / linter.** Use language-native tools.
- **Not auto-re-indexing.** Re-ingest with `/codekb-ingest`, `refresh_git_changes`, or `ingest --branch auto --git-changed` after material edits.
- **Not a shared network service by default.** Loopback-only unless explicitly opted out.
