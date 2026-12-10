# Agent install templates

These templates register the Helios portfolio KB rooted at
`/home/app/Helios` through the local HTTP MCP daemon at
`http://127.0.0.1:8765/`.

## Binary install

```bash
install/install.sh
```

By default this installs the latest crates.io release. Set
`HELIOS_CODEKB_VERSION=v0.3.0` or another published tag to pin a GitHub
release asset when one exists; unsupported platforms install the matching
crates.io version.

Container images are also available at `ghcr.io/heliosdatabase/heliosdb-codekb-mcp:0.3.0` (`linux/amd64` + `linux/arm64`).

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

The daemon defaults to compact `helios(action, args)` mode and keeps the
wrapper cache warm across Claude Code and Codex sessions.

For huge multi-repo portfolio checkouts (`10k+` files), a fast first-pass
KB can still use `ingest --skip-code-graph --skip-linker`, while `0.3.0`
(`heliosdb-nano 5.0.0`) delivers ~2.84× faster full code-graph ingest and
supports `--only-paths` / `--git-changed` incremental refreshes.
