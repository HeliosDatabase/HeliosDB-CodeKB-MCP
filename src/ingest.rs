//! Source-tree ingestion.
//!
//! Walks a source root with `.gitignore` awareness, classifies each
//! file by extension, and routes it to the right engine API:
//!
//! | Class                                        | Engine path                                   |
//! |----------------------------------------------|-----------------------------------------------|
//! | Code (rs / py / ts / tsx / js / go / sql)    | upsert into `src`, then `db.code_index(...)`  |
//! | Markdown (`.md`)                             | same — engine has tree-sitter Markdown grammar |
//! | Text-like (`.txt`, `.rst`, `.tex`, `.org`)   | upsert into `docs`, then `db.graph_rag_ingest_docs(...)` |
//! | PDF (born-digital)                           | `pdf-extract` → `docs` → graph-rag             |
//! | DOCX                                         | `docx-rs` → `docs` → graph-rag                  |
//! | XLSX                                         | `calamine` → `docs` → graph-rag                 |
//!
//! Files skipped: anything not in the lists above; binaries; files
//! that fail to read or fail to be valid UTF-8 for code paths;
//! anything matched by `.gitignore` or living in a hidden directory
//! (the `ignore` crate handles those by default).
//!
//! Phase-2 scope is the **default tier** — no Docling. Future
//! `--features docling` work routes scanned PDFs / images / audio
//! through `db.graph_rag_ingest_pdf` etc.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use heliosdb_nano::code_graph::{CodeIndexOptions, CodeIndexStats};
use heliosdb_nano::config::{CompressionType, Config as EngineConfig, WalSyncModeConfig};
use heliosdb_nano::graph_rag::{
    ChunkStrategy, IngestDocsOptions, IngestStats as DocStats, LinkerStats,
};
use heliosdb_nano::{EmbeddedDatabase, Value};
use ignore::WalkBuilder;

#[cfg(feature = "code-embed")]
use crate::embedder::CodeKbEmbedder;

/// Construct an in-process [`CodeKbEmbedder`] and drive `Nano 5.3.1`'s
/// `code_index_with_embedder`. On `main`, `Nano 5.3.1` runs
/// `ensure_body_vec_column` in autocommit mode automatically when
/// `embedder.dimension()` is `Some(384)`. On non-main CoW branches,
/// `ALTER TABLE ... ADD COLUMN IF NOT EXISTS body_vec` runs first if missing.
#[cfg(feature = "code-embed")]
fn run_code_index_with_inproc_embedder(
    db: &EmbeddedDatabase,
    opts: CodeIndexOptions,
    embed_model: crate::embedder::EmbedModelPreset,
) -> heliosdb_nano::Result<CodeIndexStats> {
    if db.current_branch() != "main" {
        let _ = db
            .execute("ALTER TABLE _hdb_code_symbols ADD COLUMN IF NOT EXISTS body_vec VECTOR(384)");
    }

    let embedder = CodeKbEmbedder::try_new(embed_model)
        .map_err(|e| heliosdb_nano::Error::query_execution(format!("init embedder: {e}")))?;
    let stats =
        heliosdb_nano::code_graph::storage::code_index_with_embedder(db, opts, Box::new(embedder))?;
    // Unlike `db.code_index(opts)`, `code_index_with_embedder` does not
    // auto-project new/removed symbols into `_hdb_graph_*`. Keep them in sync.
    if let Err(e) = db.graph_rag_project_symbols() {
        tracing::warn!("code_index_with_embedder: graph_rag_project_symbols failed: {e}");
    }
    Ok(stats)
}

#[cfg(not(feature = "code-embed"))]
fn run_code_index_with_inproc_embedder(
    _db: &EmbeddedDatabase,
    _opts: CodeIndexOptions,
    _embed_model: crate::embedder::EmbedModelPreset,
) -> heliosdb_nano::Result<CodeIndexStats> {
    Err(heliosdb_nano::Error::storage(
        "--with-embeddings requires building heliosdb-codekb-mcp with the `code-embed` feature",
    ))
}

/// Open an `EmbeddedDatabase` configured for the bulk-ingest workload.
///
/// Defaults to **Async WAL fsync** (`WalSyncModeConfig::Async`), LZ4
/// RocksDB compression, and a 128 MiB memtable write buffer — for a
/// code-graph index that's regenerable from source, durability is not a
/// property we need to pay for. Pass `durable = true` to opt back into Sync.
/// Time-travel remains enabled so `helios_git_summary` / `ast_diff` work.
pub fn open_kb_for_ingest(kb_dir: &Path, durable: bool) -> Result<EmbeddedDatabase> {
    let mut cfg = EngineConfig::default();
    cfg.storage.path = Some(kb_dir.to_path_buf());
    cfg.storage.memory_only = false;
    cfg.storage.time_travel_enabled = true;
    if durable {
        cfg.storage.wal_sync_mode = WalSyncModeConfig::Sync;
    } else {
        cfg.storage.wal_sync_mode = WalSyncModeConfig::Async;
        cfg.storage.compression = CompressionType::Lz4;
        cfg.storage.rocksdb_write_buffer_size = Some(128 * 1024 * 1024);
    }
    EmbeddedDatabase::with_config(cfg)
        .with_context(|| format!("failed to open EmbeddedDatabase at {}", kb_dir.display()))
}

const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024; // 5 MiB; bigger files skipped
const SOURCE_TABLE: &str = "src";
const DOCS_TABLE: &str = "docs";
/// Markdown-only doc table. Split from `docs` so the second
/// `graph_rag_ingest_docs` call can use `ChunkStrategy::Headings`
/// (producing `DocSection` + `PART_OF` edges) without needing
/// per-row chunk selection in the engine.
const DOCS_MD_TABLE: &str = "docs_md";
const MAX_ERROR_SAMPLES: usize = 10;
/// Emit a progress line to stderr roughly every this often during the
/// walk-and-upsert phase. Long ingests (10 k+ file repos at minutes
/// of cold-build wall) need progress feedback so the user doesn't
/// think the binary hung.
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// Also emit a progress line every N files seen (fast walks where
/// the time-based interval doesn't fire). Catches the case where a
/// 10 k file walk finishes in 5 s — still gets two progress lines.
const PROGRESS_EVERY_FILES: u64 = 250;

/// Directory names that are unconditionally pruned during the walk —
/// ripgrep parity even when the source tree has no `.git` (and
/// therefore no honoured `.gitignore`). Build outputs, vendor dirs,
/// virtualenvs, IDE caches.  Gate-keeps "files seen: 3268" for trees
/// where the actual code tree is ~10 files.
const SKIP_DIRS: &[&str] = &[
    "target",       // Rust / Cargo
    "node_modules", // JS / TS
    "dist",         // generic + Python sdist
    "build",        // CMake / generic
    "out",          // generic
    ".venv",
    "venv",        // Python virtualenvs
    "__pycache__", // Python bytecode
    ".next",
    ".nuxt",  // Next / Nuxt
    ".cache", // tooling caches
    "vendor", // Go / Ruby
    "Pods",   // CocoaPods (iOS)
    ".gradle",
    ".mvn", // JVM
    ".idea",
    ".vscode", // IDE state (not code)
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VectorCompression {
    /// Enable PQ when at least 1,024 symbol vectors exist; exact HNSW below that.
    #[default]
    Auto,
    /// Train Product Quantization codebooks (~16x smaller resident vectors)
    /// whenever at least 256 vectors exist.
    Pq,
    /// Store uncompressed f32 vectors in the persistent HNSW index.
    None,
}

impl VectorCompression {
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "pq" => Ok(Self::Pq),
            "none" => Ok(Self::None),
            other => {
                anyhow::bail!("unknown --vector-compression `{other}`; expected auto, pq, or none")
            }
        }
    }

    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Pq => "pq",
            Self::None => "none",
        }
    }
}

/// Default byte cap above which structured data blobs (`.json`, `.jsonl`,
/// `.csv`, etc.) are skipped during walk unless `--include-data-files` is set.
pub const DEFAULT_MAX_DATA_FILE_BYTES: u64 = 65_536;

