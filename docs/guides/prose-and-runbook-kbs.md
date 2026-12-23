# Prose & Runbook Knowledge Bases

`heliosdb-codekb-mcp` v0.4.0 treats Markdown, Confluence/Notion/Obsidian exports, ADRs, and plain-text runbooks as first-class citizens alongside source code.

## Non-Git folders & `.heliosignore`

Exported documentation folders often lack a `.git` directory. The walker honors `.gitignore` **even outside Git repositories** (`require_git(false)`) and also reads `.heliosignore` for KB-specific exclusions.

```text
# .heliosignore (placed at the source root or any subdirectory)
private_drafts/
exports/raw_dump/
*.bak.md
```

## Skipping oversized data blobs (`> 64 KiB`)

Flat JSON dumps, lockfiles, CSVs, and XML exports (`_index.json`, `Cargo.lock`, `package-lock.json`, etc.) can dominate vector chunks and blow up retrieval payloads. By default, structured data blobs larger than **64 KiB (`65536` bytes)** are skipped automatically during ingest.

```bash
# Default: skips lockfiles and structured data blobs > 64 KiB
heliosdb-codekb-mcp init --source /abs/path/to/wiki-export --mode co-located --ingest

# Raise the threshold (e.g., 256 KiB)
heliosdb-codekb-mcp ingest --source /abs/path/to/wiki-export --max-data-file-bytes 262144

# Opt back in to all structured data blobs
heliosdb-codekb-mcp ingest --source /abs/path/to/wiki-export --include-data-files
```

## Inherited YAML frontmatter (`doc_meta`)

Leading YAML frontmatter (`--- ... ---`) is stripped before chunking so it never consumes a `DocSection` vector slot. Standard keys (`id`, `page_id`, `title`, `updated_at`, `version`, `source_url`, `tags`, `status`) are stored at the document level and automatically attached as a compact `doc_meta` object on **every** matching chunk and lookup result.

Agents can inspect provenance without reading full file bodies:

### Default 10-tool surface (`lookup_file_or_doc`)

```json
{
  "name": "lookup_file_or_doc",
  "arguments": {
    "path": "runbooks/01_sga_pga.md",
    "content_mode": "frontmatter"
  }
}
```

Supported `content_mode` values:

| Mode | Returned payload |
|---|---|
| `frontmatter` | Document metadata + inherited YAML `doc_meta` only (no body) |
| `metadata_only` (`none` in wrapper mode) | Path, size, line count, and `doc_meta` (no body) |
| `excerpt` | Bounded body slice (defaults to starting after frontmatter, or exact `line_range: [start, end]`) |
| `full` | Full text within `budget_tokens` and the hard 24 KiB answer-card cap |

### Legacy compact / standard wrapper surface (`helios_doc_lookup`)

```json
{
  "name": "helios",
  "arguments": {
    "action": "doc_lookup",
    "args": {
      "path": "runbooks/01_sga_pga.md",
      "content_mode": "frontmatter"
    }
  }
}
```

To fetch a specific slice, pass `"content_mode": "excerpt", "line_range": [12, 40]`.

## Structural breadcrumbs & per-document diversity

At ingest time, each `DocChunk` is prefixed deterministically (zero LLM tokens) with its document title, ancestor heading path, and extracted artifacts:

```text
[2.8 SGA-PGA-RAM Optimierung | Basisanforderungen | artifacts: db_mem_opt.bash, exacc_adhoc_cmd.yml]
```

This keeps generic runbook headings (`Ziel`, `Prerequisites`, `Debugging`, `Remote`) anchored to their parent system for both BM25 and vector ranking.

On broad synthesis queries (*"all prerequisites across..."*), pass `max_chunks_per_doc` (default `2` in `helios_ask`) so top hits span distinct runbooks rather than clustering inside one long page:

```json
{
  "name": "search_graph_context",
  "arguments": {
    "seed_text": "prerequisite checks ExaCC",
    "hops": 1,
    "limit": 12,
    "max_chunks_per_doc": 2
  }
}
```

## Multilingual ONNX embeddings & cache path

For non-English or mixed-language corpora (e.g., German + English runbooks), select a multilingual 384-dim preset:

```bash
heliosdb-codekb-mcp init --source /abs/path/to/docs \
  --mode co-located \
  --ingest \
  --with-embeddings \
  --embed-model multilingual-e5-small
```

Available presets:
- `bge-small-en-v1.5` (default, English-focused, 384-dim)
- `bge-small-en-v1.5-q` (quantized English variant, 384-dim)
- `multilingual-e5-small` (multilingual, 384-dim — recommended for EN/DE/FR/ES/etc.)
- `paraphrase-multilingual-minilm-l12-v2` (multilingual alternative, 384-dim)

Model weights are pinned deterministically to `${XDG_CACHE_HOME:-~/.cache}/heliosdb-codekb-mcp/models` rather than dropping `.fastembed_cache` folders in working directories.

> Note: Portable `linux-x86_64-manylinux_2_28` and `macos-x86_64` binaries omit in-process ONNX `code-embed` and fall back cleanly to BM25 + lexical ranking.

## Audit corpus hygiene

Run `doctor --hygiene` after ingest to catch oversized blobs, non-English prose paired with an English-only embedder, zero cross-doc edges, or stray `.fastembed_cache` folders:

```bash
heliosdb-codekb-mcp doctor --source /abs/path/to/docs --hygiene
```
