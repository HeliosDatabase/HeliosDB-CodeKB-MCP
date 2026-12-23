# Stale-Doc Drift Detection & CI Gating

`heliosdb-codekb-mcp` v0.4.0 detects documentation rot by intersecting documentation `updated_at` timestamps (from YAML frontmatter or file mtime) with `REFERENCES_ARTIFACT` and `MENTIONS` edges pointing to scripts, playbooks, and source files modified afterward.

## Bind docs and code together (`--mode hybrid`)

When runbooks live in one repository (e.g., a Confluence/wiki export) and automation scripts live in another (e.g., Ansible/Bash/Rust repos), register both against a single `--mode hybrid` KB. Unresolved `Artifact` edges emitted by Markdown ingest automatically bind to real files and AST symbols across repos.

```bash
# 1. Index automation / code repo (includes native .sh/.bash/.zsh tree-sitter AST)
heliosdb-codekb-mcp init --source /abs/path/to/ops-scripts \
  --mode hybrid --kb /abs/path/to/shared-kb --ingest

# 2. Index runbooks repo into the same hybrid KB
heliosdb-codekb-mcp init --source /abs/path/to/wiki-export \
  --mode hybrid --kb /abs/path/to/shared-kb --ingest
```

> Native `tree-sitter-bash` support means `.sh`, `.bash`, and `.zsh` scripts are AST-indexed into functions and references alongside `.rs`, `.py`, `.ts`, `.tsx`, `.js`, `.go`, and `.sql`.

For single-repo projects where docs and code live together, standard `--mode co-located` gives you drift detection automatically with no extra setup.

## CLI usage (`drift`)

```bash
# Human-readable drift summary
heliosdb-codekb-mcp drift --source /abs/path/to/repo

# Machine-readable JSON scoped to a directory, failing CI on drift
heliosdb-codekb-mcp drift \
  --source /abs/path/to/repo \
  --path-prefix runbooks/ \
  --limit 50 \
  --json \
  --fail-on-drift

# Hybrid KB or CoW branch check
heliosdb-codekb-mcp drift --kb /abs/path/to/shared-kb --branch auto --fail-on-drift
```

| Flag | Default | Purpose |
|---|---|---|
| `--source PATH` | — | Registered source root |
| `--kb PATH` | — | Direct KB path override (recommended for hybrid KBs) |
| `--branch NAME\|auto` | `main` | CoW branch to inspect |
| `--limit N` | `25` | Maximum drifted doc entries returned |
| `--path-prefix PREFIX` | — | Filter docs by repo-relative prefix |
| `--json` | `false` | Emit structured JSON for CI parsing |
| `--fail-on-drift` | `false` | Exit non-zero if any drifted documents are found |

## MCP action (`doc_drift`)

In legacy compact or `--profile standard` mode, agents can run drift checks interactively:

```json
{
  "name": "helios",
  "arguments": {
    "action": "doc_drift",
    "args": {
      "limit": 25,
      "path_prefix": "runbooks/"
    }
  }
}
```

## CI example (GitHub Actions)

```yaml
name: Doc Drift Check
on:
  pull_request:
    paths:
      - "scripts/**"
      - "src/**"
      - "docs/**"
      - "runbooks/**"

jobs:
  doc-drift:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0 # Needed for accurate git commit timestamps

      - name: Install heliosdb-codekb-mcp
        run: npm install -g @heliosdb/codekb-mcp

      - name: Index repository and fail on stale docs
        run: |
          heliosdb-codekb-mcp init --source "$PWD" --mode co-located --ingest
          heliosdb-codekb-mcp drift --source "$PWD" --json --fail-on-drift
```

> Tip: Keep `updated_at: "YYYY-MM-DD"` (or ISO-8601) accurate in runbook YAML frontmatter so drift comparisons reflect substantive doc reviews rather than bulk filesystem checkouts.