#[derive(Debug, Clone)]
pub struct IngestOptions {
    pub source_root: PathBuf,
    /// KB directory.  Threaded down so the checkpoint file
    /// (`.ingest-state.json`) and the quality-progress file land
    /// alongside the engine's RocksDB state.
    pub kb_dir: PathBuf,
    /// When false, PDFs / DOCX / XLSX are skipped (default tier
    /// minus the binary doc decoders, useful if those crates fail
    /// to compile on a particular platform). Effectively forced
    /// false when this crate is built without
    /// `--features native-binary-docs`.
    pub include_binary_docs: bool,
    /// Pass-through to engine `CodeIndexOptions::force_reparse` —
    /// ignore the content-hash gate and re-parse every file.
    pub force_reparse: bool,
    /// When true, opens the KB with `WalSyncModeConfig::Sync` (fsync
    /// every write — slow but durable). Default `false` uses
    /// `WalSyncModeConfig::Async` for 10–100× throughput, accepting
    /// that a crash mid-ingest may corrupt the regenerable index.
    pub durable_writes: bool,
    /// When true, populate `body_vec` on `_hdb_code_symbols` and build
    /// the persistent `DocChunk` vector index using the selected preset.
    pub with_embeddings: bool,
    /// Embedding model preset (`bge-small-en-v1.5`, `multilingual-e5-small`, etc.).
    pub embed_model: crate::embedder::EmbedModelPreset,
    /// When true, ingest lockfiles and large `.json`/`.jsonl`/`.csv`/`.xml` blobs.
    pub include_data_files: bool,
    /// Byte threshold above which data files are skipped when `include_data_files == false`.
    pub max_data_file_bytes: u64,
    /// When true, the binary's parent invocation runs the fast pass
    /// synchronously (no embeddings) and then spawns a detached child
    /// to do the embedding pass. The user gets back control after
    /// ~26 s on the pilot corpus instead of ~3 m 15 s. Progress is
    /// surfaced via `status --source X`. Recommended for repos with
    /// >~1 k files where a blocking embedding pass is awkward. See
    /// > `crate::quality` for the progress-file contract.
    pub background_quality: bool,
    /// Skip the post-ingest exact text-to-symbol linker. The linker
    /// creates high-quality cross-modal MENTIONS edges, but on very
    /// large portfolio KBs it can dominate ingest wall time and
    /// temporary disk usage. Code graph, doc graph, and distill cards
    /// are still built.
    pub skip_linker: bool,
    /// Skip the engine's corpus-wide cross-file reference resolution pass.
    pub skip_cross_file_resolve: bool,
    /// Skip materialising `_hdb_code_symbol_refs` during `code_index`.
    pub skip_code_refs: bool,
    /// Skip the engine code-graph indexer entirely. Source rows are
    /// still stored in `src`, and docs/Markdown GraphRAG still runs.
    pub skip_code_graph: bool,
    /// Optional targeted relative paths for incremental ingest (`None` = full walk).
    pub only_paths: Option<Vec<String>>,
    /// Compression mode for the persistent symbol HNSW index (`auto|pq|none`).
    pub vector_compression: VectorCompression,
    /// Optional target Nano CoW branch (`None` / `"main"` / `"auto"` / branch name).
    pub branch: Option<String>,
    /// Parent branch when creating or resetting a non-main CoW branch (defaults to `"main"`).
    pub from_branch: Option<String>,
    /// Drop and recreate the non-main CoW branch before applying updates.
    pub reset_branch: bool,
    /// Whether this KB is a multi-repo `--mode hybrid` aggregate (enables
    /// cross-repo provenance protection during prunes).
    pub is_hybrid_kb: bool,
    /// Phase 2 — opt-in LLM distillation pass. `Some(opts)` triggers
    /// `crate::distill::build_llm_summaries` after the heuristic
    /// distill phase. `None` runs heuristic-only Phase 1 distill.
    pub llm_distill: Option<crate::distill::LlmDistillOptions>,
}

#[derive(Debug, Default)]
pub struct IngestSummary {
    pub branch: String,
    pub files_seen: u64,
    pub code_upserts: u64,
    pub doc_upserts: u64,
    pub md_doc_upserts: u64,
    pub binary_upserts: u64,
    pub files_pruned: u64,
    pub skipped: u64,
    pub skipped_data_blobs: u64,
    pub read_errors: u64,
    /// First MAX_ERROR_SAMPLES failure paths + reasons.  Empty when
    /// no errors happened.
    pub read_error_samples: Vec<String>,
    pub elapsed_ms: u128,
    pub code: Option<CodeIndexStats>,
    #[cfg(feature = "wrappers-semantic")]
    pub semantic_index: Option<crate::semantic_index::SemanticIndexStats>,
    pub docs: Option<DocStats>,
    /// Stats from Markdown frontmatter + breadcrumb projection (`DocSection` + `DocChunk`).
    pub docs_md: Option<DocStats>,
    pub artifacts_linked: u64,
    pub doc_links_added: u64,
    pub doc_vectors_indexed: usize,
    /// Stats from the post-ingest entity linker (text→symbol
    /// `MENTIONS` edges via `link_exact_qualified`).
    pub links: Option<LinkerStats>,
    /// Stats from the Layer 3 pre-distillation pass. None when the
    /// quality-child path runs (parent owns distill).
    pub distill: Option<DistillSummary>,
    /// Stats from the Phase 2 LLM-distill pass (opt-in via
    /// `--with-llm-distill`).
    pub llm_distill: Option<LlmDistillSummary>,
}

/// Summary of the Layer 3 distill pass — small subset of the full
/// `crate::distill::DistillStats` that we surface to operators.
#[derive(Debug, Default, Clone)]
#[allow(dead_code)]
pub struct DistillSummary {
    pub symbols_written: usize,
    pub symbols_unchanged: usize,
    pub files_written: usize,
    pub pagerank_iters: u32,
    pub pagerank_converged: bool,
}

/// Phase 2 LLM-distill pass summary — token totals come from the
/// upstream chat endpoint's `usage` field.
#[derive(Debug, Default, Clone)]
#[allow(dead_code)]
pub struct LlmDistillSummary {
    pub written: usize,
    pub unchanged: usize,
    pub failed: usize,
    pub total_prompt_tokens: u64,
    pub total_completion_tokens: u64,
}

#[derive(Debug)]
enum Class<'a> {
    Code(&'a str), // engine `lang` tag — must match `Language::from_name`
    /// Files that benefit from BOTH a code-graph parse (so headings
    /// become navigable symbols via `helios_lsp_document_symbols`)
    /// AND a graph-rag doc projection with heading-aware chunking
    /// (so `helios_graphrag_search` can return the smallest matching
    /// `DocChunk` instead of the whole file). Currently markdown.
    CodeAndDoc(&'a str),
    Text,
    Notebook, // .ipynb — extract code cells, classify by metadata.kernelspec
    Pdf,
    Docx,
    Xlsx,
    Skip,
}

fn classify(path: &Path) -> Class<'static> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    let ext = match ext.as_deref() {
        Some(e) => e,
        None => return Class::Skip,
    };
    match ext {
        "rs" => Class::Code("rust"),
        "py" => Class::Code("python"),
        "ts" => Class::Code("typescript"),
        "tsx" => Class::Code("tsx"),
        "js" | "mjs" | "cjs" => Class::Code("javascript"),
        "go" => Class::Code("go"),
        "sql" => Class::Code("sql"),
        "bash" | "sh" | "zsh" => Class::Code("bash"),
        "md" | "markdown" => Class::CodeAndDoc("markdown"),
        // Notebook — special-cased extractor (see `extract_ipynb`).
        "ipynb" => Class::Notebook,
        // Schema/IDL files: registered grammars cover graphql; the rest
        // fall back to text retrieval.
        "graphql" | "gql" => Class::Text, // schema text — searchable
        "proto" | "thrift" => Class::Text, // IDL — searchable
        // Text class — flat retrieval via graph_rag_ingest_docs + provenance for ops configs.
        "txt" | "rst" | "tex" | "org" | "log" | "toml" | "yaml" | "yml" | "json" | "ini"
        | "cfg" | "conf" | "env" | "properties" | "ps1" | "tf" | "hcl" | "service" => Class::Text,
        "pdf" => Class::Pdf,
        "docx" => Class::Docx,
        "xlsx" | "xlsm" => Class::Xlsx,
        _ => Class::Skip,
    }
}

fn table_exists(db: &EmbeddedDatabase, table: &str) -> bool {
    db.query(&format!("SELECT 1 FROM {table} LIMIT 1"), &[])
        .is_ok()
}

fn bootstrap_base_tables_on_main(db: &EmbeddedDatabase) -> Result<()> {
    ensure_tables(db)?;
    if !table_exists(db, "_hdb_code_files") {
        let mut bootstrap_opts = CodeIndexOptions::for_table(SOURCE_TABLE);
        bootstrap_opts.only_paths = Some(Vec::new());
        let _ = db.code_index(bootstrap_opts);
    }
    if !table_exists(db, "_hdb_graph_nodes") {
        let _ = heliosdb_nano::graph_rag::schema::ensure_tables(db);
    }
    let _ = crate::distill::ensure_tables(db);
    let _ = crate::distill::ensure_atlas_table(db);
    Ok(())
}

pub fn ingest(db: &EmbeddedDatabase, opts: IngestOptions) -> Result<IngestSummary> {
    let target_branch =
        crate::kb::resolve_branch_arg(opts.branch.as_deref(), Some(&opts.source_root))?;
    let parent_branch =
        crate::kb::sanitize_branch_name(opts.from_branch.as_deref().unwrap_or("main"))?;

    if target_branch == "main" {
        return ingest_on_active_branch(db, opts);
    }

    // Bootstrap shared base tables & secondary indexes on `main` BEFORE creating
    // or branching into a CoW overlay (secondary CREATE INDEX is main-only).
    bootstrap_base_tables_on_main(db)?;

    if opts.reset_branch {
        let _ = db.drop_branch(&target_branch);
        #[cfg(feature = "wrappers-semantic")]
        crate::semantic_index::drop_branch_vector_indexes(db, &target_branch);
    }

    db.execute(&format!(
        "CREATE BRANCH IF NOT EXISTS {target_branch} FROM {parent_branch}"
    ))
    .with_context(|| format!("create CoW branch `{target_branch}` from `{parent_branch}`"))?;

    let mut summary = crate::kb::with_branch_scope(db, Some(&target_branch), || {
        ingest_on_active_branch(db, opts)
    })?;
    summary.branch = target_branch;
    Ok(summary)
}

