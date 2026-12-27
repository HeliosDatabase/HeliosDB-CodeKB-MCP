# `@heliosdb/codekb-mcp`

Wrapper package for the prebuilt [`heliosdb-codekb-mcp`](https://github.com/HeliosDatabase/HeliosDB-CodeKB-MCP) binary (`v0.5.0`, embedded `heliosdb-nano 5.3.1`).

- Uses platform `optionalDependencies` with **zero `postinstall` scripts** (`--ignore-scripts` compatible).
- Supports MCP `2026-07-28` with automatic surface-aware `initialize.instructions`, **4 MCP resources** (`helios://atlas`, `helios://doc-drift`, `helios://session-state`, `helios://context-stats`), and exposes **16 discrete `verb_noun` `snake_case` tools** by default (10 CodeKB + 6 Context Mode; pass `--profile codekb` for the original 10 tools or `--legacy-compact-tool` for `helios(action, args)`).

```bash
# Index a repo (add --embed-model multilingual-e5-small for non-English docs)
npx -y @heliosdb/codekb-mcp init --source /abs/path/to/repo --mode co-located --ingest

# Serve MCP over stdio (or add --http 127.0.0.1:8765 --wrapper-cache-size 128)
npx -y @heliosdb/codekb-mcp serve --source /abs/path/to/repo

# Day-2 helpers: zero-copy worktree branch, AGENTS.md atlas, drift CI, hygiene audit
npx -y @heliosdb/codekb-mcp ingest --source /abs/path/to/worktree --branch auto --git-changed
npx -y @heliosdb/codekb-mcp emit-agents-md --source /abs/path/to/repo --out AGENTS.md
npx -y @heliosdb/codekb-mcp drift --source /abs/path/to/repo --fail-on-drift
npx -y @heliosdb/codekb-mcp doctor --source /abs/path/to/repo --hygiene
```

See the [full guides](https://github.com/HeliosDatabase/HeliosDB-CodeKB-MCP/tree/main/docs/guides) for prose/runbook KBs, YAML frontmatter `doc_meta`, CI drift gating, Git worktree CoW branches, and tool-surface tuning (`--max-tool-result-bytes 3072`).

Platform notes:
- `linux-x64` (`glibc >= 2.38`), `linux-arm64`, and `darwin-arm64` include in-process ONNX `code-embed`.
- `linux-x64-manylinux` (`glibc <= 2.28`) and `darwin-x64` (no upstream `ort-sys` x86_64 macOS prebuilt) omit ONNX `code-embed` and use BM25 + lexical ranking.
