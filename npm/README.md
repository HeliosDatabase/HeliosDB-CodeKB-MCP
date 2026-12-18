# `@heliosdb/codekb-mcp`

Wrapper package for the prebuilt [`heliosdb-codekb-mcp`](https://github.com/HeliosDatabase/HeliosDB-CodeKB-MCP) binary.

- Uses platform `optionalDependencies` with **zero `postinstall` scripts** (`--ignore-scripts` compatible).
- Supports MCP `2026-07-28` and exposes 10 discrete `verb_noun` `snake_case` tools by default (or `--legacy-compact-tool` for `helios(action, args)`).

```bash
npx -y @heliosdb/codekb-mcp init --source /abs/path/to/repo --mode co-located --ingest
npx -y @heliosdb/codekb-mcp serve --source /abs/path/to/repo
```

Platform notes:
- `linux-x64` (`glibc >= 2.38`), `linux-arm64`, and `darwin-arm64` include in-process ONNX `code-embed`.
- `linux-x64-manylinux` (`glibc <= 2.28`) and `darwin-x64` (no upstream `ort-sys` x86_64 macOS prebuilt) omit ONNX `code-embed` and use BM25 + lexical ranking.