fn ingest_on_active_branch(db: &EmbeddedDatabase, opts: IngestOptions) -> Result<IngestSummary> {
    let started = Instant::now();
    let active_branch = db.current_branch();
    let is_main_branch = active_branch == "main";
    let mut summary = IngestSummary {
        branch: active_branch,
        ..Default::default()
    };

    if opts.with_embeddings && !cfg!(feature = "code-embed") {
        anyhow::bail!(
            "--with-embeddings requires building heliosdb-codekb-mcp with the `code-embed` feature"
        );
    }

    ensure_tables(db)?;
    let _ = crate::embedder::save_kb_embed_model(db, opts.embed_model);

    // Resume-on-interrupt checkpoint — scoped to `main` so branch delta overlays
    // never interfere with `main`'s checkpoint state.
    let prior = if is_main_branch {
        crate::checkpoint::read(&opts.kb_dir)?
    } else {
        None
    };
    let resume_from = prior.as_ref().map(|cp| cp.phase);
    let source_root_str = canonical_root_key(&opts.source_root);
    if let Some(ref cp) = prior {
        eprintln!(
            "ingest: resuming from interrupted run (left at phase = {:?}, started {} s ago)",
            cp.phase,
            crate::quality::now_secs().saturating_sub(cp.started_at_secs),
        );
    }

    // Background-quality child path: parent already populated `src`
    // and `docs`. Skipping the re-walk in the child avoids redundant
    // filesystem traversal + per-file upserts that the parent already
    // committed.
    let is_quality_child = std::env::var(crate::quality::PROGRESS_ENV).is_ok();
    let mut src_pruned: u64 = 0;
    let mut code_only_paths: Option<Vec<String>> = None;

    if !is_quality_child {
        if let Some(ref raw_only) = opts.only_paths {
            let normalized = normalize_only_paths(&opts.source_root, raw_only);
            let txn = TxnGuard::begin(db)?;
            let only_res = upsert_only_paths(db, &opts, &normalized, &mut summary);
            match only_res {
                Ok(res) => {
                    txn.commit()?;
                    src_pruned = res.src_pruned;
                    if !res.src_paths.is_empty() {
                        code_only_paths = Some(res.src_paths);
                    }
                    if !res.stale_doc_paths.is_empty() {
                        let _ = prune_doc_graph_nodes(db, &res.stale_doc_paths);
                    }
                }
                Err(e) => {
                    let _ = txn.rollback();
                    return Err(e);
                }
            }
            eprintln!(
                "ingest phase: incremental walk done in {:.1} s ({} files inspected, {} pruned)",
                started.elapsed().as_secs_f64(),
                normalized.len(),
                summary.files_pruned,
            );
        } else {
            // Skip the walk if a prior run already finished it (resume
            // from CodeIndex or later). We trust the existing `src` /
            // `docs` row counts; a fresh walk would replay them
            // idempotently anyway, but skipping saves the wall time.
            let skip_walk = matches!(
                resume_from,
                Some(crate::checkpoint::Phase::CodeIndex)
                    | Some(crate::checkpoint::Phase::GraphRag)
                    | Some(crate::checkpoint::Phase::Distill)
            );

            if skip_walk {
                summary.code_upserts = table_row_count(db, SOURCE_TABLE);
                summary.doc_upserts = table_row_count(db, DOCS_TABLE);
                summary.md_doc_upserts = table_row_count(db, DOCS_MD_TABLE);
                eprintln!(
                    "ingest phase: walk skipped (resume) — trusting existing src/docs rows ({} src, {} docs, {} docs_md)",
                    summary.code_upserts, summary.doc_upserts, summary.md_doc_upserts,
                );
            } else {
                // Mark walk in-flight before touching disk so a kill
                // during the walk leaves a checkpoint to resume from.
                if is_main_branch {
                    crate::checkpoint::begin(
                        &opts.kb_dir,
                        &source_root_str,
                        crate::checkpoint::Phase::Walk,
                    )?;
                }
                let txn = TxnGuard::begin(db)?;
                let walk_result = walk_and_upsert(db, &opts, &mut summary);
                match walk_result {
                    Ok(seen) => {
                        let prune_res = prune_after_full_walk(
                            db,
                            &source_root_str,
                            opts.is_hybrid_kb,
                            &seen,
                            &mut summary,
                        );
                        match prune_res {
                            Ok(pruned) => {
                                txn.commit()?;
                                src_pruned = pruned.src_pruned;
                                if !pruned.stale_doc_paths.is_empty() {
                                    let _ = prune_doc_graph_nodes(db, &pruned.stale_doc_paths);
                                }
                            }
                            Err(e) => {
                                let _ = txn.rollback();
                                return Err(e);
                            }
                        }
                    }
                    Err(e) => {
                        let _ = txn.rollback();
                        return Err(e);
                    }
                }
            }
        }
    } else {
        // Quality child: probe row counts so the rest of the
        // function still gates on "there is something to index".
        summary.code_upserts = table_row_count(db, SOURCE_TABLE);
        summary.doc_upserts = table_row_count(db, DOCS_TABLE);
        summary.md_doc_upserts = table_row_count(db, DOCS_MD_TABLE);
        eprintln!(
            "ingest phase (quality-child): skipping walk; trusting existing src/docs rows ({} src, {} docs, {} docs_md)",
            summary.code_upserts, summary.doc_upserts, summary.md_doc_upserts,
        );
    }

    // Step 2: run the code-graph indexer over the `src` table.
    let skip_code_index_for_resume = !is_quality_child
        && matches!(
            resume_from,
            Some(crate::checkpoint::Phase::GraphRag) | Some(crate::checkpoint::Phase::Distill)
        );
    let has_targeted_code_work = match (&opts.only_paths, &code_only_paths) {
        (Some(_), Some(paths)) => !paths.is_empty(),
        (Some(_), None) => false,
        (None, _) => summary.code_upserts > 0 || src_pruned > 0,
    };

    if opts.skip_code_graph && (summary.code_upserts > 0 || src_pruned > 0) {
        eprintln!("ingest phase: code-graph skipped (--skip-code-graph)");
    } else if skip_code_index_for_resume {
        eprintln!("ingest phase: code-graph skipped (resume past CodeIndex)");
    } else if has_targeted_code_work {
        if !is_quality_child && is_main_branch {
            crate::checkpoint::advance(
                &opts.kb_dir,
                &source_root_str,
                crate::checkpoint::Phase::CodeIndex,
            )?;
        }
        eprintln!(
            "ingest phase: walk done in {:.1} s ({} files upserted) — \
             starting code-graph indexer (parse + symbol extract + write to _hdb_code_*){}",
            started.elapsed().as_secs_f64(),
            summary.code_upserts,
            if opts.with_embeddings {
                " + body embeddings"
            } else {
                ""
            }
        );
        let code_started = Instant::now();
        let mut cio = CodeIndexOptions::for_table(SOURCE_TABLE);
        cio.embed_bodies = opts.with_embeddings;
        cio.force_reparse = opts.force_reparse;
        cio.skip_cross_file_resolve = opts.skip_cross_file_resolve;
        cio.skip_symbol_refs = opts.skip_code_refs;
        cio.only_paths = code_only_paths;

        // Bulk-write the code-graph: bypass per-row FK validation and put the
        // storage layer in bulk-load mode for the duration of `code_index`.
        // The KB is regenerable from source, and Nano 5.0 supports
        // `SET helios.fk_validation = 'off'` (falling back to deferred on
        // older engines). Reset both after so settings don't leak.
        let bulk_enabled = db.execute("SET bulk_load_mode = true").is_ok();
        let fk_mode = if db.execute("SET helios.fk_validation = 'off'").is_ok() {
            Some("off")
        } else if db.execute("SET fk_validation = deferred").is_ok() {
            Some("deferred")
        } else {
            None
        };
        if bulk_enabled || fk_mode.is_some() {
            eprintln!(
                "ingest phase: code-graph bulk-write mode (bulk_load_mode={}, fk_validation={})",
                bulk_enabled,
                fk_mode.unwrap_or("engine-default")
            );
        }

        let result = if opts.with_embeddings {
            run_code_index_with_inproc_embedder(db, cio, opts.embed_model)
        } else {
            db.code_index(cio)
        };
        if bulk_enabled {
            let _ = db.execute("SET bulk_load_mode = false");
        }
        match fk_mode {
            Some("off") => {
                let _ = db.execute("RESET helios.fk_validation");
            }
            Some("deferred") => {
                let _ = db.execute("RESET fk_validation");
            }
            _ => {}
        }

        match result.map_err(anyhow::Error::from) {
            Ok(s) => {
                summary.code = Some(s);
                eprintln!(
                    "ingest phase: code-graph done in {:.1} s",
                    code_started.elapsed().as_secs_f64()
                );
            }
            Err(e) => {
                eprintln!("ingest warning: code_index failed: {e}");
                tracing::warn!("code_index failed: {e}");
            }
        }

        #[cfg(feature = "wrappers-semantic")]
        if opts.with_embeddings {
            let vec_started = Instant::now();
            match crate::semantic_index::build_symbol_vector_index(db, opts.vector_compression) {
                Ok(Some(vstats)) => {
                    eprintln!(
                        "ingest phase: persistent vector index done in {:.1} s — {} vectors (dim={}, pq={}, ram_vec_bytes={})",
                        vec_started.elapsed().as_secs_f64(),
                        vstats.vectors,
                        vstats.dimension,
                        vstats.pq_active,
                        vstats.ram_vector_bytes,
                    );
                    summary.semantic_index = Some(vstats);
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!("ingest warning: build_symbol_vector_index failed: {e}");
                    tracing::warn!("build_symbol_vector_index failed: {e}");
                }
            }
        }
    }

    // Step 3: run the graph-rag doc ingester (row docs + breadcrumb Markdown)
    // and entity / artifact / doc-link passes.
    let has_row_docs = summary.doc_upserts + summary.binary_upserts > 0;
    let has_md_docs = summary.md_doc_upserts > 0;
    let skip_graphrag_for_resume = matches!(resume_from, Some(crate::checkpoint::Phase::Distill));
    #[allow(unused_variables, unused_assignments)]
    let mut md_docs_updated_count: u64 = 0;

    if !is_quality_child && !skip_graphrag_for_resume && (has_row_docs || has_md_docs) {
        if is_main_branch {
            crate::checkpoint::advance(
                &opts.kb_dir,
                &source_root_str,
                crate::checkpoint::Phase::GraphRag,
            )?;
        }
        eprintln!(
            "ingest phase: starting graph-rag doc projection ({} row-mode + {} heading-mode docs)",
            summary.doc_upserts + summary.binary_upserts,
            summary.md_doc_upserts,
        );
        let docs_started = Instant::now();
        if has_row_docs {
            let opts2 = IngestDocsOptions {
                source_table: DOCS_TABLE.to_string(),
                id_col: "path".to_string(),
                text_col: "content".to_string(),
                title_col: None,
                chunk_by: ChunkStrategy::Row,
                ..Default::default()
            };
            match db.graph_rag_ingest_docs(&opts2) {
                Ok(s) => summary.docs = Some(s),
                Err(e) => {
                    eprintln!("ingest warning: graph_rag_ingest_docs(row) failed: {e}");
                    tracing::warn!("graph_rag_ingest_docs(row) failed: {e}");
                }
            }
        }
        if has_md_docs {
            match load_markdown_rows(db) {
                Ok(md_rows) => {
                    match crate::frontmatter::project_markdown_docs_bulk(
                        db,
                        &source_root_str,
                        opts.embed_model.as_str(),
                        &md_rows,
                    ) {
                        Ok(md_stats) => {
                            md_docs_updated_count = md_stats.docs_updated;
                            summary.docs_md = Some(DocStats {
                                nodes_added: md_stats.sections_inserted + md_stats.chunks_inserted,
                                edges_added: md_stats.chunks_inserted,
                                rows_seen: md_stats.docs_seen,
                                rows_skipped: md_stats.docs_skipped_unchanged,
                            });
                        }
                        Err(e) => {
                            eprintln!("ingest warning: project_markdown_docs_bulk failed: {e}");
                            tracing::warn!("project_markdown_docs_bulk failed: {e}");
                        }
                    }
                }
                Err(e) => {
                    eprintln!("ingest warning: load_markdown_rows failed: {e}");
                    tracing::warn!("load_markdown_rows failed: {e}");
                }
            }
        }
        eprintln!(
            "ingest phase: graph-rag done in {:.1} s",
            docs_started.elapsed().as_secs_f64()
        );
    }

    // Step 3b: entity linker (text->symbol MENTIONS) + virtual artifact / doc-link linker.
    // Runs on mixed/hybrid repos even if only code files or only docs updated in this pass.
    let graph_nodes_present = table_row_count(db, "_hdb_graph_nodes") > 0;
    if !is_quality_child
        && !skip_graphrag_for_resume
        && !opts.skip_linker
        && (has_row_docs || has_md_docs || summary.code_upserts > 0 || graph_nodes_present)
    {
        let link_started = Instant::now();
        if has_row_docs || has_md_docs {
            match crate::linker::link_mentions_bulk(db) {
                Ok(stats) => {
                    eprintln!(
                        "ingest phase: linker done in {:.1} s — {} MENTIONS edges added (bulk)",
                        link_started.elapsed().as_secs_f64(),
                        stats.mentions_added
                    );
                    summary.links = Some(stats);
                }
                Err(e) => {
                    eprintln!("ingest warning: link_mentions_bulk failed: {e}");
                    tracing::warn!("link_mentions_bulk failed: {e}");
                }
            }
        }
        match crate::linker::link_artifacts_and_docs_bulk(db) {
            Ok(astats) => {
                summary.artifacts_linked = astats.artifact_nodes;
                summary.doc_links_added = astats.doc_links_edges;
                if astats.artifact_nodes > 0 || astats.doc_links_edges > 0 {
                    eprintln!(
                        "ingest phase: artifact/doc linker — {} Artifact nodes, {} refs, {} doc links, {} resolved targets",
                        astats.artifact_nodes,
                        astats.references_artifact_edges,
                        astats.doc_links_edges,
                        astats.resolves_to_edges
                    );
                }
            }
            Err(e) => {
                eprintln!("ingest warning: link_artifacts_and_docs_bulk failed: {e}");
                tracing::warn!("link_artifacts_and_docs_bulk failed: {e}");
            }
        }
    }

    // Step 3b+: persistent DocChunk PQ-HNSW vector index (`0xC0DE_0002`)
    #[cfg(not(all(feature = "wrappers-semantic", feature = "code-embed")))]
    let _ = md_docs_updated_count;
    #[cfg(all(feature = "wrappers-semantic", feature = "code-embed"))]
    if !is_quality_child && !skip_graphrag_for_resume && opts.with_embeddings {
        let doc_vec_index_id =
            crate::semantic_index::doc_chunk_vec_index_id_for_branch(&db.current_branch());
        let needs_doc_vecs = md_docs_updated_count > 0
            || table_row_count(db, "_hdb_graph_nodes") > 0
                && !heliosdb_nano::vector::PersistentVectorIndex::exists(
                    db.storage.db().as_ref(),
                    doc_vec_index_id,
                )
                .unwrap_or(false);
        if needs_doc_vecs {
            match CodeKbEmbedder::try_new(opts.embed_model) {
                Ok(embedder) => match crate::semantic_index::build_doc_chunk_vector_index(
                    db,
                    opts.vector_compression,
                    &embedder,
                ) {
                    Ok(Some(vstats)) => {
                        summary.doc_vectors_indexed = vstats.vectors;
                        eprintln!(
                            "ingest phase: DocChunk vector index done — {} vectors (dim={}, pq={})",
                            vstats.vectors, vstats.dimension, vstats.pq_active
                        );
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("ingest warning: build_doc_chunk_vector_index failed: {e}");
                        tracing::warn!("build_doc_chunk_vector_index failed: {e}");
                    }
                },
                Err(e) => {
                    eprintln!("ingest warning: init embedder for DocChunk index failed: {e}");
                }
            }
        }
    }

    // Step 3c — pre-distillation (Layer 3). Runs unconditionally for
    // code-bearing KBs (including code-only repos with zero docs/markdown).
    let has_code_symbols = !opts.skip_code_graph
        && (summary.code_upserts > 0
            || src_pruned > 0
            || table_row_count(db, "_hdb_code_symbols") > 0);
    if !is_quality_child && has_code_symbols {
        if is_main_branch {
            crate::checkpoint::advance(
                &opts.kb_dir,
                &source_root_str,
                crate::checkpoint::Phase::Distill,
            )?;
        }
        let distill_started = Instant::now();
        // Order matters: symbol cards first (PageRank's per-symbol
        // doc1l projection wants them already in place for the
        // repomap top-symbol JSON).
        let sym_stats = match crate::distill::build_symbol_cards(db) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("ingest warning: distill::build_symbol_cards failed: {e}");
                tracing::warn!("distill::build_symbol_cards failed: {e}");
                crate::distill::DistillStats::default()
            }
        };
        let repo_stats = match crate::distill::build_repomap_cards(db) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("ingest warning: distill::build_repomap_cards failed: {e}");
                tracing::warn!("distill::build_repomap_cards failed: {e}");
                crate::distill::DistillStats::default()
            }
        };
        eprintln!(
            "ingest phase: distill done in {:.1} s — {} symbol cards ({} unchanged, scanned {}), \
             {} file cards (pagerank {} iters, converged={})",
            distill_started.elapsed().as_secs_f64(),
            sym_stats.symbols_written,
            sym_stats.symbols_unchanged,
            sym_stats.symbols_scanned,
            repo_stats.files_written,
            repo_stats.pagerank_iters,
            repo_stats.pagerank_converged,
        );
        summary.distill = Some(DistillSummary {
            symbols_written: sym_stats.symbols_written,
            symbols_unchanged: sym_stats.symbols_unchanged,
            files_written: repo_stats.files_written,
            pagerank_iters: repo_stats.pagerank_iters,
            pagerank_converged: repo_stats.pagerank_converged,
        });

        // Phase 2 — opt-in LLM distillation.
        if let Some(ref llm_opts) = opts.llm_distill {
            let llm_started = Instant::now();
            eprintln!(
                "ingest phase: LLM distill starting — endpoint={} model={} concurrency={}",
                llm_opts.endpoint, llm_opts.model, llm_opts.concurrency
            );
            match crate::distill::build_llm_summaries(db, llm_opts) {
                Ok(stats) => {
                    eprintln!(
                        "ingest phase: LLM distill done in {:.1} s — {}/{} written ({} unchanged, {} failed), \
                         tokens prompt={} completion={}",
                        llm_started.elapsed().as_secs_f64(),
                        stats.written,
                        stats.candidates,
                        stats.unchanged,
                        stats.failed,
                        stats.total_prompt_tokens,
                        stats.total_completion_tokens,
                    );
                    summary.llm_distill = Some(LlmDistillSummary {
                        written: stats.written,
                        unchanged: stats.unchanged,
                        failed: stats.failed,
                        total_prompt_tokens: stats.total_prompt_tokens,
                        total_completion_tokens: stats.total_completion_tokens,
                    });
                }
                Err(e) => {
                    eprintln!("ingest warning: build_llm_summaries failed: {e}");
                    tracing::warn!("build_llm_summaries failed: {e}");
                }
            }
        }
    }

    // Unified PageRank KB Atlas runs on prose-only, code-only, and hybrid KBs alike.
    if !is_quality_child {
        if let Err(e) = crate::distill::build_kb_atlas(db) {
            eprintln!("ingest warning: distill::build_kb_atlas failed: {e}");
            tracing::warn!("distill::build_kb_atlas failed: {e}");
        }
    }

    // All phases done — clear the resume checkpoint so the next
    // ingest doesn't think it's resuming. Quality-child path and non-main
    // branch overlays do not own `main`'s checkpoint.
    if !is_quality_child && is_main_branch {
        let _ = crate::checkpoint::clear(&opts.kb_dir);
    }

    summary.elapsed_ms = started.elapsed().as_millis();
    Ok(summary)
}

