# Agent Integration & MCP Tool Surfaces

`heliosdb-codekb-mcp` v0.4.0 supports **MCP `2026-07-28`** (plus backward negotiation for `2025-11-25`, `2025-06-18`, and `2025-03-26`) and automatically sends **surface-aware `instructions`** in both `initialize` and `server/discover` so newly connected agents immediately discover `content_mode`, `line_range`, `max_chunks_per_doc`, cross-modal edges, CoW `branch` arguments, and CLI helpers without extra prompting.

## Choosing an MCP tool surface

| Surface | CLI flag / config | Tools advertised | Best for |
|---|---|---|---|
| **`discrete`** *(default)* | *(none)* or `--profile discrete` | **10** orthogonal `verb_noun` tools (`search_code_hybrid`, `search_graph_context`, `lookup_file_or_doc`, `get_symbol_definition`, `find_symbol_references`, `get_call_hierarchy`, `diff_ast`, `index_repository`, `refresh_git_changes`, `get_kb_status`) | Strict JSON Schema 2020-12 clients, Glama/MCP registries, modern Claude Code / Codex / Cursor agents, and direct worktree indexing via MCP |
| **Legacy compact** | `--legacy-compact-tool` *(alias `--mega-tool`)* | **1** dispatcher tool: `helios(action, args)` covering `ask`, `atlas`, `doc_lookup`, `doc_drift`, `symbol_card`, `semantic_filter`, `git_summary`, `branch_list`, `branch_diff`, `query`, and `list_actions` | Minimal per-turn tool-catalogue overhead (smallest prompt tax for local 7B–32B models) and built-in `ask` / `atlas` / `doc_drift` routing |
| **`standard`** | `--profile standard` | `helios_*` wrapper tools + curated read-only engine LSP/GraphRAG/branch tools | Power users and debugging clients that want per-tool schemas for `helios_ask`, `helios_atlas`, `helios_doc_drift`, and `helios_symbol_card` |
| **`minimal`** | `--profile minimal` | `helios_*` wrapper tools + `heliosdb_query` (omits engine LSP/branch/write tools) | Constrained agents needing wrappers plus SQL escape hatch |
| **`full`** | `--profile full` | All wrapper and engine tools (~33+) | Integrating new engine tools or full SQL/branch administration |

> Tip: Switching surfaces changes only `tools/list` advertising and `initialize.instructions`. Persist your preference with `heliosdb-codekb-mcp config set-serve --profile discrete --no-mega-tool --wrapper-cache-size 128` (or `--legacy-compact-tool`).

## Recommended daemon settings

Prefer a single warm loopback HTTP daemon per KB so multiple local clients share one embedded database and LRU cache without lock contention:

```bash
heliosdb-codekb-mcp serve \
  --source /abs/path/to/repo \
  --http 127.0.0.1:8765 \
  --wrapper-cache-size 128 \
  --max-tool-result-bytes 3072
```

- `--wrapper-cache-size 128`: Caches read-only wrapper/query payloads in-process for sub-millisecond repeat lookups.
- `--max-tool-result-bytes 3072`: Optional server-side byte cap on string fields inside `tools/call` responses. Recommended for local `30B`-class models so full-file reads don't flood context windows (`0` disables).
- Non-loopback binds are refused unless `HELIOS_ALLOW_NON_LOOPBACK_HTTP=1` is set intentionally on a trusted network.

## Client configuration snippets

### Claude Code (`.mcp.json`)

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

### OpenAI Codex (`~/.codex/config.toml`)

```toml
[mcp_servers.helios]
url = "http://127.0.0.1:8765/"
```

### Zero-script stdio via `npx` (Cursor, Windsurf, Smithery, etc.)

```json
{
  "mcpServers": {
    "helios": {
      "command": "npx",
      "args": ["-y", "@heliosdb/codekb-mcp", "serve", "--source", "/abs/path/to/repo"]
    }
  }
}
```

Append `"--legacy-compact-tool"` if you want `helios(action, args)` instead of the 10 discrete tools.

### HTTP / MCP `2026-07-28` endpoints

| Route | Method | Purpose |
|---|---|---|
| `POST /` | JSON-RPC 2.0 | Standard MCP request channel |
| `POST /mcp` | JSON-RPC 2.0 | Streamable HTTP POST endpoint |
| `GET /mcp`, `DELETE /mcp` | `405` (`Allow: POST`) | Stateless HTTP enforcement |
| `GET /ws` | WebSocket | Bidirectional JSON-RPC stream |
| `GET /sse` | SSE | Progress notifications |
| `GET /info` | JSON | Discovery metadata + live engine/wrapper cache stats |
| `GET /health` | JSON | Liveness probe (`status`, `nano_version`) |

## Starter `AGENTS.md` / `CLAUDE.md` snippet

For automatic turn-1 orientation populated from your actual index, run:

```bash
heliosdb-codekb-mcp emit-agents-md --source /abs/path/to/repo --out AGENTS.md
```

Or paste this concise static routing note into your repository rules:

```markdown
## CodeKB MCP Routing

- Use `lookup_file_or_doc` with `content_mode="frontmatter"` to inspect YAML metadata without reading whole files, or `content_mode="excerpt"` + `line_range` for targeted slices.
- Use `search_graph_context` with `max_chunks_per_doc=2` and `edge_kinds` (`MENTIONS`, `REFERENCES_ARTIFACT`, `DOC_LINKS_TO`, `CALLS`, `PART_OF`) for cross-file or doc-to-code questions.
- Use `search_code_hybrid` for conceptual symbol search and `get_symbol_definition` / `find_symbol_references` / `get_call_hierarchy` for exact LSP traversal.
- Pass `branch` (e.g. `feat_wt`) on read/diff tools when querying a zero-copy Git worktree branch, and `diff_ast` with `branch_a`/`branch_b` for structural diffs.
- If the server is running with `--legacy-compact-tool`, prefer `helios(action="ask", args={"question":"..."})`, `helios(action="atlas")`, `helios(action="doc_lookup", args={"path":"...","content_mode":"frontmatter"})`, and `helios(action="doc_drift")`.
```
