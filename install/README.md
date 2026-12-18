# Agent install templates

These templates register the Helios portfolio KB rooted at
`/home/app/Helios` through the local HTTP MCP daemon at
`http://127.0.0.1:8765/`.

## Quick run via npx (zero `postinstall` scripts)

```bash
npx -y @heliosdb/codekb-mcp serve --source /abs/path/to/repo
```

`@heliosdb/codekb-mcp` resolves platform `optionalDependencies` without
running `postinstall` scripts, so `--ignore-scripts` works out of the box.

## Binary install

```bash
install/install.sh
```

By default this installs the latest crates.io / GitHub Release (`v0.4.0`). Set
`HELIOS_CODEKB_VERSION=v0.4.0` to pin a specific tag.

### Platform & ONNX (`code-embed`) notes

- **Linux x86_64 (`glibc <= 2.28`, e.g. RHEL 8 / AlmaLinux 8 / Oracle Linux 8):**
  `install/install.sh` and `@heliosdb/codekb-mcp` automatically fall back to the
  portable `heliosdb-codekb-mcp-linux-x86_64-manylinux_2_28` binary (`max GLIBC <= 2.28`,
  `-static-libstdc++`), which omits in-process ONNX `code-embed` and uses BM25 + lexical ranking.
- **macOS Intel (`x86_64-apple-darwin`):** upstream `ort-sys` omits prebuilt ONNX
  binaries for Intel macOS, so `macos-x86_64` builds use
  `--no-default-features --features native-binary-docs,wrappers-semantic` (no ONNX
  `code-embed`). Apple Silicon (`macos-aarch64` / `arm64`) includes full ONNX `code-embed`.

Container images are available at
`ghcr.io/heliosdatabase/heliosdb-codekb-mcp:0.4.0` (`linux/amd64` + `linux/arm64`).

## Claude Code

Copy `install/claude-code.mcp.json` to the portfolio root as
`/home/app/Helios/.mcp.json`, or merge the `helios-portfolio` server
block into an existing project MCP config.

## Codex

Merge `install/codex.config.toml` into `~/.codex/config.toml`.

Start the daemon first:

```bash
heliosdb-codekb-mcp serve --source /home/app/Helios \
  --http 127.0.0.1:8765 --wrapper-cache-size 128
```

The daemon defaults to the **10 discrete orthogonal tools** (`search_code_hybrid`,
`search_graph_context`, `lookup_file_or_doc`, `get_symbol_definition`,
`find_symbol_references`, `get_call_hierarchy`, `diff_ast`,
`index_repository`, `refresh_git_changes`, `get_kb_status`) with MCP `2026-07-28`
compliance. Pass `--legacy-compact-tool` (alias `--mega-tool`) if a legacy
script expects the single `helios(action, args)` dispatcher.

### Honest token-reduction note

For single-file targeted lookups where the exact path is already known, raw
`Read+Grep` remains competitive. CodeKB MCP provides its strongest gains on
broad architecture discovery, cross-modal code-to-doc links, call hierarchies,
and AST diffs.