#[derive(Clone)]
struct ProvenanceRecord {
    rel_path: String,
    file_kind: &'static str,
    last_commit_epoch: Option<i64>,
    content_hash: String,
}

#[derive(Default)]
struct SeenPaths {
    src: HashSet<String>,
    docs: HashSet<String>,
    md: HashSet<String>,
    provenance: Vec<ProvenanceRecord>,
}

impl SeenPaths {
    fn all_walked(&self) -> HashSet<String> {
        let mut all = HashSet::with_capacity(self.src.len() + self.docs.len() + self.md.len());
        all.extend(self.src.iter().cloned());
        all.extend(self.docs.iter().cloned());
        all.extend(self.md.iter().cloned());
        all
    }
}

struct PruneOutcome {
    src_pruned: u64,
    stale_doc_paths: Vec<String>,
}

struct OnlyPathsOutcome {
    src_pruned: u64,
    src_paths: Vec<String>,
    stale_doc_paths: Vec<String>,
}

fn table_row_count(db: &EmbeddedDatabase, table: &str) -> u64 {
    let sql = format!("SELECT count(*) FROM {table}");
    let Ok(rows) = db.query(&sql, &[]) else {
        return 0;
    };
    match rows.first().and_then(|r| r.values.first()) {
        Some(Value::Int4(v)) if *v >= 0 => *v as u64,
        Some(Value::Int8(v)) if *v >= 0 => *v as u64,
        Some(Value::Int2(v)) if *v >= 0 => *v as u64,
        _ => 0,
    }
}

