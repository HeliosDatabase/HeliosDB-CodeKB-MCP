# KB Atlas, Operational Artifacts & `AGENTS.md`

Even on prose-only repositories with no `.rs` or `.py` source definitions, `heliosdb-codekb-mcp` v0.4.0 builds a navigable knowledge graph using extracted operational artifacts, cross-document links, and a unified PageRank atlas.

## Operational `Artifact` extraction & reverse fan-out

During Markdown ingestion, the parser extracts lightweight `Artifact` nodes from inline code spans, fenced commands, relative Markdown links, and CLI/script patterns:

- Playbooks & scripts (`exacc_adhoc_cmd.yml`, `db_mem_opt.bash`, `deploy.py`, `awr_diag.sql`)
- CLI flags (`--check-hugepages`, `--dry-run`)
- Host/table/URL references
- Relative Markdown links between docs

This produces two cross-document edge types:
- `REFERENCES_ARTIFACT`: Doc chunk → operational artifact
- `DOC_LINKS_TO`: Doc file/section → linked doc file

### Querying reverse fan-out in one call

**Legacy compact / standard wrapper (`helios_ask`):**

```json
{
  "name": "helios",
  "arguments": {
    "action": "ask",
    "args": {
      "question": "Which runbooks reference exacc_adhoc_cmd.yml?"
    }
  }
}
```

`helios_ask` routes artifact questions to `artifact_fanout`, returning every referencing doc path, inherited `doc_meta`, and any resolved target script in a `--mode hybrid` KB.

**Default 10-tool surface (`search_graph_context`):**

```json
{
  "name": "search_graph_context",
  "arguments": {
    "seed_text": "exacc_adhoc_cmd.yml",
    "seed_kinds": ["Artifact"],
    "edge_kinds": ["REFERENCES_ARTIFACT", "DOC_LINKS_TO"],
    "direction": "both",
    "hops": 1,
    "limit": 20
  }
}
```

## Unified PageRank KB Atlas (`atlas`)

At the end of ingest, `heliosdb-codekb-mcp` runs PageRank over the combined `DocSection + Artifact + CodeSymbol` graph and stores a compact summary in `_hdb_plugin_atlas`:

- **Hub documents** (highest-centrality docs and chunk counts)
- **Shared operational artifacts** (highest fan-in scripts/playbooks, plus resolved target paths in hybrid KBs)
- **Code hubs** (most connected source symbols)
- **Directory/domain clusters** (doc + code counts per top-level folder)

Fetch it in legacy compact / standard mode:

```json
{
  "name": "helios",
  "arguments": {
    "action": "atlas",
    "args": {
      "section": "all",
      "limit": 12
    }
  }
}
```

Valid `section` values: `all`, `docs`, `artifacts`, `code`, `clusters`.

## Exporting an `AGENTS.md` routing block (`emit-agents-md`)

Materialize the pre-computed atlas directly into your repo's `AGENTS.md` or `CLAUDE.md` so newly spawned agents orient on turn 1 with zero discovery calls:

```bash
# Print block to stdout
heliosdb-codekb-mcp emit-agents-md --source /abs/path/to/repo

# Create or idempotently update an existing AGENTS.md file
heliosdb-codekb-mcp emit-agents-md --source /abs/path/to/repo --out AGENTS.md

# Target a hybrid KB or a specific CoW branch
heliosdb-codekb-mcp emit-agents-md --kb /abs/path/to/shared-kb --branch auto --out AGENTS.md
```

The command wraps output between managed HTML markers:

```markdown
<!-- HELIOS-CODEKB-ATLAS:START -->
...
<!-- HELIOS-CODEKB-ATLAS:END -->
```

Re-running `emit-agents-md --out AGENTS.md` updates only the section between those markers while preserving the rest of your repository instructions. The generated block advertises both the default 10 discrete tools (`lookup_file_or_doc`, `search_graph_context`, `search_code_hybrid`, `diff_ast`, `get_kb_status`) and the legacy/standard wrapper actions (`ask`, `atlas`, `doc_lookup`, `doc_drift`), plus key CLI maintenance commands.
