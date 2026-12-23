---
description: Show the active heliosdb-codekb MCP surface and the tool-routing guide agents should use for common question shapes.
---

You are surfacing the active MCP tool surface and routing hints for the `heliosdb-codekb-mcp` server running against this project. The server defaults to the **10 discrete orthogonal MCP `2026-07-28` tools**, with `--legacy-compact-tool` (`helios(action, args)`) and `--profile minimal|standard|full` available for clients that prefer a different surface.

## 1. Detect active tool surface

```bash
CONFIG=$(heliosdb-codekb-mcp config path 2>/dev/null)
if [[ -f "$CONFIG" ]]; then
  PROFILE=$(grep -E '^profile\s*=' "$CONFIG" | head -1 | sed -E 's/.*"(.*)"/\1/' || true)
  MEGA=$(grep -E '^mega_tool\s*=' "$CONFIG" | head -1 | awk '{print $3}' || true)
fi
echo "Active mode: mega_tool=${MEGA:-false}, profile=${PROFILE:-discrete}"
```

## 2. Print the routing table

### Default 10-tool surface (`discrete`)

| If the user asks… | Reach for |
|---|---|
| Conceptual or hybrid symbol search | `search_code_hybrid(query="...", lang?, kind?, path_glob?, branch?)` |
| Architecture, cross-file, or doc-to-code context | `search_graph_context(seed_text="...", hops=1..2, max_chunks_per_doc=2, edge_kinds?, branch?)` |
| Artifact reverse fan-out (*"which runbooks reference X?"*) | `search_graph_context(seed_text="X", seed_kinds=["Artifact"], edge_kinds=["REFERENCES_ARTIFACT","DOC_LINKS_TO"])` |
| YAML frontmatter only (`id`, `source_url`, `updated_at`) | `lookup_file_or_doc(path="docs/x.md", content_mode="frontmatter")` |
| Exact file or bounded line slice | `lookup_file_or_doc(path="src/x.rs", content_mode="excerpt", line_range=[10, 60])` |
| Jump to symbol definition | `get_symbol_definition(name="X", hint_file?, branch?)` |
| Find all symbol usages / impact analysis | `find_symbol_references(name="X", branch?)` |
| Incoming callers or outgoing callees | `get_call_hierarchy(name="X", direction="incoming|outgoing", depth=3, branch?)` |
| Structural AST diff across commits or worktree branches | `diff_ast(path?, branch_a="main", branch_b="feat_wt")` |
| Index / refresh / inspect KB & CoW branches | `index_repository`, `refresh_git_changes(branch?)`, `get_kb_status(include_branches=true)` |

### Legacy compact / standard wrapper surface (`--legacy-compact-tool` or `--profile standard`)

| If the user asks… | Reach for |
|---|---|
| General repo / doc question | `helios(action="ask", args={"question":"..."})` |
| KB orientation / hub docs / shared artifacts | `helios(action="atlas")` or `helios_repo_summary(detail="file_index")` |
| Doc lookup or YAML frontmatter check | `helios(action="doc_lookup", args={"path":"docs/x.md","content_mode":"frontmatter"\|"excerpt"})` |
| Stale runbook / doc drift check | `helios(action="doc_drift")` |
| "Where is X defined / who calls it" | `helios_symbol_card(qualified_name="X")` |
| Semantic symbol search | `helios(action="semantic_filter", args={"query":"..."})` |
| "What changed between A and B" | `helios(action="git_summary", args={"branch_a":"main","branch_b":"feat_wt"})` |

CLI helpers available under any surface:

```bash
heliosdb-codekb-mcp emit-agents-md --source "${CLAUDE_PROJECT_DIR}" --out AGENTS.md
heliosdb-codekb-mcp drift --source "${CLAUDE_PROJECT_DIR}" --fail-on-drift
heliosdb-codekb-mcp doctor --source "${CLAUDE_PROJECT_DIR}" --hygiene
```

## 3. Switch tool surfaces (optional)

```bash
heliosdb-codekb-mcp config set-serve --profile discrete --no-mega-tool --wrapper-cache-size 128
# Or legacy single compact dispatcher:
heliosdb-codekb-mcp config set-serve --profile standard --legacy-compact-tool --wrapper-cache-size 128
```

Restart the MCP server after changing `[serve]` defaults.