fn normalize_only_paths(root: &Path, raw: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(raw.len());
    let mut dedup = HashSet::new();
    for item in raw {
        let p = Path::new(item.trim());
        let rel = if p.is_absolute() {
            p.strip_prefix(root).unwrap_or(p)
        } else {
            p
        };
        let mut s = rel.to_string_lossy().replace('\\', "/");
        while let Some(stripped) = s.strip_prefix("./") {
            s = stripped.to_string();
        }
        while let Some(stripped) = s.strip_prefix('/') {
            s = stripped.to_string();
        }
        if !s.is_empty() && dedup.insert(s.clone()) {
            out.push(s);
        }
    }
    out
}

fn is_skipped_rel_path(rel: &str) -> bool {
    rel.split('/').any(|comp| {
        comp == ".helios-kb"
            || comp == ".helios-index"
            || comp.starts_with('.') && comp != "."
            || SKIP_DIRS.contains(&comp)
    })
}

fn delete_path_from_table(db: &EmbeddedDatabase, table: &str, path: &str) -> Result<u64> {
    let sql = format!("DELETE FROM {table} WHERE path = $1");
    match db.execute_params(&sql, &[Value::String(path.to_string())]) {
        Ok(n) => Ok(n),
        Err(_) => Ok(0),
    }
}

fn prune_stale_table(
    db: &EmbeddedDatabase,
    table: &str,
    keep: &HashSet<String>,
) -> Result<Vec<String>> {
    let sql = format!("SELECT path FROM {table}");
    let Ok(rows) = db.query(&sql, &[]) else {
        return Ok(Vec::new());
    };
    let mut stale = Vec::new();
    for row in rows {
        if let Some(Value::String(p)) = row.values.first() {
            if !keep.contains(p) {
                stale.push(p.clone());
            }
        }
    }
    for p in &stale {
        let del = format!("DELETE FROM {table} WHERE path = $1");
        let _ = db.execute_params(&del, &[Value::String(p.clone())]);
    }
    Ok(stale)
}

fn prune_after_full_walk(
    db: &EmbeddedDatabase,
    repo_root: &str,
    is_hybrid_kb: bool,
    seen: &SeenPaths,
    summary: &mut IngestSummary,
) -> Result<PruneOutcome> {
    let all_walked = seen.all_walked();
    let other_repo_paths = load_other_repo_provenance_paths(db, repo_root, is_hybrid_kb);
    let _ = prune_repo_provenance(db, repo_root, &all_walked);

    let mut keep_src = seen.src.clone();
    keep_src.extend(other_repo_paths.iter().cloned());
    let mut keep_docs = seen.docs.clone();
    keep_docs.extend(other_repo_paths.iter().cloned());
    let mut keep_md = seen.md.clone();
    keep_md.extend(other_repo_paths.iter().cloned());

    let stale_src = prune_stale_table(db, SOURCE_TABLE, &keep_src)?;
    for p in &stale_src {
        let _ = delete_path_from_table(db, "_hdb_plugin_repomap_cards", p);
    }
    let mut stale_docs = prune_stale_table(db, DOCS_TABLE, &keep_docs)?;
    let stale_md = prune_stale_table(db, DOCS_MD_TABLE, &keep_md)?;
    stale_docs.extend(stale_md);

    let total_pruned = (stale_src.len() + stale_docs.len()) as u64;
    summary.files_pruned += total_pruned;
    Ok(PruneOutcome {
        src_pruned: stale_src.len() as u64,
        stale_doc_paths: stale_docs,
    })
}

fn prune_doc_graph_nodes(db: &EmbeddedDatabase, doc_paths: &[String]) -> Result<()> {
    if doc_paths.is_empty() {
        return Ok(());
    }
    let Ok(rows) = db.query(
        "SELECT node_id, source_ref FROM _hdb_graph_nodes WHERE source_ref LIKE 'doc:%'",
        &[],
    ) else {
        return Ok(());
    };
    let mut target_ids: Vec<i64> = Vec::new();
    for row in rows {
        let nid = match row.values.first() {
            Some(Value::Int8(n)) => *n,
            Some(Value::Int4(n)) => *n as i64,
            Some(Value::Int2(n)) => *n as i64,
            _ => continue,
        };
        let Some(Value::String(sref)) = row.values.get(1) else {
            continue;
        };
        let matches = doc_paths.iter().any(|p| {
            let exact = format!("doc:{p}");
            sref == &exact || sref.starts_with(&format!("{exact}:"))
        });
        if matches {
            target_ids.push(nid);
        }
    }
    for chunk in target_ids.chunks(250) {
        let csv = chunk
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let _ = db.execute(&format!(
            "DELETE FROM _hdb_graph_edges WHERE from_node IN ({csv})"
        ));
        let _ = db.execute(&format!(
            "DELETE FROM _hdb_graph_edges WHERE to_node IN ({csv})"
        ));
        let _ = db.execute(&format!(
            "DELETE FROM _hdb_graph_nodes WHERE node_id IN ({csv})"
        ));
    }
    for rel in doc_paths {
        let _ = db.execute_params(
            "DELETE FROM _hdb_plugin_doc_meta WHERE rel_path = $1",
            &[Value::String(rel.clone())],
        );
    }
    Ok(())
}

