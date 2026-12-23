---
description: First-run setup for the heliosdb-codekb-mcp plugin — installs the binary if needed, registers the KB for the current project, and indexes the source tree.
---

You are guiding the user through first-time setup of the **heliosdb-codekb** plugin for the project at `${CLAUDE_PROJECT_DIR}`. Follow these steps in order; do **not** skip steps, but pause for the user's answer at the marked prompt.

## 1. Verify the binary

Check if `heliosdb-codekb-mcp` is on the user's PATH:

```bash
command -v heliosdb-codekb-mcp || echo "NOT_INSTALLED"
```

If the binary is missing, offer the current crates.io install path first:

```bash
cargo install heliosdb-codekb-mcp
```

If the user has no Rust toolchain on Linux (`x86_64` / `aarch64`) or macOS (`arm64` / `x86_64`), offer the `v0.4.1` prebuilt binary downloaded to `~/.local/bin` and `chmod +x`:

```bash
mkdir -p ~/.local/bin
curl -fsSL https://github.com/HeliosDatabase/HeliosDB-CodeKB-MCP/releases/download/v0.4.1/heliosdb-codekb-mcp-linux-x86_64 \
  -o ~/.local/bin/heliosdb-codekb-mcp
chmod +x ~/.local/bin/heliosdb-codekb-mcp
```

(Substitute `linux-aarch64`, `macos-aarch64`, or `macos-x86_64` as needed; `macos-x86_64` omits in-process ONNX `code-embed`.) If the user wants this checkout instead of crates.io, offer to run `cargo install --path /abs/path/to/heliosdb-codekb-mcp`. Confirm before running.

## 2. Ask about MCP tool surface

**Prompt the user verbatim:**

> Pick an MCP tool-surface mode for this project. The default `discrete` surface exposes 10 orthogonal MCP `2026-07-28` tools with strict JSON Schema 2020-12 schemas and automatic `initialize.instructions`.
>
> - **`discrete`** *(default)* — 10 `verb_noun` tools (`search_code_hybrid`, `search_graph_context`, `lookup_file_or_doc`, `get_symbol_definition`, `find_symbol_references`, `get_call_hierarchy`, `diff_ast`, `index_repository`, `refresh_git_changes`, `get_kb_status`). Best default for Claude Code, Codex, Cursor, and MCP registries.
> - **`compact`** (`--legacy-compact-tool`) — one `helios(action, args)` dispatcher with actions like `ask`, `atlas`, `doc_lookup` (`content_mode="frontmatter"|"excerpt"`), `doc_drift`, `symbol_card`, `semantic_filter`, `git_summary`, and engine passthrough actions. Lowest tool-catalogue token overhead for small/local models.
> - **`standard`** — `helios_*` wrappers + curated engine tools (read-only LSP, GraphRAG, hybrid search, branches).
> - **`minimal`** — `helios_*` wrappers + `heliosdb_query` (no LSP/branch tools).
> - **`full`** — pass-through, every tool the engine exposes (~33+).
>
> Default: **discrete** (you can change later via `heliosdb-codekb-mcp config set-serve` or CLI flags `--legacy-compact-tool` / `--profile <mode>`).

Wait for the answer. Save as `MODE=discrete|compact|minimal|standard|full`. If the user picked `compact`, use `MEGA_TOOL=true` and `PROFILE=standard`; otherwise use `MEGA_TOOL=false` and `PROFILE=<their choice>`.

## 3. Ask about embeddings

**Prompt the user verbatim:**

> Enable in-process embeddings? One-time **~30–120 MB download** of the FastEmbedder model (default `bge-small-en-v1.5`, or `--embed-model multilingual-e5-small` for non-English docs) to `$XDG_CACHE_HOME/heliosdb-codekb-mcp/models`.
>
> **Benefits:** lifts retrieval quality on paraphrase-style queries — "how does auth work" matches code/docs even when "auth" isn't the literal word in the symbol.
> **Skip if:** you mostly do exact-name lookups (`grep`-style) or want the leanest install.
>
> Default: **yes** (you can disable later by re-running `/codekb-setup` and choosing no).

