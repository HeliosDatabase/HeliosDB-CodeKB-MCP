# Zero-Copy Git Worktree & CoW Branch Views

When running parallel coding agents across multiple `git worktree` checkouts, duplicating a full vector KB per worktree wastes hundreds of megabytes of disk and minutes of re-embedding. Powered by **HeliosDB-Nano 5.3.1 copy-on-write (CoW) branches**, `heliosdb-codekb-mcp` v0.4.0 layers each worktree's changed files onto a lightweight branch inside one shared `.helios-kb`.

## 1. Index the base branch once

```bash
cd /abs/path/to/repo
heliosdb-codekb-mcp init --source "$PWD" --mode co-located --ingest --with-embeddings
```

This populates the base `main` branch at `/abs/path/to/repo/.helios-kb`.

## 2. Layer a linked `git worktree` onto a CoW branch

Create a worktree as usual and run `ingest --branch auto --git-changed` inside it:

```bash
git worktree add ../repo-feat-auth -b feat/auth main

heliosdb-codekb-mcp ingest \
  --source /abs/path/to/repo-feat-auth \
  --branch auto \
  --git-changed
```

What happens automatically:
1. Linked worktrees resolve the primary repository's KB via `git rev-parse --git-common-dir` (no separate `init` required).
2. `--branch auto` reads the active Git branch and sanitizes it for Nano (e.g., `feat/auth` → `feat_auth`).
3. `--git-changed` diffs against `--from-branch` (default `main`) and includes staged/unmodified/untracked working-tree changes.
4. Only changed files are parsed and layered onto the CoW branch; unchanged symbols and vectors are shared zero-copy with `main`.

### Branch lifecycle flags

| Flag | Default | Purpose |
|---|---|---|
| `--branch NAME\|auto` | `main` | Target CoW branch (`auto` tracks active Git branch) |
| `--from-branch NAME` | `main` | Base Nano branch to fork from when creating or resetting |
| `--reset-branch` | `false` | Drop and recreate the non-main CoW branch before ingesting |
| `--git-changed` | `false` | Restrict ingest to branch diff + working-tree changes |
| `--git-base REF` | — | Explicit Git ref (e.g., `origin/main`) for `git diff <REF>...HEAD` |

## 3. Inspect branches & run branch-scoped MCP queries

List available branches via CLI:

```bash
heliosdb-codekb-mcp status --source /abs/path/to/repo-feat-auth --branch auto
```

Or via MCP (`get_kb_status`):

```json
{
  "name": "get_kb_status",
  "arguments": {
    "branch": "feat_auth",
    "include_branches": true
  }
}
```

Every read, diff, and refresh tool in the default 10-tool surface accepts an optional `branch` argument:

- `search_code_hybrid` (`branch: "feat_auth"`)
- `search_graph_context` (`branch: "feat_auth"`)
- `lookup_file_or_doc` (`branch: "feat_auth"`)
- `get_symbol_definition`, `find_symbol_references`, `get_call_hierarchy` (`branch: "feat_auth"`)
- `refresh_git_changes` (`branch: "feat_auth"`)

## 4. Zero-checkout cross-branch AST diff

Compare structural symbol changes between `main` and a worktree branch without running `git checkout` or reading raw line diffs:

### Default 10-tool surface (`diff_ast`)

```json
{
  "name": "diff_ast",
  "arguments": {
    "path": "src/auth.rs",
    "branch_a": "main",
    "branch_b": "feat_auth"
  }
}
```

Omit `path` (or pass `paths: [...]`) for a repository-wide AST diff of added, removed, and moved symbols.

### Legacy compact / standard wrapper (`git_summary` / `ast_diff`)

```json
{
  "name": "helios",
  "arguments": {
    "action": "git_summary",
    "args": {
      "branch_a": "main",
      "branch_b": "feat_auth"
    }
  }
}
```

You can also inspect raw database branches with `helios(action="branch_list")` and `helios(action="branch_diff", args={"source": "main", "target": "feat_auth"})`.

## 5. Refreshing a worktree branch after edits

Agents can update the active worktree branch directly over MCP using `refresh_git_changes`, or from the shell:

```bash
heliosdb-codekb-mcp ingest \
  --source /abs/path/to/repo-feat-auth \
  --branch auto \
  --git-changed
```

To rebuild a diverged feature branch cleanly from `main`, add `--reset-branch`.