fn upsert_only_paths(
    db: &EmbeddedDatabase,
    opts: &IngestOptions,
    rel_paths: &[String],
    summary: &mut IngestSummary,
) -> Result<OnlyPathsOutcome> {
    let repo_root_key = canonical_root_key(&opts.source_root);
    let other_repo_paths = load_other_repo_provenance_paths(db, &repo_root_key, opts.is_hybrid_kb);
    let git_epochs = git_commit_epochs(&opts.source_root);
    let linguist_skip = load_linguist_generated_globset(&opts.source_root);
    let mut seen = SeenPaths::default();
    let mut src_paths: Vec<String> = Vec::new();
    let mut src_pruned: u64 = 0;
    let mut stale_doc_paths: Vec<String> = Vec::new();

    for rel in rel_paths {
        let abs = opts.source_root.join(rel);
        let skip_or_missing = is_skipped_rel_path(rel) || !abs.is_file();
        if skip_or_missing {
            let _ = db.execute_params(
                "DELETE FROM _hdb_plugin_file_provenance WHERE repo_root = $1 AND rel_path = $2",
                &[
                    Value::String(repo_root_key.clone()),
                    Value::String(rel.clone()),
                ],
            );
            if other_repo_paths.contains(rel) {
                continue;
            }
            let removed_src = delete_path_from_table(db, SOURCE_TABLE, rel)?;
            let removed_doc = delete_path_from_table(db, DOCS_TABLE, rel)?;
            let removed_md = delete_path_from_table(db, DOCS_MD_TABLE, rel)?;
            let _ = delete_path_from_table(db, "_hdb_plugin_repomap_cards", rel);
            if removed_src > 0 {
                src_pruned += removed_src;
                src_paths.push(rel.clone());
            } else {
                // Even if `src` lacked the row, `_hdb_code_files` may still carry it.
                src_paths.push(rel.clone());
            }
            if removed_doc > 0 || removed_md > 0 {
                stale_doc_paths.push(rel.clone());
            }
            summary.files_pruned += removed_src + removed_doc + removed_md;
            continue;
        }

        summary.files_seen += 1;
        let meta = match std::fs::metadata(&abs) {
            Ok(m) => m,
            Err(_) => {
                summary.skipped += 1;
                continue;
            }
        };
        if should_skip_data_blob(&abs, meta.len(), opts) {
            summary.skipped += 1;
            summary.skipped_data_blobs += 1;
            continue;
        }
        if meta.len() > MAX_FILE_BYTES {
            summary.skipped += 1;
            continue;
        }

        let class = classify(&abs);
        // Clean stale cross-class entries or prior doc chunks for the modified path.
        match class {
            Class::Code(_) | Class::Notebook => {
                if delete_path_from_table(db, DOCS_TABLE, rel)? > 0
                    || delete_path_from_table(db, DOCS_MD_TABLE, rel)? > 0
                {
                    stale_doc_paths.push(rel.clone());
                }
            }
            Class::CodeAndDoc(_) => {
                if delete_path_from_table(db, DOCS_TABLE, rel)? > 0 {
                    stale_doc_paths.push(rel.clone());
                }
                stale_doc_paths.push(rel.clone());
            }
            Class::Text | Class::Pdf | Class::Docx | Class::Xlsx => {
                if delete_path_from_table(db, SOURCE_TABLE, rel)? > 0 {
                    src_pruned += 1;
                    src_paths.push(rel.clone());
                }
                if delete_path_from_table(db, DOCS_MD_TABLE, rel)? > 0 {
                    stale_doc_paths.push(rel.clone());
                }
                stale_doc_paths.push(rel.clone());
            }
            Class::Skip => {}
        }

        ingest_single_file(
            db,
            opts,
            &abs,
            rel,
            class,
            linguist_skip.as_ref(),
            &git_epochs,
            summary,
            &mut seen,
        )?;
        if seen.src.contains(rel) {
            src_paths.push(rel.clone());
        }
    }

    upsert_provenance_records(db, &repo_root_key, &seen.provenance)?;

    Ok(OnlyPathsOutcome {
        src_pruned,
        src_paths,
        stale_doc_paths,
    })
}

/// Walk the source tree, classify each file, upsert into `src` /
/// `docs`. The caller wraps this in a transaction (see `ingest`).
fn walk_and_upsert(
    db: &EmbeddedDatabase,
    opts: &IngestOptions,
    summary: &mut IngestSummary,
) -> Result<SeenPaths> {
    let repo_root_key = canonical_root_key(&opts.source_root);
    let git_epochs = git_commit_epochs(&opts.source_root);
    let walker = WalkBuilder::new(&opts.source_root)
        .hidden(true) // skip dot-files / dot-dirs (incl. .git, .helios-kb)
        .require_git(false) // honour .gitignore even in non-git exports
        .git_ignore(true) // honour .gitignore
        .git_global(true) // honour ~/.config/git/ignore
        .git_exclude(true)
        .add_custom_ignore_filename(".heliosignore")
        .filter_entry(|entry| {
            // ripgrep parity: skip well-known build / vendor dirs even
            // when there's no .git (so .gitignore wouldn't catch them).
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                if let Some(name) = entry.file_name().to_str() {
                    if SKIP_DIRS.contains(&name) {
                        return false;
                    }
                }
            }
            true
        })
        .build();

    // `.gitattributes linguist-generated` honour. Loaded once before
    // the walk so we don't re-parse per file. Empty / missing →
    // `None`, and we fall back to the `is_generated_file` 4-KiB peek.
    let linguist_skip = load_linguist_generated_globset(&opts.source_root);
    let mut seen = SeenPaths::default();

    let mut last_progress_at = Instant::now();
    let mut last_progress_files: u64 = 0;
    let walk_started = Instant::now();
    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                summary.read_errors += 1;
                continue;
            }
        };

        // Periodic progress to stderr — fires whichever of {time-since-last,
        // files-since-last} threshold is hit first. Both quiet for tiny runs.
        if last_progress_at.elapsed() >= PROGRESS_INTERVAL
            || summary.files_seen.saturating_sub(last_progress_files) >= PROGRESS_EVERY_FILES
        {
            eprintln!(
                "ingest progress: walked {} files ({} code, {} text, {} doc upserted) — {:.1} s",
                summary.files_seen,
                summary.code_upserts,
                summary.doc_upserts,
                summary.binary_upserts,
                walk_started.elapsed().as_secs_f64()
            );
            last_progress_at = Instant::now();
            last_progress_files = summary.files_seen;
        }

        let path = entry.path();
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        // Skip anything inside the KB itself (defence in depth — gitignore
        // should have caught it, but the user might run ingest before
        // saving .gitignore).
        if path
            .components()
            .any(|c| c.as_os_str() == ".helios-kb" || c.as_os_str() == ".helios-index")
        {
            continue;
        }

        summary.files_seen += 1;

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => {
                summary.skipped += 1;
                continue;
            }
        };
        if should_skip_data_blob(path, meta.len(), opts) {
            summary.skipped += 1;
            summary.skipped_data_blobs += 1;
            continue;
        }
        if meta.len() > MAX_FILE_BYTES {
            summary.skipped += 1;
            continue;
        }

        let class = classify(path);
        let rel = relative_path(path, &opts.source_root);
        ingest_single_file(
            db,
            opts,
            path,
            &rel,
            class,
            linguist_skip.as_ref(),
            &git_epochs,
            summary,
            &mut seen,
        )?;
    }
    upsert_provenance_records(db, &repo_root_key, &seen.provenance)?;
    Ok(seen)
}

#[allow(clippy::too_many_arguments)]
fn ingest_single_file(
    db: &EmbeddedDatabase,
    opts: &IngestOptions,
    path: &Path,
    rel: &str,
    class: Class<'static>,
    linguist_skip: Option<&GlobSet>,
    git_epochs: &HashMap<String, i64>,
    summary: &mut IngestSummary,
    seen: &mut SeenPaths,
) -> Result<()> {
    // Generated-file skip path A: `.gitattributes linguist-generated`
    // glob match against the relative path. Same scope as the
    // content-marker check (Code / Notebook only).
    if matches!(class, Class::Code(_) | Class::Notebook) {
        if let Some(set) = linguist_skip {
            if set.is_match(rel) {
                summary.skipped += 1;
                return Ok(());
            }
        }
    }

    // Generated-file skip path B: peek the first 4 KiB for the
    // canonical "@generated" marker. Only applied to Code / Notebook classes.
    if matches!(class, Class::Code(_) | Class::Notebook) && is_generated_file(path) {
        summary.skipped += 1;
        return Ok(());
    }

    let epoch_for_file = || {
        git_epochs
            .get(rel)
            .copied()
            .or_else(|| file_mtime_epoch(path))
    };

    match class {
        Class::Code(lang) => match read_utf8_text(path) {
            Ok(Some(content)) => {
                upsert_src(db, rel, &content, lang)?;
                summary.code_upserts += 1;
                seen.src.insert(rel.to_string());
                seen.provenance.push(ProvenanceRecord {
                    rel_path: rel.to_string(),
                    file_kind: "code",
                    last_commit_epoch: epoch_for_file(),
                    content_hash: crate::distill::blake_hex(&content),
                });
            }
            Ok(None) => summary.skipped += 1,
            Err(e) => record_read_error(summary, path, &e.to_string()),
        },
        Class::CodeAndDoc(lang) => match read_utf8_text(path) {
            Ok(Some(content)) => {
                upsert_src(db, rel, &content, lang)?;
                summary.code_upserts += 1;
                upsert_doc_md(db, rel, &content)?;
                summary.md_doc_upserts += 1;
                seen.src.insert(rel.to_string());
                seen.md.insert(rel.to_string());
                seen.provenance.push(ProvenanceRecord {
                    rel_path: rel.to_string(),
                    file_kind: "markdown",
                    last_commit_epoch: epoch_for_file(),
                    content_hash: crate::distill::blake_hex(&content),
                });
            }
            Ok(None) => summary.skipped += 1,
            Err(e) => record_read_error(summary, path, &e.to_string()),
        },
        Class::Text => match read_utf8_text(path) {
            Ok(Some(content)) => {
                upsert_doc(db, rel, &content, "text")?;
                summary.doc_upserts += 1;
                seen.docs.insert(rel.to_string());
                seen.provenance.push(ProvenanceRecord {
                    rel_path: rel.to_string(),
                    file_kind: "text",
                    last_commit_epoch: epoch_for_file(),
                    content_hash: crate::distill::blake_hex(&content),
                });
            }
            Ok(None) => summary.skipped += 1,
            Err(e) => record_read_error(summary, path, &e.to_string()),
        },
        Class::Notebook => match extract_ipynb(path) {
            Ok((src_text, lang)) if !src_text.trim().is_empty() => {
                upsert_src(db, rel, &src_text, lang)?;
                summary.code_upserts += 1;
                seen.src.insert(rel.to_string());
                seen.provenance.push(ProvenanceRecord {
                    rel_path: rel.to_string(),
                    file_kind: "code",
                    last_commit_epoch: epoch_for_file(),
                    content_hash: crate::distill::blake_hex(&src_text),
                });
            }
            Ok(_) => record_read_error(summary, path, "notebook had no code cells"),
            Err(e) => record_read_error(summary, path, &e.to_string()),
        },
        Class::Pdf if opts.include_binary_docs => match extract_pdf(path) {
            Ok(text) if !text.trim().is_empty() => {
                upsert_doc(db, rel, &text, "pdf")?;
                summary.binary_upserts += 1;
                seen.docs.insert(rel.to_string());
            }
            Ok(_) => record_read_error(summary, path, "PDF produced empty text"),
            Err(e) => record_read_error(summary, path, &e.to_string()),
        },
        Class::Docx if opts.include_binary_docs => match extract_docx(path) {
            Ok(text) if !text.trim().is_empty() => {
                upsert_doc(db, rel, &text, "docx")?;
                summary.binary_upserts += 1;
                seen.docs.insert(rel.to_string());
            }
            Ok(_) => record_read_error(summary, path, "DOCX produced empty text"),
            Err(e) => record_read_error(summary, path, &e.to_string()),
        },
        Class::Xlsx if opts.include_binary_docs => match extract_xlsx(path) {
            Ok(text) if !text.trim().is_empty() => {
                upsert_doc(db, rel, &text, "xlsx")?;
                summary.binary_upserts += 1;
                seen.docs.insert(rel.to_string());
            }
            Ok(_) => record_read_error(summary, path, "XLSX produced empty text"),
            Err(e) => record_read_error(summary, path, &e.to_string()),
        },
        Class::Pdf | Class::Docx | Class::Xlsx => {
            summary.skipped += 1;
        }
        Class::Skip => {
            summary.skipped += 1;
        }
    }
    Ok(())
}