Wait for the user's answer. Save it as `WITH_EMBEDDINGS=yes` or `WITH_EMBEDDINGS=no`.

## 4. Pick the KB location mode

For most users, **co-located** is the right answer: the KB lives at `${CLAUDE_PROJECT_DIR}/.helios-kb` and is auto-added to `.gitignore`. If the project is on a slow / network-mounted filesystem, suggest `global` instead (KB at `~/.local/share/helios-kb/<slug>`).

Default to `co-located` unless the user asks otherwise.

## 5. Register the KB

```bash
heliosdb-codekb-mcp init --source "${CLAUDE_PROJECT_DIR}" --mode co-located
```

(Substitute the chosen mode if the user picked something else.)

## 6. Run the ingest

If `WITH_EMBEDDINGS=yes`, use **background-quality** mode so the agent gets the fast pass in ~26 s on a typical repo and the embedding pass runs detached:

```bash
heliosdb-codekb-mcp ingest --source "${CLAUDE_PROJECT_DIR}" --background-quality
```

If `WITH_EMBEDDINGS=no`, just the fast pass:

```bash
heliosdb-codekb-mcp ingest --source "${CLAUDE_PROJECT_DIR}"
```

## 7. Persist serve defaults

Write the serve defaults to the user-level config TOML so future `serve` invocations pick them up without `.mcp.json` edits.

```bash
if [ "$MEGA_TOOL" = "true" ]; then
  heliosdb-codekb-mcp config set-serve \
    --profile "$PROFILE" \
    --legacy-compact-tool \
    --wrapper-cache-size 128 \
    --strip-tool-descriptions 200
else
  heliosdb-codekb-mcp config set-serve \
    --profile "$PROFILE" \
    --no-mega-tool \
    --wrapper-cache-size 128 \
    --strip-tool-descriptions none
fi
```

## 8. Start or register the HTTP MCP daemon

HTTP is preferred over stdio for embedded KBs because Claude Code, Codex, and other local agents can share one warm process and avoid multi-process KB lock conflicts.

Tell the user to keep this running in a terminal, tmux session, or local service:

```bash
heliosdb-codekb-mcp serve --source "${CLAUDE_PROJECT_DIR}" \
  --http 127.0.0.1:8765 --wrapper-cache-size 128
```

The project `.mcp.json` should point to that local server:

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

## 9. Confirm and hand off

After ingest exits, run:

```bash
heliosdb-codekb-mcp doctor --source "${CLAUDE_PROJECT_DIR}" --hygiene \
  --mcp-url http://127.0.0.1:8765
```

Optionally emit a compact managed KB atlas block into `AGENTS.md`:

```bash
heliosdb-codekb-mcp emit-agents-md --source "${CLAUDE_PROJECT_DIR}" --out AGENTS.md
```

Tell the user:
- The KB is ready and the configured MCP tool surface (`discrete` 10-tool default, or `helios` in `--legacy-compact-tool` mode) should appear in their next message's tool list, along with automatic `initialize.instructions`.
- If they ran `--background-quality`, paraphrase queries will improve once the child finishes (typically a few minutes); `/codekb-status` shows progress.
- Suggest a starter query adapted to the user's project:
  - Default 10-tool surface: `lookup_file_or_doc(path="README.md", content_mode="frontmatter")` or `search_graph_context(seed_text="authentication", max_chunks_per_doc=2)`.
  - Legacy compact surface: `helios(action="ask", args={"question":"Where is authentication handled?"})` or `helios(action="atlas")`.

## Honest caveat

> In `0.4.1` (`heliosdb-nano 5.3.1`), full cold ingest is substantially faster than `0.2.x` (`3.36.1`), and `--git-changed` / `--only-paths` / `--branch auto` support fast incremental and zero-copy worktree branch updates. For very large monorepos (`>~1k` files) with embeddings enabled, pass `--background-quality` so the embedding pass runs detached instead of blocking the initial structural pass.