/// Tiny RAII guard around BEGIN / COMMIT / ROLLBACK so the upsert
/// loop runs inside a single transaction (Phase 2.5f).
struct TxnGuard<'a> {
    db: &'a EmbeddedDatabase,
    finished: bool,
}

impl<'a> TxnGuard<'a> {
    fn begin(db: &'a EmbeddedDatabase) -> Result<Self> {
        db.execute("BEGIN").context("BEGIN transaction")?;
        Ok(Self {
            db,
            finished: false,
        })
    }
    fn commit(mut self) -> Result<()> {
        self.db.execute("COMMIT").context("COMMIT transaction")?;
        self.finished = true;
        Ok(())
    }
    fn rollback(mut self) -> Result<()> {
        self.db
            .execute("ROLLBACK")
            .context("ROLLBACK transaction")?;
        self.finished = true;
        Ok(())
    }
}

impl<'a> Drop for TxnGuard<'a> {
    fn drop(&mut self) {
        if !self.finished {
            // Best-effort rollback if neither commit nor rollback was
            // called explicitly (e.g. panic).
            let _ = self.db.execute("ROLLBACK");
        }
    }
}

fn ensure_tables(db: &EmbeddedDatabase) -> Result<()> {
    db.execute(
        "CREATE TABLE IF NOT EXISTS src (
            path     TEXT PRIMARY KEY,
            content  TEXT,
            lang     TEXT
        )",
    )
    .context("create src table")?;
    db.execute(
        "CREATE TABLE IF NOT EXISTS docs (
            path     TEXT PRIMARY KEY,
            content  TEXT,
            kind     TEXT
        )",
    )
    .context("create docs table")?;
    db.execute(
        "CREATE TABLE IF NOT EXISTS docs_md (
            path     TEXT PRIMARY KEY,
            content  TEXT,
            kind     TEXT
        )",
    )
    .context("create docs_md table")?;
    db.execute(
        "CREATE TABLE IF NOT EXISTS _hdb_plugin_file_provenance (
            repo_root         TEXT NOT NULL,
            rel_path          TEXT NOT NULL,
            file_kind         TEXT NOT NULL,
            last_commit_epoch BIGINT,
            content_hash      TEXT NOT NULL,
            PRIMARY KEY (repo_root, rel_path)
        )",
    )
    .context("create _hdb_plugin_file_provenance table")?;
    crate::embedder::ensure_kb_meta_table(db)?;
    crate::frontmatter::ensure_doc_meta_table(db)?;
    Ok(())
}

fn canonical_root_key(root: &Path) -> String {
    if let Some(common_root) = crate::kb::resolve_git_common_repo_root(root) {
        return common_root.to_string_lossy().into_owned();
    }
    std::fs::canonicalize(root)
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn load_markdown_rows(db: &EmbeddedDatabase) -> Result<Vec<(String, String)>> {
    let rows = db.query("SELECT path, content FROM docs_md ORDER BY path ASC", &[])?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if let (Some(Value::String(p)), Some(Value::String(c))) =
            (row.values.first(), row.values.get(1))
        {
            out.push((p.clone(), c.clone()));
        }
    }
    Ok(out)
}

fn is_lockfile_name(name: &str) -> bool {
    matches!(
        name,
        "Cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "poetry.lock"
            | "uv.lock"
            | "Gemfile.lock"
            | "composer.lock"
            | "go.sum"
            | "flake.lock"
            | "Pipfile.lock"
            | "shrinkwrap.yaml"
            | "mix.lock"
            | "Podfile.lock"
            | "pubspec.lock"
    )
}

fn should_skip_data_blob(path: &Path, byte_len: u64, opts: &IngestOptions) -> bool {
    if opts.include_data_files {
        return false;
    }
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        if is_lockfile_name(name) {
            return true;
        }
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    let is_data_ext = matches!(
        ext.as_deref(),
        Some("json" | "jsonl" | "ndjson" | "csv" | "tsv" | "lock" | "xml")
    );
    is_data_ext && byte_len > opts.max_data_file_bytes
}

fn git_commit_epochs(root: &Path) -> HashMap<String, i64> {
    let mut out = HashMap::new();
    let Ok(output) = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "log",
            "--no-merges",
            "-n",
            "5000",
            "--format=__COMMIT__%ct",
            "--name-only",
        ])
        .output()
    else {
        return out;
    };
    if !output.status.success() {
        return out;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut cur_epoch: Option<i64> = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(ts_str) = trimmed.strip_prefix("__COMMIT__") {
            cur_epoch = ts_str.parse::<i64>().ok();
            continue;
        }
        if let Some(epoch) = cur_epoch {
            out.entry(trimmed.replace('\\', "/")).or_insert(epoch);
        }
    }
    out
}

fn file_mtime_epoch(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let secs = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    i64::try_from(secs).ok()
}

fn load_other_repo_provenance_paths(
    db: &EmbeddedDatabase,
    repo_root: &str,
    is_hybrid_kb: bool,
) -> HashSet<String> {
    let mut paths = HashSet::new();
    if !is_hybrid_kb {
        return paths;
    }
    if let Ok(rows) = db.query_params(
        "SELECT rel_path FROM _hdb_plugin_file_provenance WHERE repo_root != $1",
        &[Value::String(repo_root.to_string())],
    ) {
        for r in rows {
            if let Some(Value::String(rel)) = r.values.first() {
                paths.insert(rel.clone());
            }
        }
    }
    paths
}

fn prune_repo_provenance(
    db: &EmbeddedDatabase,
    repo_root: &str,
    keep_rel: &HashSet<String>,
) -> Result<()> {
    let Ok(rows) = db.query_params(
        "SELECT rel_path FROM _hdb_plugin_file_provenance WHERE repo_root = $1",
        &[Value::String(repo_root.to_string())],
    ) else {
        return Ok(());
    };
    for r in rows {
        if let Some(Value::String(rel)) = r.values.first() {
            if !keep_rel.contains(rel) {
                let _ = db.execute_params(
                    "DELETE FROM _hdb_plugin_file_provenance WHERE repo_root = $1 AND rel_path = $2",
                    &[Value::String(repo_root.to_string()), Value::String(rel.clone())],
                );
            }
        }
    }
    Ok(())
}

fn upsert_provenance_records(
    db: &EmbeddedDatabase,
    repo_root: &str,
    records: &[ProvenanceRecord],
) -> Result<()> {
    for rec in records {
        db.execute_params(
            "INSERT INTO _hdb_plugin_file_provenance (repo_root, rel_path, file_kind, last_commit_epoch, content_hash) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (repo_root, rel_path) DO UPDATE SET \
                file_kind = EXCLUDED.file_kind, \
                last_commit_epoch = EXCLUDED.last_commit_epoch, \
                content_hash = EXCLUDED.content_hash",
            &[
                Value::String(repo_root.to_string()),
                Value::String(rec.rel_path.clone()),
                Value::String(rec.file_kind.to_string()),
                rec.last_commit_epoch.map_or(Value::Null, Value::Int8),
                Value::String(rec.content_hash.clone()),
            ],
        )?;
    }
    Ok(())
}

/// Parse `<root>/.gitattributes` and build a `GlobSet` of patterns
/// flagged with `linguist-generated` (or `linguist-generated=true`).
/// Returns `None` if the file is absent, empty of relevant entries,
/// or fails to parse — all are non-fatal: callers degrade to the
/// content-marker check (`is_generated_file`) only.
///
/// gitattributes line format we support:
///   `<pattern> linguist-generated`
///   `<pattern> linguist-generated=true`
///   `<pattern> linguist-generated linguist-vendored`  (any-position attr)
///
/// Lines starting with `#` and blank lines are skipped. We do not
/// honour `linguist-generated=false` (no negation today; rare in
/// practice).  We also check `<root>/.git/info/attributes` for repo-
/// scoped overrides — same parser.
fn load_linguist_generated_globset(root: &Path) -> Option<GlobSet> {
    let candidates = [
        root.join(".gitattributes"),
        root.join(".git").join("info").join("attributes"),
    ];
    let mut builder = GlobSetBuilder::new();
    let mut count = 0usize;
    for p in &candidates {
        let body = match std::fs::read_to_string(p) {
            Ok(s) => s,
            Err(_) => continue,
        };
        for raw in body.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let pattern = match parts.next() {
                Some(p) => p,
                None => continue,
            };
            let mut linguist_generated = false;
            for attr in parts {
                if attr == "linguist-generated"
                    || attr == "linguist-generated=true"
                    || attr == "linguist-generated=set"
                {
                    linguist_generated = true;
                    break;
                }
            }
            if !linguist_generated {
                continue;
            }
            // gitattributes patterns are already glob-like (`*.pb.rs`,
            // `vendor/**`, etc.); a few have `[abc]` ranges that
            // globset handles natively.  Build with literal_separator=false
            // so `*` matches across slashes the way users expect for
            // `**/*.pb.rs`.
            if let Ok(glob) = Glob::new(pattern) {
                builder.add(glob);
                count += 1;
            }
        }
    }
    if count == 0 {
        return None;
    }
    builder.build().ok()
}

/// Peek the first 4 KiB of the file and return true iff it contains
/// one of the canonical machine-generated markers.  Cheap defence
/// against indexing protobuf-generated `*.pb.rs`, OpenAPI clients,
/// vendored bundles etc. that aren't caught by `.gitignore`.
fn is_generated_file(path: &Path) -> bool {
    use std::io::Read;
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut buf = [0u8; 4096];
    let n = match file.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return false,
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    // Match the case-sensitive markers Linguist + Bazel + many tools use.
    head.contains("@generated")
        || head.contains("DO NOT EDIT")
        || head.contains("AUTO-GENERATED")
        || head.contains("Code generated by") // Go convention
}

fn record_read_error(summary: &mut IngestSummary, path: &Path, reason: &str) {
    summary.read_errors += 1;
    if summary.read_error_samples.len() < MAX_ERROR_SAMPLES {
        summary
            .read_error_samples
            .push(format!("{}: {}", path.display(), reason));
    }
}

fn upsert_src(db: &EmbeddedDatabase, path: &str, content: &str, lang: &str) -> Result<()> {
    db.execute_params(
        "INSERT INTO src (path, content, lang) VALUES ($1, $2, $3) \
         ON CONFLICT(path) DO UPDATE SET content = excluded.content, lang = excluded.lang",
        &[
            Value::String(path.to_string()),
            Value::String(content.to_string()),
            Value::String(lang.to_string()),
        ],
    )
    .with_context(|| format!("upsert_src {path}"))?;
    Ok(())
}

fn upsert_doc_md(db: &EmbeddedDatabase, path: &str, content: &str) -> Result<()> {
    db.execute_params(
        "INSERT INTO docs_md (path, content, kind) VALUES ($1, $2, 'markdown') \
         ON CONFLICT(path) DO UPDATE SET content = excluded.content, kind = excluded.kind",
        &[
            Value::String(path.to_string()),
            Value::String(content.to_string()),
        ],
    )
    .with_context(|| format!("upsert_doc_md {path}"))?;
    Ok(())
}

fn upsert_doc(db: &EmbeddedDatabase, path: &str, content: &str, kind: &str) -> Result<()> {
    db.execute_params(
        "INSERT INTO docs (path, content, kind) VALUES ($1, $2, $3) \
         ON CONFLICT(path) DO UPDATE SET content = excluded.content, kind = excluded.kind",
        &[
            Value::String(path.to_string()),
            Value::String(content.to_string()),
            Value::String(kind.to_string()),
        ],
    )
    .with_context(|| format!("upsert_doc {path}"))?;
    Ok(())
}

fn read_utf8_text(path: &Path) -> Result<Option<String>> {
    let bytes = std::fs::read(path)?;
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Ok(None);
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|e| anyhow::anyhow!("not utf-8: {e}"))
}

fn relative_path(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Extract concatenated code from a Jupyter `.ipynb` notebook + the
/// language tag from its `metadata.kernelspec.language`. Falls back
/// to `python` if the kernel-spec is missing (the dominant case).
fn extract_ipynb(path: &Path) -> Result<(String, &'static str)> {
    let body = std::fs::read_to_string(path)
        .with_context(|| format!("read notebook {}", path.display()))?;
    // Lightweight: parse as serde_json::Value, walk cells.
    let v: serde_json::Value = serde_json::from_str(&body)
        .with_context(|| format!("parse notebook {} as JSON", path.display()))?;
    let lang_tag = v
        .pointer("/metadata/kernelspec/language")
        .and_then(|x| x.as_str())
        .and_then(|s| match s.to_lowercase().as_str() {
            "python" | "python3" => Some("python"),
            "typescript" => Some("typescript"),
            "javascript" => Some("javascript"),
            "rust" => Some("rust"),
            "go" => Some("go"),
            "sql" => Some("sql"),
            _ => None,
        })
        .unwrap_or("python");

    let mut out = String::new();
    if let Some(cells) = v.get("cells").and_then(|c| c.as_array()) {
        for cell in cells {
            let kind = cell.get("cell_type").and_then(|c| c.as_str()).unwrap_or("");
            if kind != "code" {
                continue;
            }
            if let Some(src) = cell.get("source") {
                // `source` is either a single string or an array of strings.
                if let Some(s) = src.as_str() {
                    out.push_str(s);
                    out.push('\n');
                } else if let Some(arr) = src.as_array() {
                    for line in arr {
                        if let Some(s) = line.as_str() {
                            out.push_str(s);
                        }
                    }
                    out.push('\n');
                }
            }
        }
    }
    Ok((out, lang_tag))
}

#[cfg(feature = "native-binary-docs")]
fn extract_pdf(path: &Path) -> Result<String> {
    pdf_extract::extract_text(path).map_err(|e| anyhow::anyhow!("pdf-extract: {e}"))
}

#[cfg(not(feature = "native-binary-docs"))]
fn extract_pdf(_path: &Path) -> Result<String> {
    anyhow::bail!(
        "PDF ingestion not enabled — rebuild with `--features native-binary-docs` (or use Docling)"
    )
}

#[cfg(feature = "native-binary-docs")]
fn extract_docx(path: &Path) -> Result<String> {
    use docx_rs::*;
    let bytes = std::fs::read(path)?;
    let docx = read_docx(&bytes).map_err(|e| anyhow::anyhow!("docx-rs read: {e}"))?;
    let mut out = String::new();
    for child in &docx.document.children {
        if let DocumentChild::Paragraph(p) = child {
            for run in &p.children {
                if let ParagraphChild::Run(r) = run {
                    for c in &r.children {
                        if let RunChild::Text(t) = c {
                            out.push_str(&t.text);
                        }
                    }
                }
            }
            out.push('\n');
        }
    }
    Ok(out)
}

#[cfg(not(feature = "native-binary-docs"))]
fn extract_docx(_path: &Path) -> Result<String> {
    anyhow::bail!(
        "DOCX ingestion not enabled — rebuild with `--features native-binary-docs` (or use Docling)"
    )
}

#[cfg(feature = "native-binary-docs")]
fn extract_xlsx(path: &Path) -> Result<String> {
    use calamine::{open_workbook_auto, Reader};
    let mut wb = open_workbook_auto(path).map_err(|e| anyhow::anyhow!("calamine open: {e}"))?;
    let mut out = String::new();
    let names: Vec<String> = wb.sheet_names().to_owned();
    for name in &names {
        if let Ok(range) = wb.worksheet_range(name) {
            out.push_str(&format!("# Sheet: {name}\n"));
            for row in range.rows() {
                let cells: Vec<String> = row.iter().map(|c| c.to_string()).collect();
                out.push_str(&cells.join("\t"));
                out.push('\n');
            }
            out.push('\n');
        }
    }
    Ok(out)
}

#[cfg(not(feature = "native-binary-docs"))]
fn extract_xlsx(_path: &Path) -> Result<String> {
    anyhow::bail!(
        "XLSX ingestion not enabled — rebuild with `--features native-binary-docs` (or use Docling)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn classify_extensions() {
        assert!(matches!(classify(Path::new("a.rs")), Class::Code("rust")));
        assert!(matches!(classify(Path::new("a.py")), Class::Code("python")));
        assert!(matches!(classify(Path::new("a.tsx")), Class::Code("tsx")));
        assert!(matches!(
            classify(Path::new("deploy.sh")),
            Class::Code("bash")
        ));
        assert!(matches!(
            classify(Path::new("db_mem_opt.bash")),
            Class::Code("bash")
        ));
        assert!(matches!(
            classify(Path::new("a.md")),
            Class::CodeAndDoc("markdown")
        ));
        assert!(matches!(classify(Path::new("a.txt")), Class::Text));
        assert!(matches!(classify(Path::new("a.pdf")), Class::Pdf));
        assert!(matches!(classify(Path::new("a.docx")), Class::Docx));
        assert!(matches!(classify(Path::new("a.xlsx")), Class::Xlsx));
        assert!(matches!(classify(Path::new("a.png")), Class::Skip));
        assert!(matches!(classify(Path::new("a")), Class::Skip));
    }
}
