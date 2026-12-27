//! `heliosdb-codekb-mcp` — local MCP server backed by an embedded
//! HeliosDB-Nano knowledge base.
//!
//! This binary is the consumer of the engine's `mcp-endpoint` /
//! `code-graph` / `graph-rag` / `code-embed` library features. It
//! does not modify the engine; it composes engine APIs with a
//! per-source KB-location config so a Claude Code (or other
//! MCP-aware) agent can query a single project, a global per-source
//! tree, or a hybrid multi-source aggregate.
//!
//! Subcommands:
//!   serve      run an MCP server bound to the source's KB
//!   init       create / configure a KB for a source path
//!   doctor     diagnose config, HTTP, and embedded-KB lock state
//!   status     show config and per-KB stats
//!   config     get/set values in the user-level config TOML
//!
//! KB-location modes (decided at `init`):
//!   co-located    `<source>/.helios-kb/`
//!   global        `${XDG_DATA_HOME}/helios-kb/<slug>/`
//!   hybrid        explicit `--kb <PATH>` shared by multiple sources

#![allow(clippy::missing_errors_doc)]

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use heliosdb_nano::EmbeddedDatabase;

mod artifacts;
mod checkpoint;
mod config;
mod ctx_chunk;
mod ctx_store;
mod discrete_tools;
mod distill;
mod doc_search;
mod drift;
mod embedder;
mod frontmatter;
mod hooks;
mod ingest;
mod kb;
mod linker;
mod mcp_trim;
mod quality;
mod sandbox;
#[cfg(feature = "wrappers-semantic")]
mod semantic_index;
mod session_memory;
mod setup;
mod tool_meta;
mod wrappers;

use config::Config;
use ingest::{ingest as run_ingest, open_kb_for_ingest, IngestOptions, VectorCompression};
use kb::{KbMode, KbSpec};
use quality::{Phase, QualityProgress};

#[derive(Parser)]
#[command(
    name = "heliosdb-codekb-mcp",
    version,
    about = "Local MCP server backed by an embedded HeliosDB-Nano CodeKB."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the MCP server for the KB associated with `--source`.
    /// Prefer `--http 127.0.0.1:<port>` for Claude Code/Codex
    /// multi-session use. Without `--http`, runs stdio as a fallback
    /// for clients that spawn one server process per session.
    Serve {
        /// Absolute path of the source root the agent is working in.
        /// Used to look up the KB in the user-level config.
        #[arg(long)]
        source: PathBuf,

        /// Bind an HTTP MCP server on `<addr>` instead of running
        /// stdio. Routes mounted: POST `/` (JSON-RPC), GET `/ws`
        /// (WebSocket upgrade), GET `/sse` (server-sent events),
        /// GET `/info` (one-shot discovery + cache stats).
        /// Examples: `127.0.0.1:8765`, `0.0.0.0:8765`, `[::1]:8765`.
        #[arg(long, value_name = "ADDR")]
        http: Option<String>,

        /// Cap each string field in a `tools/call` response at N bytes
        /// (UTF-8 char-boundary safe). Larger strings get an
        /// `…[+N bytes truncated]` marker so the agent knows what was
        /// dropped. `0` disables trimming (the engine's full response
        /// passes through unchanged). Honoured on both stdio and HTTP
        /// transports.
        ///
        /// Why this exists: `helios_lsp_*` and `helios_graphrag_search`
        /// return neighbouring-symbol bodies and full doc-section text
        /// by default, which bloats agent context and costs tokens.
        /// See `bench/README.md` for the measurement that motivated
        /// this flag.
        #[arg(long, value_name = "N", default_value_t = 0)]
        max_tool_result_bytes: usize,

        /// MCP tool-surface profile: `discrete` | `minimal` | `standard` | `full`.
        /// Default `discrete` advertises 10 orthogonal `verb_noun` tools
        /// with strict JSON Schema 2020-12 input/output schemas and MCP
        /// annotations. Legacy `minimal` | `standard` | `full` profiles
        /// expose the engine + wrapper catalogue. Dispatch always accepts
        /// both discrete and legacy tool names.
        #[arg(long, value_name = "PROFILE")]
        profile: Option<String>,

        /// How much of each tool's `description` to keep in the
        /// advertised `tools/list` payload. Accepts: an integer (cap
        /// at N bytes, no marker), `none` (pass through), or `all`
        /// (drop entirely — violates strict MCP spec).
        ///
        /// Defaults to `none` in discrete mode and `200` in legacy
        /// profile mode.
        #[arg(long, value_name = "MODE")]
        strip_tool_descriptions: Option<String>,

        /// Legacy compact gateway: collapse tools behind the single
        /// `helios(action, args)` dispatcher (`--mega-tool` alias).
        /// Default is off (10 discrete orthogonal tools).
        #[arg(
            long = "legacy-compact-tool",
            visible_alias = "mega-tool",
            default_value_t = false,
            conflicts_with = "no_mega_tool"
        )]
        mega_tool: bool,

        /// Force discrete/profile tools/list even if `[serve] mega_tool = true`
        /// is persisted in config.toml.
        #[arg(long, default_value_t = false)]
        no_mega_tool: bool,

        /// Per-process LRU cache of wrapper-tool results. Repeated
        /// `(tool_name, args)` lookups within a single serve session
        /// short-circuit past the engine. `0` disables (default — no
        /// memory cost, no behavioural surprise). 64-256 is a good
        /// starting point for an interactive agent session.
        #[arg(long)]
        wrapper_cache_size: Option<usize>,
    },

    /// Create / configure a KB for a source path. Persists the choice
    /// in `~/.config/heliosdb-codekb-mcp/config.toml` and creates the
    /// KB data directory.
    Init {
        /// Source root (absolute path).
        #[arg(long)]
        source: PathBuf,

        /// KB-location mode: co-located | global | hybrid (defaults to configured `default_mode`).
        #[arg(long, value_parser = ["co-located", "global", "hybrid"])]
        mode: Option<String>,

        /// Required for `--mode hybrid`: the explicit KB directory
        /// shared across sources. Optional override for `--mode global`.
        #[arg(long)]
        kb: Option<PathBuf>,

        /// Run a first ingest after the KB is created.
        #[arg(long)]
        ingest: bool,

        /// When ingesting, also extract text from PDFs / DOCX / XLSX
        /// (default tier — no Docling). Only used with `--ingest`.
        #[arg(long, action = clap::ArgAction::Set, default_value_t = true)]
        include_binary_docs: bool,

        /// When ingesting, force re-parse of every file (ignore the
        /// engine's content-hash gate).
        #[arg(long, default_value_t = false)]
        force: bool,

        /// Durable writes — fsync every write. Default off uses
        /// async WAL fsync (engine `WalSyncModeConfig::Async`,
        /// 10–100× throughput) since the index is regenerable from
        /// source.
        #[arg(long, default_value_t = false)]
        durable_writes: bool,

        /// Populate `body_vec` on `_hdb_code_symbols` using the
        /// in-process FastEmbedder (BGE-Small-EN-V1.5, 384-dim).
        /// First run downloads ~30 MB of model weights to
        /// `$XDG_CACHE_HOME/.fastembed_cache`. Lifts
        /// `helios_graphrag_search` quality for paraphrase-style
        /// queries. ROADMAP.md Tier 0.
        #[arg(long, default_value_t = false)]
        with_embeddings: bool,

        /// Fast pass first, then spawn a detached child for the
        /// embedding pass. User gets back control after the fast
        /// pass; queries already work (BM25 + hop-distance).
        /// Paraphrase quality comes online once the child finishes.
        /// Recommended for repos with >~1 k files. Implies
        /// `--with-embeddings` for the background phase. Track via
        /// `status --source <PWD>`.
        #[arg(long, default_value_t = false)]
        background_quality: bool,

        /// Phase 2 LLM distillation: after the heuristic pass, send
        /// each symbol (signature + body excerpt) to an OpenAI-
        /// compatible chat endpoint for a 1-sentence summary stored
        /// in `_hdb_plugin_symbol_cards.llm_summary`. Typical
        /// deployment: a self-hosted Ollama (or vLLM) endpoint
        /// reachable over Tailscale.
        #[arg(long, default_value_t = false)]
        with_llm_distill: bool,
        /// Skip exact text-to-symbol MENTIONS linking. Useful for a
        /// fast first-pass portfolio KB; leaves code/doc graph and
        /// distill cards intact.
        #[arg(long, default_value_t = false)]
        skip_linker: bool,
        /// Reserved for the next HeliosDB-Nano code-index API. Accepted
        /// for CLI compatibility, but currently falls back to the engine
        /// default when building against published Nano.
        #[arg(long, default_value_t = false)]
        skip_cross_file_resolve: bool,
        /// Reserved for the next HeliosDB-Nano code-index API. Accepted
        /// for CLI compatibility, but currently falls back to the engine
        /// default when building against published Nano.
        #[arg(long, default_value_t = false)]
        skip_code_refs: bool,
        /// Skip the code-graph indexer entirely. Source rows are still
        /// stored and docs/Markdown GraphRAG still runs.
        #[arg(long, default_value_t = false)]
        skip_code_graph: bool,
        /// OpenAI-compatible chat endpoint (no trailing slash). Used
        /// only with `--with-llm-distill`.
        #[arg(long, default_value = "http://ollama:11434")]
        llm_distill_endpoint: String,
        /// Model tag at the endpoint.
        #[arg(long, default_value = "qwen3-coder:30b")]
        llm_distill_model: String,
        /// Number of in-flight Ollama requests.
        #[arg(long, default_value_t = 4)]
        llm_distill_concurrency: usize,
        /// Cap symbols distilled this run (0 = no cap). Useful for
        /// incremental rollout on a 100k+ symbol corpus.
        #[arg(long, default_value_t = 0)]
        llm_distill_max_symbols: usize,
        /// Symbols per chat call. 1 = one request per symbol
        /// (slow); 8-10 amortises model-load overhead on Qwen3-coder.
        /// Cuts Phase 2 wall time ~`batch_size`× at the cost of
        /// slightly longer per-batch responses.
        #[arg(long, default_value_t = 8)]
        llm_distill_batch_size: usize,
        /// Embedding model preset when `--with-embeddings` is set
        /// (bge-small-en-v1.5 | bge-small-en-v1.5-q | multilingual-e5-small |
        /// paraphrase-multilingual-minilm-l12-v2).
        #[arg(long, default_value = "bge-small-en-v1.5")]
        embed_model: String,
        /// When set, ingest lockfiles and large JSON/CSV/XML data blobs.
        #[arg(long, default_value_t = false)]
        include_data_files: bool,
        /// Byte threshold above which structured data blobs are skipped unless
        /// `--include-data-files` is set.
        #[arg(long, default_value_t = ingest::DEFAULT_MAX_DATA_FILE_BYTES)]
        max_data_file_bytes: u64,
        /// Persist symbol vector compression mode when embeddings are enabled: auto | pq | none.
        #[arg(long, default_value = "auto", value_parser = ["auto", "pq", "none"])]
        vector_compression: String,
    },

    /// Walk the source tree, classify and upsert files, run the
    /// code-graph indexer + graph-rag doc projection.
    Ingest {
        /// Source root (absolute path). Must already be registered
        /// via `init` (or belong to a linked git worktree / use `--kb`).
        #[arg(long)]
        source: PathBuf,

        /// Explicit KB directory override (useful for hybrid KBs or un-registered checkouts).
        #[arg(long, value_name = "PATH")]
        kb: Option<PathBuf>,

        /// Target Nano copy-on-write branch (`main`, a branch name, or `auto`
        /// to mirror the active git branch). Defaults to `main`.
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,

        /// Base Nano branch to fork from when creating or resetting `--branch`
        /// (defaults to `main`).
        #[arg(long, value_name = "BRANCH")]
        from_branch: Option<String>,

        /// Drop and recreate non-main `--branch` from `--from-branch` before ingesting.
        #[arg(long, default_value_t = false)]
        reset_branch: bool,

        /// Also extract text from PDFs / DOCX / XLSX. Default on.
        #[arg(long, action = clap::ArgAction::Set, default_value_t = true)]
        include_binary_docs: bool,

        /// Force re-parse of every file (ignore the engine's
        /// content-hash gate).
        #[arg(long, default_value_t = false)]
        force: bool,

        /// Durable writes — fsync every write. Default off uses
        /// async WAL fsync (engine `WalSyncModeConfig::Async`,
        /// 10–100× throughput) since the index is regenerable from
        /// source. Set this if you want crash-safe durability and
        /// don't mind the slowdown.
        #[arg(long, default_value_t = false)]
        durable_writes: bool,

        /// Populate `body_vec` on `_hdb_code_symbols` using the
        /// in-process FastEmbedder (BGE-Small-EN-V1.5, 384-dim).
        /// First run downloads ~30 MB of model weights to
        /// `$XDG_CACHE_HOME/.fastembed_cache`. ROADMAP.md Tier 0.
        #[arg(long, default_value_t = false)]
        with_embeddings: bool,

        /// Fast pass first, then spawn a detached child for the
        /// embedding pass. User gets back control after the fast
        /// pass; queries already work (BM25 + hop-distance).
        /// Paraphrase quality comes online once the child finishes.
        /// Recommended for repos with >~1 k files. Implies
        /// `--with-embeddings` for the background phase. Track via
        /// `status --source <PWD>`.
        #[arg(long, default_value_t = false)]
        background_quality: bool,

        /// Phase 2 LLM distillation: see `Init --with-llm-distill`.
        #[arg(long, default_value_t = false)]
        with_llm_distill: bool,
        /// Skip exact text-to-symbol MENTIONS linking. Useful for a
        /// fast first-pass portfolio KB; leaves code/doc graph and
        /// distill cards intact.
        #[arg(long, default_value_t = false)]
        skip_linker: bool,
        /// Skip the engine's corpus-wide cross-file reference resolution pass.
        #[arg(long, default_value_t = false)]
        skip_cross_file_resolve: bool,
        /// Skip materialising `_hdb_code_symbol_refs` during `code_index`.
        #[arg(long, default_value_t = false)]
        skip_code_refs: bool,
        /// Skip the code-graph indexer entirely. Source rows are still
        /// stored and docs/Markdown GraphRAG still runs.
        #[arg(long, default_value_t = false)]
        skip_code_graph: bool,
        #[arg(long, default_value = "http://ollama:11434")]
        llm_distill_endpoint: String,
        #[arg(long, default_value = "qwen3-coder:30b")]
        llm_distill_model: String,
        #[arg(long, default_value_t = 4)]
        llm_distill_concurrency: usize,
        #[arg(long, default_value_t = 0)]
        llm_distill_max_symbols: usize,
        #[arg(long, default_value_t = 8)]
        llm_distill_batch_size: usize,
        /// Restrict ingest & code indexing to these repository-relative paths (repeatable or comma-separated).
        #[arg(long, value_delimiter = ',')]
        only_paths: Vec<String>,
        /// Restrict ingest to modified, staged, and untracked paths reported by `git` under `--source`
        /// (plus commits since `--from-branch` / `--git-base` when indexing a non-main branch).
        #[arg(long, default_value_t = false)]
        git_changed: bool,
        /// Optional base git ref (e.g. `main` or `origin/main`) to include `git diff <REF>...HEAD` paths.
        #[arg(long, value_name = "REF")]
        git_base: Option<String>,
        /// Embedding model preset when `--with-embeddings` is set
        /// (bge-small-en-v1.5 | bge-small-en-v1.5-q | multilingual-e5-small |
        /// paraphrase-multilingual-minilm-l12-v2).
        #[arg(long, default_value = "bge-small-en-v1.5")]
        embed_model: String,
        /// When set, ingest lockfiles and large JSON/CSV/XML data blobs.
        #[arg(long, default_value_t = false)]
        include_data_files: bool,
        /// Byte threshold above which structured data blobs are skipped unless
        /// `--include-data-files` is set.
        #[arg(long, default_value_t = ingest::DEFAULT_MAX_DATA_FILE_BYTES)]
        max_data_file_bytes: u64,
        /// Persistent symbol vector compression mode when embeddings are enabled: auto | pq | none.
        #[arg(long, default_value = "auto", value_parser = ["auto", "pq", "none"])]
        vector_compression: String,
    },

    /// Show config and per-KB stats. No `--source` ⇒ global summary.
    Status {
        #[arg(long)]
        source: Option<PathBuf>,

        /// Inspect live stats on a specific Nano branch (or `auto` for git branch).
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,

        /// If a `serve --http <addr>` is running for this source,
        /// fetch live cache stats from it. Best-effort: a dead /
        /// unreachable URL prints a one-line note but doesn't fail.
        /// The cache lives in the SERVING process; without this
        /// flag the cache stats can't be retrieved by the separate
        /// `status` invocation (the engine's `result_cache` is a
        /// per-process static).
        #[arg(long, value_name = "URL", requires = "source")]
        mcp_url: Option<String>,
    },

    /// Diagnose install, config, HTTP reachability, and embedded-KB locks.
    Doctor {
        /// Source root to diagnose. When omitted, prints global config only.
        #[arg(long)]
        source: Option<PathBuf>,

        /// Inspect diagnostics on a specific Nano branch (or `auto` for git branch).
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,

        /// Running HTTP MCP endpoint to probe, e.g. http://127.0.0.1:8765.
        #[arg(long, value_name = "URL")]
        mcp_url: Option<String>,

        /// Audit corpus hygiene (blob skew, non-English embedder mismatch,
        /// zero cross-doc edges, stale `.fastembed_cache` directories).
        #[arg(long, default_value_t = false)]
        hygiene: bool,

        /// Emit machine-readable JSON diagnostics including context store and agents.
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    /// Execute a fail-open agent lifecycle hook (reads JSON on stdin, writes JSON on stdout).
    Hook {
        /// Target agent host: claude-code | codex | gemini.
        #[arg(long, value_parser = ["claude-code", "codex", "gemini"])]
        agent: String,

        /// Optional MCP tool-name prefix override.
        #[arg(long, value_name = "PREFIX")]
        tool_prefix: Option<String>,

        /// Optional context store base directory override.
        #[arg(long, value_name = "DIR")]
        context_dir: Option<PathBuf>,
    },

    /// Configure MCP server and lifecycle hooks across coding agents with backups.
    Setup {
        /// Comma-separated agent list (claude-code,codex,gemini,cursor,vscode) or `all`.
        /// Auto-detects installed agents when omitted.
        #[arg(long, value_name = "LIST")]
        agents: Option<String>,

        /// Workspace source path to bind (defaults to current working directory).
        #[arg(long)]
        source: Option<PathBuf>,

        /// Register an existing HTTP MCP endpoint URL instead of stdio `serve`.
        #[arg(long, value_name = "URL")]
        http_url: Option<String>,

        /// Register MCP server entries only; skip agent lifecycle hooks.
        #[arg(long, default_value_t = false)]
        no_hooks: bool,

        /// Preview changes without writing files or backups.
        #[arg(long, default_value_t = false)]
        dry_run: bool,

        /// Remove HeliosDB CodeKB MCP and hook entries while preserving user entries.
        #[arg(long, default_value_t = false)]
        remove: bool,

        /// Non-interactive flag accepted for scripted installs.
        #[arg(long, default_value_t = false)]
        yes: bool,
    },

    /// Inspect, search, resume, or purge the per-project Context Mode store.
    Context {
        #[command(subcommand)]
        action: ContextAction,
    },

    /// Emit or update a compact AGENTS.md routing block from the KB atlas.
    EmitAgentsMd {
        /// Registered source root (uses its configured or co-located KB).
        #[arg(long)]
        source: Option<PathBuf>,
        /// Direct KB directory override (useful for hybrid KBs).
        #[arg(long, value_name = "PATH")]
        kb: Option<PathBuf>,
        /// Nano branch to read from (`main` or `auto`).
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,
        /// Optional file path to write/update (`<!-- HELIOS-CODEKB-ATLAS:START -->` block).
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },

    /// Detect documentation referencing scripts/code modified after doc `updated_at`.
    Drift {
        /// Registered source root.
        #[arg(long)]
        source: Option<PathBuf>,
        /// Direct KB directory override.
        #[arg(long, value_name = "PATH")]
        kb: Option<PathBuf>,
        /// Nano branch to check (`main` or `auto`).
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,
        /// Maximum drifted doc entries to report.
        #[arg(long, default_value_t = 25)]
        limit: usize,
        /// Optional repository relative path prefix filter.
        #[arg(long)]
        path_prefix: Option<String>,
        /// Emit machine-readable JSON instead of text summary.
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Exit non-zero if any drifted documents are detected (CI gate).
        #[arg(long, default_value_t = false)]
        fail_on_drift: bool,
    },

    /// Read or update a value in the config TOML.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
}

#[derive(Subcommand)]
enum ContextAction {
    /// Show context-window byte/token savings and store statistics.
    Stats {
        #[arg(long)]
        source: Option<PathBuf>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Search stored sandbox outputs, indexed docs, or session timeline.
    Search {
        #[arg(long)]
        source: Option<PathBuf>,
        #[arg(long = "query")]
        queries: Vec<String>,
        #[arg(long, default_value = "worktree")]
        scope: String,
        #[arg(long, value_name = "HANDLE")]
        handle: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = false)]
        timeline: bool,
    },
    /// Render the compact session compaction state block or inspect one event by seq.
    Resume {
        #[arg(long)]
        source: Option<PathBuf>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        seq: Option<u64>,
    },
    /// Purge stale or all stored context sources, events, and spool files.
    Purge {
        #[arg(long)]
        source: Option<PathBuf>,
        #[arg(long)]
        older_than_days: Option<u64>,
        #[arg(long, default_value_t = false)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print the resolved config TOML to stdout.
    Show,
    /// Set the default KB mode (used when `init` is not given a `--mode`).
    SetDefaultMode {
        #[arg(value_parser = ["co-located", "global", "hybrid"])]
        mode: String,
    },
    /// Print the path of the config file (creates it if missing).
    Path,
    /// Set serve defaults persisted in the user-level config TOML.
    SetServe {
        #[arg(long, value_parser = ["discrete", "codekb", "minimal", "standard", "full"])]
        profile: Option<String>,
        #[arg(long, value_name = "MODE")]
        strip_tool_descriptions: Option<String>,
        #[arg(
            long = "legacy-compact-tool",
            visible_alias = "mega-tool",
            default_value_t = false,
            conflicts_with = "no_mega_tool"
        )]
        mega_tool: bool,
        #[arg(long, default_value_t = false)]
        no_mega_tool: bool,
        #[arg(long)]
        wrapper_cache_size: Option<usize>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr) // never write tracing to stdout — MCP uses it
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Serve {
            source,
            http,
            max_tool_result_bytes,
            profile,
            strip_tool_descriptions,
            mega_tool,
            no_mega_tool,
            wrapper_cache_size,
        } => {
            serve(
                &source,
                http.as_deref(),
                max_tool_result_bytes,
                profile.as_deref(),
                strip_tool_descriptions.as_deref(),
                cli_mega_choice(mega_tool, no_mega_tool),
                wrapper_cache_size,
            )
            .await
        }
        Commands::Init {
            source,
            mode,
            kb,
            ingest,
            include_binary_docs,
            force,
            durable_writes,
            with_embeddings,
            background_quality,
            with_llm_distill,
            skip_linker,
            skip_cross_file_resolve,
            skip_code_refs,
            skip_code_graph,
            llm_distill_endpoint,
            llm_distill_model,
            llm_distill_concurrency,
            llm_distill_max_symbols,
            llm_distill_batch_size,
            embed_model,
            include_data_files,
            max_data_file_bytes,
            vector_compression,
        } => {
            let mode = match mode {
                Some(m) => KbMode::parse(&m)?,
                None => Config::load_or_default()?.default_mode,
            };
            let embed_model = embed_model.parse::<embedder::EmbedModelPreset>()?;
            let vector_compression = VectorCompression::parse(&vector_compression)?;
            init(&source, mode, kb.as_deref())?;
            if ingest {
                let canonical_source = source.canonicalize().unwrap_or_else(|_| source.clone());
                let spec = lookup_kb_spec(&canonical_source, kb.as_deref())?;
                let opts = IngestOptions {
                    source_root: canonical_source,
                    kb_dir: spec.kb_dir,
                    include_binary_docs,
                    force_reparse: force,
                    durable_writes,
                    with_embeddings,
                    embed_model,
                    include_data_files,
                    max_data_file_bytes,
                    background_quality,
                    skip_linker,
                    skip_cross_file_resolve,
                    skip_code_refs,
                    skip_code_graph,
                    only_paths: None,
                    vector_compression,
                    branch: None,
                    from_branch: None,
                    reset_branch: false,
                    is_hybrid_kb: mode == KbMode::Hybrid,
                    llm_distill: build_llm_distill_opts(
                        with_llm_distill,
                        &llm_distill_endpoint,
                        &llm_distill_model,
                        llm_distill_concurrency,
                        llm_distill_max_symbols,
                        llm_distill_batch_size,
                    ),
                };
                run_and_print_ingest(&opts, kb.is_some())?;
            }
            Ok(())
        }
        Commands::Ingest {
            source,
            kb,
            branch,
            from_branch,
            reset_branch,
            include_binary_docs,
            force,
            durable_writes,
            with_embeddings,
            background_quality,
            with_llm_distill,
            skip_linker,
            skip_cross_file_resolve,
            skip_code_refs,
            skip_code_graph,
            llm_distill_endpoint,
            llm_distill_model,
            llm_distill_concurrency,
            llm_distill_max_symbols,
            llm_distill_batch_size,
            only_paths,
            git_changed,
            git_base,
            embed_model,
            include_data_files,
            max_data_file_bytes,
            vector_compression,
        } => {
            let canonical_source = source.canonicalize()?;
            let spec = lookup_kb_spec(&canonical_source, kb.as_deref())?;
            let resolved_branch =
                kb::resolve_branch_arg(branch.as_deref(), Some(&canonical_source))?;
            let resolved_from_branch = from_branch
                .as_deref()
                .map(kb::sanitize_branch_name)
                .transpose()?;
            let embed_model = embed_model.parse::<embedder::EmbedModelPreset>()?;
            let vector_compression = VectorCompression::parse(&vector_compression)?;
            let resolved_only_paths = if only_paths.is_empty() && !git_changed && git_base.is_none()
            {
                None
            } else {
                let mut combined = only_paths;
                if git_changed || git_base.is_some() {
                    let parent_hint = resolved_from_branch.as_deref().unwrap_or("main");
                    let base_ref = if git_base.is_some() {
                        git_base.as_deref()
                    } else if resolved_branch != "main" {
                        kb::auto_detect_git_diff_base(&canonical_source, parent_hint)
                    } else {
                        None
                    };
                    combined.extend(kb::collect_git_changed_paths(
                        &canonical_source,
                        base_ref,
                        git_changed,
                    )?);
                }
                Some(combined)
            };
            let opts = IngestOptions {
                source_root: canonical_source,
                kb_dir: spec.kb_dir,
                include_binary_docs,
                force_reparse: force,
                durable_writes,
                with_embeddings,
                embed_model,
                include_data_files,
                max_data_file_bytes,
                background_quality,
                skip_linker,
                skip_cross_file_resolve,
                skip_code_refs,
                skip_code_graph,
                only_paths: resolved_only_paths,
                vector_compression,
                branch: Some(resolved_branch),
                from_branch: resolved_from_branch,
                reset_branch,
                is_hybrid_kb: spec.mode == KbMode::Hybrid,
                llm_distill: build_llm_distill_opts(
                    with_llm_distill,
                    &llm_distill_endpoint,
                    &llm_distill_model,
                    llm_distill_concurrency,
                    llm_distill_max_symbols,
                    llm_distill_batch_size,
                ),
            };
            run_and_print_ingest(&opts, kb.is_some())
        }
        Commands::Status {
            source,
            branch,
            mcp_url,
        } => status(source.as_deref(), branch.as_deref(), mcp_url.as_deref()),
        Commands::Doctor {
            source,
            branch,
            mcp_url,
            hygiene,
            json,
        } => doctor(
            source.as_deref(),
            branch.as_deref(),
            mcp_url.as_deref(),
            hygiene,
            json,
        ),
        Commands::Hook {
            agent,
            tool_prefix,
            context_dir,
        } => {
            hooks::run_hook_cli(&agent, tool_prefix.as_deref(), context_dir.as_deref());
            Ok(())
        }
        Commands::Setup {
            agents,
            source,
            http_url,
            no_hooks,
            dry_run,
            remove,
            yes: _,
        } => {
            let ws = match source {
                Some(p) => p,
                None => std::env::current_dir().context("resolve cwd for setup")?,
            };
            let report = setup::run_setup(&setup::SetupOptions {
                agents,
                source: ws,
                http_url,
                no_hooks,
                dry_run,
                remove,
            })?;
            setup::print_setup_report(&report);
            Ok(())
        }
        Commands::Context { action } => context_cli(action),
        Commands::EmitAgentsMd {
            source,
            kb,
            branch,
            out,
        } => emit_agents_md_cli(
            source.as_deref(),
            kb.as_deref(),
            branch.as_deref(),
            out.as_deref(),
        ),
        Commands::Drift {
            source,
            kb,
            branch,
            limit,
            path_prefix,
            json,
            fail_on_drift,
        } => drift_cli(
            source.as_deref(),
            kb.as_deref(),
            branch.as_deref(),
            limit,
            path_prefix.as_deref(),
            json,
            fail_on_drift,
        ),
        Commands::Config { action } => match action {
            ConfigAction::Show => {
                let cfg = Config::load_or_default()?;
                println!("{}", cfg.to_toml()?);
                Ok(())
            }
            ConfigAction::SetDefaultMode { mode } => {
                let mode = KbMode::parse(&mode)?;
                let mut cfg = Config::load_or_default()?;
                cfg.default_mode = mode;
                cfg.save()?;
                eprintln!("default-mode set to {}", mode.as_str());
                Ok(())
            }
            ConfigAction::Path => {
                println!("{}", Config::path()?.display());
                Ok(())
            }
            ConfigAction::SetServe {
                profile,
                strip_tool_descriptions,
                mega_tool,
                no_mega_tool,
                wrapper_cache_size,
            } => {
                let mut cfg = Config::load_or_default()?;
                if let Some(ref p) = profile {
                    mcp_trim::Profile::parse(p).map_err(|e| anyhow::anyhow!(e))?;
                    cfg.serve.profile = Some(p.clone());
                }
                if let Some(ref s) = strip_tool_descriptions {
                    mcp_trim::StripDescMode::parse(s).map_err(|e| anyhow::anyhow!(e))?;
                    cfg.serve.strip_tool_descriptions = Some(s.clone());
                }
                if let Some(v) = cli_mega_choice(mega_tool, no_mega_tool) {
                    cfg.serve.mega_tool = Some(v);
                }
                if let Some(v) = wrapper_cache_size {
                    cfg.serve.wrapper_cache_size = Some(v);
                }
                cfg.save()?;
                eprintln!("serve defaults saved at {}", Config::path()?.display());
                Ok(())
            }
        },
    }
}

/// Translate the `--llm-distill-*` CLI flags into the engine options
/// struct. `None` when LLM distillation is off.
fn build_llm_distill_opts(
    enabled: bool,
    endpoint: &str,
    model: &str,
    concurrency: usize,
    max_symbols: usize,
    batch_size: usize,
) -> Option<distill::LlmDistillOptions> {
    if !enabled {
        return None;
    }
    Some(distill::LlmDistillOptions {
        endpoint: endpoint.to_string(),
        model: model.to_string(),
        max_tokens: 80,
        timeout_secs: 120,
        concurrency: concurrency.max(1),
        max_symbols,
        batch_size: batch_size.max(1),
    })
}

fn cli_mega_choice(mega_tool: bool, no_mega_tool: bool) -> Option<bool> {
    if mega_tool {
        Some(true)
    } else if no_mega_tool {
        Some(false)
    } else {
        None
    }
}

async fn serve(
    source: &std::path::Path,
    http: Option<&str>,
    max_tool_result_bytes: usize,
    cli_profile: Option<&str>,
    cli_strip: Option<&str>,
    cli_mega_tool: Option<bool>,
    cli_wrapper_cache_size: Option<usize>,
) -> Result<()> {
    let cfg = Config::load_or_default()?;
    let canonical_source = source
        .canonicalize()
        .unwrap_or_else(|_| source.to_path_buf());
    let spec = lookup_kb_spec(&canonical_source, None)?;

    // Resolve gateway config: CLI flag → config TOML → built-in default.
    let profile_str = cli_profile
        .map(str::to_string)
        .or_else(|| cfg.serve.profile.clone())
        .unwrap_or_else(|| "discrete".to_string());
    let profile = mcp_trim::Profile::parse(&profile_str).map_err(|e| anyhow::anyhow!(e))?;
    let default_strip = if profile == mcp_trim::Profile::Discrete {
        "none"
    } else {
        "200"
    };
    let strip_str = cli_strip
        .map(str::to_string)
        .or_else(|| cfg.serve.strip_tool_descriptions.clone())
        .unwrap_or_else(|| default_strip.to_string());
    let strip_desc = mcp_trim::StripDescMode::parse(&strip_str).map_err(|e| anyhow::anyhow!(e))?;
    let mega_tool = resolve_mega_tool(cli_mega_tool, cli_profile, &cfg);
    let wrapper_cache_size = cli_wrapper_cache_size
        .or(cfg.serve.wrapper_cache_size)
        .unwrap_or(if mega_tool || profile == mcp_trim::Profile::Discrete {
            128
        } else {
            0
        });
    wrappers::set_cache_capacity(wrapper_cache_size);

    tracing::info!(
        kb = %spec.kb_dir.display(),
        profile = profile.as_str(),
        mega_tool,
        wrapper_cache_size,
        "opening KB"
    );
    let db = Arc::new(EmbeddedDatabase::new(&spec.kb_dir).with_context(|| {
        format!(
            "failed to open EmbeddedDatabase at {}",
            spec.kb_dir.display()
        )
    })?);

    let runtime_ctx = Arc::new(discrete_tools::RuntimeContext::new(
        canonical_source,
        spec.kb_dir.clone(),
        spec.mode,
    ));

    let gateway_cfg = GatewayCfg {
        profile,
        strip_desc,
        max_tool_result_bytes,
        mega_tool,
        // HTTP always injects plugin wrappers, including the full+none
        // combination. Stdio full+none used to skip the gateway; it still
        // skips injection and plugin dispatch, but tools/list is annotated.
        inject_plugin_tools: true,
        runtime_ctx: Some(runtime_ctx),
    };

    match http {
        None => {
            let mut stdio_cfg = gateway_cfg;
            if stdio_cfg.is_passthrough() {
                stdio_cfg.inject_plugin_tools = false;
            }
            tracing::info!(
                profile = stdio_cfg.profile.as_str(),
                inject_plugin_tools = stdio_cfg.inject_plugin_tools,
                cap = max_tool_result_bytes,
                "starting MCP stdio server (plugin gateway loop)"
            );
            stdio_loop_with_gateway(db, &stdio_cfg).await
        }
        Some(addr) => {
            ensure_loopback_http_bind(addr)?;
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("bind MCP HTTP listener on {addr}"))?;
            let bound = listener
                .local_addr()
                .map(|a| a.to_string())
                .unwrap_or_else(|_| addr.to_string());
            eprintln!("MCP HTTP server listening on http://{bound}");
            eprintln!("  POST /         JSON-RPC 2.0 (plugin gateway)");
            eprintln!("  POST /mcp      JSON-RPC 2.0 (Streamable HTTP alias)");
            eprintln!("  GET  /ws       WebSocket upgrade (engine, pass-through)");
            eprintln!("  GET  /sse      server-sent events (engine, pass-through)");
            eprintln!("  GET  /info     discovery + cache stats (engine + wrapper cache)");
            tracing::info!(
                %bound,
                profile = gateway_cfg.profile.as_str(),
                "starting MCP HTTP server"
            );
            let shutdown = async {
                let sig = heliosdb_nano::wait_for_shutdown_signal().await;
                tracing::info!(
                    signal = sig,
                    "MCP HTTP server received shutdown signal, shutting down"
                );
            };
            let app = build_http_gateway_router(db, gateway_cfg);
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await
                .map_err(|e| anyhow::anyhow!("MCP HTTP server failed: {e}"))
        }
    }
}

fn ensure_loopback_http_bind(addr: &str) -> Result<()> {
    if is_loopback_http_bind(addr) {
        return Ok(());
    }
    if std::env::var("HELIOS_ALLOW_NON_LOOPBACK_HTTP").as_deref() == Ok("1") {
        tracing::warn!(
            %addr,
            "serving MCP HTTP on a non-loopback address because HELIOS_ALLOW_NON_LOOPBACK_HTTP=1"
        );
        return Ok(());
    }
    bail!(
        "refusing to bind MCP HTTP on non-loopback address `{addr}`. \
         Use 127.0.0.1:<port> for local agent clients, or set \
         HELIOS_ALLOW_NON_LOOPBACK_HTTP=1 only on a trusted network."
    );
}

fn is_loopback_http_bind(addr: &str) -> bool {
    if addr.starts_with("localhost:") {
        return true;
    }
    addr.parse::<std::net::SocketAddr>()
        .map(|a| a.ip().is_loopback())
        .unwrap_or(false)
}

const DEFAULT_PROTOCOL_VERSION: &str = "2026-07-28";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
const DISCOVERY_TTL_MS: u64 = 300_000;
const READ_TTL_MS: u64 = 60_000;

fn is_supported_protocol_version(ver: &str) -> bool {
    SUPPORTED_PROTOCOL_VERSIONS.contains(&ver)
}

fn negotiate_protocol_version(params: &serde_json::Value) -> &'static str {
    if let Some(req_ver) = params.get("protocolVersion").and_then(|v| v.as_str()) {
        if let Some(&matched) = SUPPORTED_PROTOCOL_VERSIONS.iter().find(|&&v| v == req_ver) {
            return matched;
        }
    }
    DEFAULT_PROTOCOL_VERSION
}

fn resolve_mega_tool(
    cli_mega_tool: Option<bool>,
    _cli_profile: Option<&str>,
    cfg: &Config,
) -> bool {
    if let Some(v) = cli_mega_tool {
        return v;
    }
    if let Some(v) = cfg.serve.mega_tool {
        return v;
    }
    false
}

/// Per-serve gateway config. Cheap to clone (`Arc` around RuntimeContext).
#[derive(Clone)]
struct GatewayCfg {
    profile: mcp_trim::Profile,
    strip_desc: mcp_trim::StripDescMode,
    max_tool_result_bytes: usize,
    mega_tool: bool,
    /// When false, `tools/list` is not extended with plugin wrappers and
    /// `tools/call` is not short-circuited to plugin handlers. Stdio
    /// full+none keeps the engine catalogue and dispatch, then annotates
    /// whatever the engine advertised.
    inject_plugin_tools: bool,
    runtime_ctx: Option<Arc<discrete_tools::RuntimeContext>>,
}

impl GatewayCfg {
    /// `true` when no catalogue filtering, description shortening, or
    /// result trimming is requested and mega-tool mode is off.
    fn is_passthrough(&self) -> bool {
        !self.mega_tool
            && self.profile == mcp_trim::Profile::Full
            && matches!(self.strip_desc, mcp_trim::StripDescMode::None)
            && self.max_tool_result_bytes == 0
    }

    fn surface_label(&self) -> String {
        if self.mega_tool {
            "legacy-compact".to_string()
        } else if self.profile == mcp_trim::Profile::Discrete {
            "discrete".to_string()
        } else if self.profile == mcp_trim::Profile::Codekb {
            "codekb".to_string()
        } else {
            format!("profile:{}", self.profile.as_str())
        }
    }
}

fn build_tools_list_array(
    db: &heliosdb_nano::EmbeddedDatabase,
    cfg: &GatewayCfg,
) -> Vec<serde_json::Value> {
    if cfg.mega_tool {
        return vec![wrappers::mega_tool_descriptor()];
    }
    if matches!(
        cfg.profile,
        mcp_trim::Profile::Discrete | mcp_trim::Profile::Codekb
    ) {
        let codekb_only = cfg.profile == mcp_trim::Profile::Codekb;
        let raw_list = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 0,
            "result": {
                "tools": discrete_tools::discrete_tools_descriptors_for_profile(codekb_only)
            }
        });
        let trimmed = mcp_trim::trim_tools_list_wire(
            &raw_list.to_string(),
            mcp_trim::Profile::Full,
            cfg.strip_desc,
        );
        return serde_json::from_str::<serde_json::Value>(&trimmed)
            .ok()
            .and_then(|v| v.get("result")?.get("tools")?.as_array().cloned())
            .unwrap_or_else(|| discrete_tools::discrete_tools_descriptors_for_profile(codekb_only));
    }

    let engine_resp = heliosdb_nano::mcp::rpc::handle_rpc_with_db(
        db,
        heliosdb_nano::mcp::rpc::RpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(0)),
            method: "tools/list".to_string(),
            params: serde_json::json!({}),
        },
    );
    let raw = serde_json::to_string(&engine_resp).unwrap_or_default();
    let rewritten = apply_gateway_rewrite(&raw, "tools/list", cfg);
    serde_json::from_str::<serde_json::Value>(&rewritten)
        .ok()
        .and_then(|v| v.get("result")?.get("tools")?.as_array().cloned())
        .unwrap_or_default()
}

/// Apply the gateway's wire-level rewrites to a serialized JSON-RPC
/// response based on the original request method. Used by both
/// transports so they stay in lockstep.
fn apply_gateway_rewrite(json: &str, method: &str, cfg: &GatewayCfg) -> String {
    match method {
        "tools/list" if cfg.mega_tool => {
            let mut parsed: serde_json::Value = match serde_json::from_str(json) {
                Ok(v) => v,
                Err(_) => return json.to_string(),
            };
            if let Some(result) = parsed.get_mut("result").and_then(|r| r.as_object_mut()) {
                result.insert(
                    "tools".to_string(),
                    serde_json::Value::Array(vec![wrappers::mega_tool_descriptor()]),
                );
            }
            let listed = serde_json::to_string(&parsed).unwrap_or_else(|_| json.to_string());
            tool_meta::enrich_tools_list_wire(&listed)
        }
        "tools/list"
            if matches!(
                cfg.profile,
                mcp_trim::Profile::Discrete | mcp_trim::Profile::Codekb
            ) =>
        {
            let codekb_only = cfg.profile == mcp_trim::Profile::Codekb;
            let mut parsed: serde_json::Value = match serde_json::from_str(json) {
                Ok(v) => v,
                Err(_) => return json.to_string(),
            };
            if let Some(result) = parsed.get_mut("result").and_then(|r| r.as_object_mut()) {
                result.insert(
                    "tools".to_string(),
                    serde_json::Value::Array(
                        discrete_tools::discrete_tools_descriptors_for_profile(codekb_only),
                    ),
                );
            }
            let listed = serde_json::to_string(&parsed).unwrap_or_else(|_| json.to_string());
            mcp_trim::trim_tools_list_wire(&listed, mcp_trim::Profile::Full, cfg.strip_desc)
        }
        "tools/list" => {
            let listed = if cfg.inject_plugin_tools {
                wrappers::inject_into_tools_list(json, cfg.profile)
            } else {
                json.to_string()
            };
            let enriched = tool_meta::enrich_tools_list_wire(&listed);
            mcp_trim::trim_tools_list_wire(&enriched, cfg.profile, cfg.strip_desc)
        }
        "helios/info" => {
            let mut parsed: serde_json::Value = match serde_json::from_str(json) {
                Ok(v) => v,
                Err(_) => return json.to_string(),
            };
            if let Some(result) = parsed.get_mut("result").and_then(|r| r.as_object_mut()) {
                result.insert("wrapper_cache".to_string(), wrappers::cache_stats_json());
            }
            serde_json::to_string(&parsed).unwrap_or_else(|_| json.to_string())
        }
        "tools/call" if cfg.max_tool_result_bytes > 0 => {
            mcp_trim::trim_rpc_response_wire(json, cfg.max_tool_result_bytes)
        }
        _ => json.to_string(),
    }
}

fn is_mutating_tool_call(tool_name: Option<&str>, args: Option<&serde_json::Value>) -> bool {
    let Some(name) = tool_name else {
        return false;
    };
    if discrete_tools::is_discrete_tool(name) {
        return !discrete_tools::is_read_only_tool(name);
    }
    if wrappers::is_plugin_tool(name) {
        return false;
    }
    if name == wrappers::MEGA_TOOL_NAME {
        let action = args
            .and_then(|a| a.get("action"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Some(resolved) = wrappers::resolve_action_name(action) {
            return is_mutating_tool_call(Some(resolved), args.and_then(|a| a.get("args")));
        }
        return false;
    }
    !tool_meta::is_read_only_tool(name)
}

fn stamp_mcp_2026_metadata(
    json: &str,
    method: &str,
    tool_name: Option<&str>,
    tool_args: Option<&serde_json::Value>,
    req_meta: Option<&serde_json::Value>,
) -> String {
    let mut parsed: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return json.to_string(),
    };
    let Some(result) = parsed.get_mut("result").and_then(|r| r.as_object_mut()) else {
        return json.to_string();
    };

    let (ttl_ms, cache_scope) = match method {
        "initialize" | "server/discover" | "tools/list" | "resources/list" => {
            (Some(DISCOVERY_TTL_MS), Some("server"))
        }
        "resources/read" => (Some(READ_TTL_MS), Some("workspace")),
        "tools/call" => {
            if is_mutating_tool_call(tool_name, tool_args) {
                (Some(0), Some("none"))
            } else {
                (Some(READ_TTL_MS), Some("workspace"))
            }
        }
        _ => (None, None),
    };

    if let (Some(ttl), Some(scope)) = (ttl_ms, cache_scope) {
        result
            .entry("resultType".to_string())
            .or_insert_with(|| serde_json::json!("complete"));
        result
            .entry("ttlMs".to_string())
            .or_insert_with(|| serde_json::json!(ttl));
        result
            .entry("cacheScope".to_string())
            .or_insert_with(|| serde_json::json!(scope));

        let mut meta_obj = result
            .get("_meta")
            .and_then(|m| m.as_object())
            .cloned()
            .unwrap_or_default();
        if let Some(client_meta) = req_meta.and_then(|m| m.as_object()) {
            for (k, v) in client_meta {
                meta_obj.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        meta_obj
            .entry("resultType".to_string())
            .or_insert_with(|| serde_json::json!("complete"));
        meta_obj
            .entry("ttlMs".to_string())
            .or_insert_with(|| serde_json::json!(ttl));
        meta_obj
            .entry("cacheScope".to_string())
            .or_insert_with(|| serde_json::json!(scope));
        result.insert("_meta".to_string(), serde_json::Value::Object(meta_obj));
    }

    serde_json::to_string(&parsed).unwrap_or_else(|_| json.to_string())
}

fn server_instructions(cfg: &GatewayCfg) -> &'static str {
    if cfg.mega_tool {
        "HeliosDB CodeKB MCP server (legacy compact tool surface). Call `helios(action, args)` for indexed code+docs retrieval and Context Mode execution. CodeKB actions: `ask`, `atlas`, `doc_lookup`, `doc_drift`, `symbol_card`, `semantic_filter`, `git_summary`, `branch_list`, `branch_diff`. Context actions: `run_sandbox`, `batch_execute`, `index_content`, `search_context`, `resume_session`, `get_context_stats`. Call `list_actions` for full schemas."
    } else if cfg.profile == mcp_trim::Profile::Codekb {
        "HeliosDB CodeKB MCP server (codekb 10-tool surface, MCP 2026-07-28). `lookup_file_or_doc` supports `content_mode` (`frontmatter`|`excerpt`|`metadata_only`|`full`) and `line_range` with inherited YAML `doc_meta`. `search_graph_context` supports `max_chunks_per_doc` and cross-modal edges. Read, diff, and refresh tools accept `branch` for zero-copy Git worktree CoW branches. Resources: `helios://atlas`, `helios://doc-drift`."
    } else if cfg.profile == mcp_trim::Profile::Discrete {
        "HeliosDB CodeKB MCP server (default 16 discrete tools, MCP 2026-07-28). CodeKB tools (`search_code_hybrid`, `search_graph_context`, `lookup_file_or_doc`, `get_symbol_definition`, `find_symbol_references`, `get_call_hierarchy`, `diff_ast`, `index_repository`, `refresh_git_changes`, `get_kb_status`) cover AST/GraphRAG/frontmatter/CoW branches. Context Mode tools (`run_sandbox`, `batch_execute`, `index_content`, `search_context`, `resume_session`, `get_context_stats`) keep raw large output out of context and persist compaction memory. Resources: `helios://atlas`, `helios://doc-drift`, `helios://session-state`, `helios://context-stats`. CLI: `setup`, `hook`, `context`, `doctor`, `drift`, `emit-agents-md`."
    } else {
        "HeliosDB CodeKB MCP server (profile tool surface). Key wrappers: `helios_ask`, `helios_atlas`, `helios_doc_lookup`, `helios_doc_drift`, `helios_symbol_card`, `helios_git_summary`. Context Mode tools (`run_sandbox`, `batch_execute`, `index_content`, `search_context`, `resume_session`, `get_context_stats`) remain directly callable. Resources: `helios://atlas`, `helios://doc-drift`, `helios://session-state`, `helios://context-stats`."
    }
}

fn extract_session_hint(req_meta: Option<&serde_json::Value>) -> Option<&str> {
    let meta = req_meta?.as_object()?;
    meta.get("sessionId")
        .or_else(|| meta.get("session_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn resources_list_response(req: &heliosdb_nano::mcp::rpc::RpcRequest) -> String {
    let id = req.id.clone().unwrap_or(serde_json::Value::Null);
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "resources": [
                {
                    "uri": "helios://atlas",
                    "name": "KB Atlas",
                    "description": "Pre-computed PageRank hub documents, shared artifacts, code hubs, and domain clusters.",
                    "mimeType": "text/markdown"
                },
                {
                    "uri": "helios://doc-drift",
                    "name": "Documentation Drift Report",
                    "description": "Documents referencing code or scripts modified after the document updated_at timestamp.",
                    "mimeType": "application/json"
                },
                {
                    "uri": "helios://session-state",
                    "name": "Session Compaction State",
                    "description": "Compact priority-decayed <codekb_session_state> block from the per-project context store.",
                    "mimeType": "text/plain"
                },
                {
                    "uri": "helios://context-stats",
                    "name": "Context Savings Statistics",
                    "description": "Live session and project byte/token savings, hook replacements, and spool status.",
                    "mimeType": "application/json"
                }
            ]
        }
    });
    serde_json::to_string(&payload).unwrap_or_default()
}

fn resources_read_response(
    db: &heliosdb_nano::EmbeddedDatabase,
    req: &heliosdb_nano::mcp::rpc::RpcRequest,
    cfg: &GatewayCfg,
) -> String {
    let id = req.id.clone().unwrap_or(serde_json::Value::Null);
    let uri = req
        .params
        .get("uri")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let session_hint = extract_session_hint(req.params.get("_meta"));

    let res = match uri {
        "helios://atlas" => {
            let label = cfg
                .runtime_ctx
                .as_deref()
                .and_then(|c| c.source_root.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("codekb");
            let atlas = distill::read_kb_atlas(db)
                .ok()
                .flatten()
                .or_else(|| distill::build_kb_atlas(db).ok());
            match atlas {
                Some(a) => Ok((
                    "text/markdown",
                    distill::render_agents_md_block(&a, label),
                )),
                None => Ok(("text/markdown", "KB atlas not available yet.".to_string())),
            }
        }
        "helios://doc-drift" => match drift::detect_doc_drift(db, 25, None) {
            Ok(report) => Ok((
                "application/json",
                serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string()),
            )),
            Err(e) => Err(format!("doc-drift failed: {e}")),
        },
        "helios://session-state" => {
            let Some(ctx) = cfg.runtime_ctx.as_deref() else {
                return plugin_handler_error_response(
                    id,
                    "helios://session-state requires server runtime context".to_string(),
                );
            };
            match ctx_store::ContextStore::open_for_workspace(&ctx.source_root) {
                Ok(store) => {
                    let sid = store.resolve_session_id(None, session_hint);
                    let events = store.read_session_events(&sid).unwrap_or_default();
                    let sources = store.list_session_sources(&sid, 20).unwrap_or_default();
                    let turn = events.iter().map(|e| e.turn).max().unwrap_or(0);
                    Ok((
                        "text/plain",
                        session_memory::render_session_state(&sid, &events, &sources, turn, ""),
                    ))
                }
                Err(e) => Err(format!("open context store failed: {e}")),
            }
        }
        "helios://context-stats" => {
            let Some(ctx) = cfg.runtime_ctx.as_deref() else {
                return plugin_handler_error_response(
                    id,
                    "helios://context-stats requires server runtime context".to_string(),
                );
            };
            match ctx_store::ContextStore::open_for_workspace(&ctx.source_root) {
                Ok(store) => {
                    let sid = store.resolve_session_id(None, session_hint);
                    match store.compute_stats(&sid, "mcp") {
                        Ok(stats) => Ok((
                            "application/json",
                            serde_json::to_string_pretty(&stats)
                                .unwrap_or_else(|_| "{}".to_string()),
                        )),
                        Err(e) => Err(format!("compute stats failed: {e}")),
                    }
                }
                Err(e) => Err(format!("open context store failed: {e}")),
            }
        }
        other => Err(format!("unknown resource URI `{other}`")),
    };

    match res {
        Ok((mime, text)) => serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "contents": [{
                    "uri": uri,
                    "mimeType": mime,
                    "text": text
                }]
            }
        }))
        .unwrap_or_default(),
        Err(msg) => serde_json::to_string(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32002,
                "message": msg
            }
        }))
        .unwrap_or_default(),
    }
}

fn server_discover_response(
    db: &heliosdb_nano::EmbeddedDatabase,
    req: &heliosdb_nano::mcp::rpc::RpcRequest,
    cfg: &GatewayCfg,
) -> String {
    let id = req.id.clone().unwrap_or(serde_json::Value::Null);
    let protocol_version = negotiate_protocol_version(&req.params);
    let tools = build_tools_list_array(db, cfg);
    let tool_count = tools.len();
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": protocol_version,
            "supportedProtocolVersions": [
                "2026-07-28",
                "2025-11-25",
                "2025-06-18",
                "2025-03-26"
            ],
            "serverInfo": {
                "name": "heliosdb-codekb-mcp",
                "version": env!("CARGO_PKG_VERSION"),
                "mcpName": "io.github.HeliosDatabase/heliosdb-codekb-mcp",
                "engine": {
                    "name": "heliosdb-nano",
                    "version": discrete_tools::embedded_nano_version()
                }
            },
            "capabilities": {
                "tools": { "listChanged": false },
                "resources": { "subscribe": false, "listChanged": false },
                "discovery": { "stateless": true, "deterministic": true }
            },
            "toolSurface": cfg.surface_label(),
            "instructions": server_instructions(cfg),
            "tools": tools,
            "toolCount": tool_count,
            "stateless": true,
            "resultType": "complete",
            "ttlMs": DISCOVERY_TTL_MS,
            "cacheScope": "server",
            "_meta": {
                "protocolVersion": protocol_version,
                "resultType": "complete",
                "ttlMs": DISCOVERY_TTL_MS,
                "cacheScope": "server"
            }
        }
    });
    serde_json::to_string(&payload).unwrap_or_default()
}

/// Mega-tool dispatch on the incoming RpcRequest when `--legacy-compact-tool`
/// (`--mega-tool`) is active. Returns `Some(wire_response_json)` when the
/// request was a `tools/call` targeting `helios`, `None` otherwise.
fn mega_tool_dispatch(
    db: &heliosdb_nano::EmbeddedDatabase,
    req: &heliosdb_nano::mcp::rpc::RpcRequest,
    cfg: &GatewayCfg,
) -> Option<String> {
    if !cfg.mega_tool || req.method != "tools/call" {
        return None;
    }
    let name = tools_call_name(&req.params)?;
    if name != wrappers::MEGA_TOOL_NAME {
        return None;
    }
    let args = req
        .params
        .get("arguments")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let id = req.id.clone().unwrap_or(serde_json::Value::Null);
    let action = match args.get("action").and_then(|v| v.as_str()) {
        Some(a) => a.to_string(),
        None => {
            return Some(plugin_handler_error_response(
                id,
                "helios mega-tool requires `action` string argument".to_string(),
            ));
        }
    };
    let sub_args = args.get("args").cloned().unwrap_or(serde_json::json!({}));
    let session_hint = extract_session_hint(req.params.get("_meta"));
    if let Some(resolved) = wrappers::resolve_action_name(&action) {
        if discrete_tools::is_context_tool(resolved) {
            if let Some(result) = discrete_tools::dispatch_discrete_with_session(
                db,
                cfg.runtime_ctx.as_deref(),
                resolved,
                &sub_args,
                session_hint,
            ) {
                let raw = match result {
                    Ok(v) => discrete_success_response(id, v),
                    Err(msg) => plugin_handler_error_response(id, msg),
                };
                return Some(apply_gateway_rewrite(&raw, "tools/call", cfg));
            }
        }
    }
    if let Some(result) = wrappers::dispatch_mega(db, &action, &sub_args) {
        let raw = match result {
            Ok(v) => plugin_success_response(id, v),
            Err(msg) => plugin_handler_error_response(id, msg),
        };
        return Some(apply_gateway_rewrite(&raw, "tools/call", cfg));
    }
    if let Some(engine_tool) = wrappers::resolve_action_name(&action) {
        let inner_req = heliosdb_nano::mcp::rpc::RpcRequest {
            jsonrpc: "2.0".to_string(),
            id: req.id.clone(),
            method: "tools/call".to_string(),
            params: serde_json::json!({"name": engine_tool, "arguments": sub_args}),
        };
        let resp = heliosdb_nano::mcp::rpc::handle_rpc_with_db(db, inner_req);
        let raw = serde_json::to_string(&resp).unwrap_or_default();
        return Some(apply_gateway_rewrite(&raw, "tools/call", cfg));
    }
    Some(plugin_handler_error_response(
        id,
        format!(
            "unknown helios action `{action}` — call action=\"list_actions\" for the catalogue"
        ),
    ))
}

/// Shared synchronous RPC dispatch used by both the HTTP gateway (via
/// `spawn_blocking`) and the stdio loop so rewrite/cap/plugin behavior
/// stays identical across transports.
fn dispatch_rpc_with_gateway(
    db: &heliosdb_nano::EmbeddedDatabase,
    req: heliosdb_nano::mcp::rpc::RpcRequest,
    cfg: &GatewayCfg,
) -> String {
    let method = req.method.clone();
    let req_meta = req.params.get("_meta").cloned();
    let call_name = if method == "tools/call" {
        tools_call_name(&req.params).map(str::to_string)
    } else {
        None
    };
    let call_args = if method == "tools/call" {
        req.params.get("arguments").cloned()
    } else {
        None
    };

    let raw_out = if method == "server/discover" {
        server_discover_response(db, &req, cfg)
    } else if method == "resources/list" {
        resources_list_response(&req)
    } else if method == "resources/read" {
        resources_read_response(db, &req, cfg)
    } else if method == "initialize" {
        let negotiated = negotiate_protocol_version(&req.params);
        let resp = heliosdb_nano::mcp::rpc::handle_rpc_with_db(db, req);
        let mut parsed = serde_json::to_value(&resp).unwrap_or_default();
        if let Some(result) = parsed.get_mut("result").and_then(|r| r.as_object_mut()) {
            result.insert(
                "protocolVersion".to_string(),
                serde_json::Value::String(negotiated.to_string()),
            );
            result.insert(
                "instructions".to_string(),
                serde_json::Value::String(server_instructions(cfg).to_string()),
            );
        }
        serde_json::to_string(&parsed).unwrap_or_default()
    } else if let Some(mega_resp) = mega_tool_dispatch(db, &req, cfg) {
        mega_resp
    } else {
        let id = req.id.clone().unwrap_or(serde_json::Value::Null);
        let mut handled: Option<String> = None;

        if method == "tools/call" {
            if let Some(name) = tools_call_name(&req.params) {
                let sub_args = req
                    .params
                    .get("arguments")
                    .unwrap_or(&serde_json::Value::Null);
                let session_hint = extract_session_hint(req_meta.as_ref());
                if let Some(result) = discrete_tools::dispatch_discrete_with_session(
                    db,
                    cfg.runtime_ctx.as_deref(),
                    name,
                    sub_args,
                    session_hint,
                ) {
                    let raw = match result {
                        Ok(v) => discrete_success_response(id.clone(), v),
                        Err(msg) => plugin_handler_error_response(id.clone(), msg),
                    };
                    handled = Some(apply_gateway_rewrite(&raw, "tools/call", cfg));
                } else if cfg.inject_plugin_tools {
                    if let Some(result) = wrappers::dispatch(db, name, sub_args) {
                        let raw = match result {
                            Ok(v) => plugin_success_response(id.clone(), v),
                            Err(msg) => plugin_handler_error_response(id.clone(), msg),
                        };
                        handled = Some(apply_gateway_rewrite(&raw, "tools/call", cfg));
                    }
                }
            }
        }

        if let Some(out) = handled {
            out
        } else {
            let resp = heliosdb_nano::mcp::rpc::handle_rpc_with_db(db, req);
            let json = serde_json::to_string(&resp).unwrap_or_default();
            apply_gateway_rewrite(&json, &method, cfg)
        }
    };

    stamp_mcp_2026_metadata(
        &raw_out,
        &method,
        call_name.as_deref(),
        call_args.as_ref(),
        req_meta.as_ref(),
    )
}

/// Extract `params.name` from a `tools/call` request so the dispatch
/// layer can short-circuit to a plugin wrapper before the engine
/// runs. Returns `None` for missing / non-string `name`.
fn tools_call_name(params: &serde_json::Value) -> Option<&str> {
    params.get("name").and_then(|v| v.as_str())
}

fn discrete_success_response(id: serde_json::Value, value: serde_json::Value) -> String {
    let envelope = discrete_tools::wrap_discrete_call_result(value);
    serde_json::to_string(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": envelope,
    }))
    .unwrap_or_else(|_| String::new())
}

/// Build a JSON-RPC `result` envelope for a successful plugin
/// dispatch, mirroring the engine's `RpcResponse::success` shape.
fn plugin_success_response(id: serde_json::Value, value: serde_json::Value) -> String {
    let envelope = wrappers::wrap_call_result(value);
    serde_json::to_string(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": envelope,
    }))
    .unwrap_or_else(|_| String::new())
}

/// Build a JSON-RPC `result` envelope marked `isError: true` for a
/// plugin handler's user-facing failure.
fn plugin_handler_error_response(id: serde_json::Value, msg: String) -> String {
    let envelope = wrappers::wrap_call_error(msg);
    serde_json::to_string(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": envelope,
    }))
    .unwrap_or_else(|_| String::new())
}

fn header_str<'a>(
    headers: &'a axum::http::HeaderMap,
    name: &str,
) -> std::result::Result<Option<&'a str>, String> {
    let Some(val) = headers.get(name) else {
        return Ok(None);
    };
    val.to_str()
        .map(|s| Some(s.trim()))
        .map_err(|_| format!("header `{name}` is not valid ASCII/UTF-8"))
}

/// Enforce MCP 2026-07-28 HTTP header-vs-JSON-RPC body consistency.
/// Returns `Err(reason)` mapped to JSON-RPC `-32020` (HTTP 400).
fn validate_mcp_http_headers(
    headers: &axum::http::HeaderMap,
    req: &heliosdb_nano::mcp::rpc::RpcRequest,
) -> std::result::Result<Option<String>, String> {
    let hdr_proto = header_str(headers, "MCP-Protocol-Version")?;
    if let Some(proto) = hdr_proto {
        if !is_supported_protocol_version(proto) {
            return Err(format!("unsupported MCP-Protocol-Version header `{proto}`"));
        }
        if let Some(body_proto) = req.params.get("protocolVersion").and_then(|v| v.as_str()) {
            if body_proto != proto {
                return Err(format!(
                    "MCP-Protocol-Version header `{proto}` does not match params.protocolVersion `{body_proto}`"
                ));
            }
        }
        if let Some(meta_proto) = req
            .params
            .get("_meta")
            .and_then(|m| m.get("protocolVersion"))
            .and_then(|v| v.as_str())
        {
            if meta_proto != proto {
                return Err(format!(
                    "MCP-Protocol-Version header `{proto}` does not match params._meta.protocolVersion `{meta_proto}`"
                ));
            }
        }
    }

    if let Some(hdr_method) = header_str(headers, "Mcp-Method")? {
        if hdr_method != req.method {
            return Err(format!(
                "Mcp-Method header `{hdr_method}` does not match JSON-RPC method `{}`",
                req.method
            ));
        }
    }

    if let Some(hdr_name) = header_str(headers, "Mcp-Name")? {
        match req.method.as_str() {
            "tools/call" => {
                let body_name = req.params.get("name").and_then(|v| v.as_str());
                if body_name != Some(hdr_name) {
                    return Err(format!(
                        "Mcp-Name header `{hdr_name}` does not match params.name `{}`",
                        body_name.unwrap_or("<missing>")
                    ));
                }
            }
            "resources/read" => {
                let body_uri = req.params.get("uri").and_then(|v| v.as_str());
                if body_uri != Some(hdr_name) {
                    return Err(format!(
                        "Mcp-Name header `{hdr_name}` does not match params.uri `{}`",
                        body_uri.unwrap_or("<missing>")
                    ));
                }
            }
            other => {
                return Err(format!(
                    "Mcp-Name header `{hdr_name}` is inconsistent with method `{other}`"
                ));
            }
        }
    }

    Ok(hdr_proto.map(str::to_string))
}

/// Build an axum `Router<()>` that mirrors the engine's `mcp_router`
/// shape while interposing our gateway on `POST /` and `POST /mcp`,
/// enforcing MCP 2026-07-28 HTTP rules, and augmenting `GET /info`.
fn build_http_gateway_router(db: Arc<EmbeddedDatabase>, cfg: GatewayCfg) -> axum::Router {
    use axum::extract::{Extension, State};
    use axum::http::{header, HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::Json;
    use heliosdb_nano::mcp::axum_routes::{handle_info, handle_sse, handle_ws_upgrade};
    use heliosdb_nano::mcp::rpc::RpcRequest;
    use heliosdb_nano::mcp::McpState;

    async fn gateway_post(
        State(state): State<McpState>,
        Extension(cfg): Extension<GatewayCfg>,
        headers: axum::http::HeaderMap,
        Json(req): Json<RpcRequest>,
    ) -> impl IntoResponse {
        let validated_proto = match validate_mcp_http_headers(&headers, &req) {
            Ok(proto) => proto,
            Err(reason) => {
                let err_body = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req.id.unwrap_or(serde_json::Value::Null),
                    "error": {
                        "code": -32020,
                        "message": reason,
                    }
                })
                .to_string();
                return (
                    StatusCode::BAD_REQUEST,
                    [(header::CONTENT_TYPE, "application/json")],
                    err_body,
                )
                    .into_response();
            }
        };

        // JSON-RPC 2.0 notifications carry no `id` and expect no RPC body.
        if req.id.is_none() {
            return StatusCode::ACCEPTED.into_response();
        }

        let db = Arc::clone(&state.db);
        let out =
            tokio::task::spawn_blocking(move || dispatch_rpc_with_gateway(db.as_ref(), req, &cfg))
                .await
                .unwrap_or_else(|e| {
                    plugin_handler_error_response(
                        serde_json::Value::Null,
                        format!("MCP worker panicked: {e}"),
                    )
                });

        let proto_val = validated_proto.unwrap_or_else(|| DEFAULT_PROTOCOL_VERSION.to_string());
        let mut resp = (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            out,
        )
            .into_response();
        if let Ok(hv) = HeaderValue::from_str(&proto_val) {
            resp.headers_mut().insert("MCP-Protocol-Version", hv);
        }
        resp
    }

    async fn mcp_method_not_allowed() -> impl IntoResponse {
        (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "POST")],
            "Method Not Allowed: POST JSON-RPC 2.0 to /mcp",
        )
    }

    async fn gateway_health() -> impl IntoResponse {
        (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
                "nano_version": discrete_tools::embedded_nano_version()
            })),
        )
    }

    async fn gateway_info(
        State(state): State<McpState>,
        headers: axum::http::HeaderMap,
    ) -> impl IntoResponse {
        let resp = handle_info(State(state), headers).await;
        if resp.status() != StatusCode::OK {
            return resp;
        }
        let (mut parts, body) = resp.into_parts();
        let Ok(bytes) = axum::body::to_bytes(body, 2 * 1024 * 1024).await else {
            return axum::http::Response::from_parts(parts, axum::body::Body::empty());
        };
        if let Ok(mut info) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let Some(obj) = info.as_object_mut() {
                obj.insert("wrapper_cache".to_string(), wrappers::cache_stats_json());
            }
            parts.headers.remove(header::CONTENT_LENGTH);
            return (parts.status, parts.headers, axum::Json(info)).into_response();
        }
        axum::http::Response::from_parts(parts, axum::body::Body::from(bytes))
    }

    let state = McpState::new(db);
    axum::Router::new()
        .route("/", post(gateway_post))
        .route(
            "/mcp",
            post(gateway_post)
                .get(mcp_method_not_allowed)
                .delete(mcp_method_not_allowed),
        )
        .route("/ws", get(handle_ws_upgrade))
        .route("/sse", get(handle_sse))
        .route("/info", get(gateway_info))
        .route("/health", get(gateway_health))
        .layer(Extension(cfg))
        .with_state(state)
}

/// Custom JSON-RPC stdio loop that mirrors `heliosdb_nano::mcp::McpServer::run`
/// but post-processes every response through the plugin gateway before
/// writing it to stdout.
///
/// When `inject_plugin_tools` is false (stdio `--profile full` with
/// description stripping off and no result cap), plugin tools are not
/// injected or dispatched, and `tools/call` progress tokens stream the
/// same `notifications/progress` lines as the engine loop. Other modes
/// answer progress-token calls synchronously, then trim the final
/// response. `initialized` notifications are no-ops, same as the engine.
fn progress_token(params: &serde_json::Value) -> Option<serde_json::Value> {
    let token = params.get("_meta")?.get("progressToken")?;
    if token.is_string() || token.is_number() {
        Some(token.clone())
    } else {
        None
    }
}

async fn stream_engine_tool_call(
    stdout: &mut std::io::Stdout,
    db: Arc<heliosdb_nano::EmbeddedDatabase>,
    id: serde_json::Value,
    name: Option<String>,
    args: serde_json::Value,
    token: serde_json::Value,
) -> Result<()> {
    use std::io::Write;

    let Some(name) = name else {
        let err = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32000, "message": "tools/call requires 'name'" }
        });
        writeln!(stdout, "{err}")
            .and_then(|()| stdout.flush())
            .map_err(|e| anyhow::anyhow!("stdout write failed: {e}"))?;
        return Ok(());
    };

    let (mut rx, handle) = heliosdb_nano::mcp::streaming::call_tool_streaming(Some(db), name, args);
    while let Some(ev) = rx.recv().await {
        let mut params = serde_json::json!({
            "progressToken": token,
            "progress": ev.progress,
        });
        if let Some(total) = ev.total {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("total".into(), serde_json::Value::from(total));
            }
        }
        if let Some(msg) = ev.message {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("message".into(), serde_json::Value::String(msg));
            }
        }
        let notif = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": params,
        });
        writeln!(stdout, "{notif}")
            .and_then(|()| stdout.flush())
            .map_err(|e| anyhow::anyhow!("stdout write failed: {e}"))?;
    }

    let outcome = handle.await.unwrap_or_else(|e| {
        heliosdb_nano::mcp::tools::ToolOutcome::err(format!("tool task panicked: {e}"))
    });
    let resp = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "isError": outcome.is_error,
            "content": [{ "type": "text", "text": outcome.payload.to_string() }]
        }
    });
    writeln!(stdout, "{resp}")
        .and_then(|()| stdout.flush())
        .map_err(|e| anyhow::anyhow!("stdout write failed: {e}"))
}
async fn stdio_loop_with_gateway(
    db: Arc<heliosdb_nano::EmbeddedDatabase>,
    cfg: &GatewayCfg,
) -> Result<()> {
    use heliosdb_nano::mcp::rpc::RpcRequest;
    use std::io::{BufRead, BufReader, Write};

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let reader = BufReader::new(stdin.lock());

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                tracing::error!(error = %e, "stdin read failed");
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }

        let req: RpcRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                // Wire-level parse error — emit a JSON-RPC parse-error
                // response so the client can recover.
                let err = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": serde_json::Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                writeln!(stdout, "{}", err)
                    .and_then(|()| stdout.flush())
                    .map_err(|e| anyhow::anyhow!("stdout write failed: {e}"))?;
                continue;
            }
        };

        // JSON-RPC 2.0 notifications omit `id` and expect no reply.
        if req.id.is_none() {
            continue;
        }

        // Engine-loop compatibility: when plugin tools are not injected,
        // stream progress tokens the way `McpServer::run` does.
        if !cfg.inject_plugin_tools && req.method == "tools/call" {
            if let Some(token) = progress_token(&req.params) {
                let id = req.id.clone().unwrap_or(serde_json::Value::Null);
                let name = tools_call_name(&req.params).map(str::to_string);
                let args = req
                    .params
                    .get("arguments")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                stream_engine_tool_call(&mut stdout, db.clone(), id, name, args, token).await?;
                continue;
            }
        }

        let out_line = dispatch_rpc_with_gateway(db.as_ref(), req, cfg);
        writeln!(stdout, "{out_line}")
            .and_then(|()| stdout.flush())
            .map_err(|e| anyhow::anyhow!("stdout write failed: {e}"))?;
    }
    Ok(())
}

fn init(
    source: &std::path::Path,
    mode: KbMode,
    kb_override: Option<&std::path::Path>,
) -> Result<()> {
    let source = source.canonicalize().with_context(|| {
        format!(
            "source path `{}` must exist and be canonicalisable",
            source.display()
        )
    })?;
    let spec = KbSpec::resolve(&source, mode, kb_override)?;

    std::fs::create_dir_all(&spec.kb_dir)
        .with_context(|| format!("failed to create KB directory {}", spec.kb_dir.display()))?;

    if mode == KbMode::CoLocated {
        ensure_gitignore_entry(&source, ".helios-kb/")?;
    }

    let mut cfg = Config::load_or_default()?;
    cfg.upsert_kb(&source, spec.clone());
    cfg.save()?;

    eprintln!("✓ KB created at {}", spec.kb_dir.display());
    eprintln!("✓ source `{}` → mode `{}`", source.display(), mode.as_str());
    if mode == KbMode::CoLocated {
        eprintln!("✓ `.helios-kb/` added to {}/.gitignore", source.display());
    }
    eprintln!("✓ config persisted at {}", Config::path()?.display());
    eprintln!();
    eprintln!("Next: register the MCP server with your agent and start a session.");
    Ok(())
}

fn context_cli(action: ContextAction) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match action {
        ContextAction::Stats {
            source,
            session,
            json,
        } => {
            let ws = source.unwrap_or(cwd);
            let store = ctx_store::ContextStore::open_for_workspace(&ws)?;
            let sid = store.resolve_session_id(session.as_deref(), None);
            let stats = store.compute_stats(&sid, "cli")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&stats)?);
            } else {
                println!("{}", stats.report);
            }
            Ok(())
        }
        ContextAction::Search {
            source,
            queries,
            scope,
            handle,
            offset,
            timeline,
        } => {
            let ws = source.unwrap_or(cwd);
            let worktree = ws
                .canonicalize()
                .unwrap_or_else(|_| ws.clone())
                .to_string_lossy()
                .into_owned();
            let store = ctx_store::ContextStore::open_for_workspace(&ws)?;
            let sid = store.resolve_session_id(None, None);
            let sort = if timeline { "timeline" } else { "relevance" };
            let resp = store.search(ctx_store::SearchRequest {
                session_id: &sid,
                worktree: &worktree,
                queries: &queries,
                scope: &scope,
                source: handle.as_deref(),
                offset,
                sort,
                after: None,
            })?;
            println!("{}", resp.text);
            Ok(())
        }
        ContextAction::Resume {
            source,
            session,
            seq,
        } => {
            let ws = source.unwrap_or(cwd);
            let store = ctx_store::ContextStore::open_for_workspace(&ws)?;
            let sid = store.resolve_session_id(session.as_deref(), None);
            if let Some(target_seq) = seq {
                match store.read_event_by_seq(&sid, target_seq)? {
                    Some(ev) => println!("{}", ev.body),
                    None => bail!("no event #{target_seq} found for session `{sid}`"),
                }
            } else {
                let events = store.read_session_events(&sid)?;
                let sources = store.list_session_sources(&sid, 20)?;
                let turn = events.iter().map(|e| e.turn).max().unwrap_or(0);
                println!(
                    "{}",
                    session_memory::render_session_state(&sid, &events, &sources, turn, "")
                );
            }
            Ok(())
        }
        ContextAction::Purge {
            source,
            older_than_days,
            all,
        } => {
            let ws = source.unwrap_or(cwd);
            let store = ctx_store::ContextStore::open_for_workspace(&ws)?;
            let report = store.purge(older_than_days, all)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
    }
}

fn doctor(
    source: Option<&std::path::Path>,
    branch: Option<&str>,
    mcp_url: Option<&str>,
    hygiene: bool,
    as_json: bool,
) -> Result<()> {
    let cfg_path = Config::path()?;
    let cfg = Config::load_or_default()?;
    let cache_dir = embedder::resolve_cache_dir();
    let (cache_state, cache_path) = embedder::inspect_cache_dir_status(&cache_dir);
    let canonical_opt = source
        .map(|s| {
            s.canonicalize().with_context(|| {
                format!(
                    "source path `{}` must exist and be canonicalisable",
                    s.display()
                )
            })
        })
        .transpose()?;
    let agents = setup::inspect_agents_for_doctor(canonical_opt.as_deref());
    let ctx_ws = canonical_opt
        .clone()
        .or_else(|| std::env::current_dir().ok());
    let ctx_stats = ctx_ws.as_deref().and_then(|ws| {
        let store = ctx_store::ContextStore::open_for_workspace(ws).ok()?;
        let sid = store.resolve_session_id(None, None);
        store.compute_stats(&sid, "doctor").ok()
    });

    if as_json {
        let payload = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "config_path": cfg_path.display().to_string(),
            "default_mode": cfg.default_mode.as_str(),
            "model_cache": { "path": cache_path, "state": cache_state },
            "source": canonical_opt.as_ref().map(|p| p.display().to_string()),
            "agents": agents,
            "context_store": ctx_stats,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    println!("binary : heliosdb-codekb-mcp {}", env!("CARGO_PKG_VERSION"));
    println!("config : {}", cfg_path.display());
    println!("default-mode : {}", cfg.default_mode.as_str());
    println!("model cache : {cache_path} ({cache_state})");
    println!(
        "serve defaults : profile={} legacy_compact_tool={} wrapper_cache_size={}",
        cfg.serve.profile.as_deref().unwrap_or("(default discrete)"),
        cfg.serve
            .mega_tool
            .map(|v| v.to_string())
            .unwrap_or_else(|| "(default false)".to_string()),
        cfg.serve
            .wrapper_cache_size
            .map(|v| v.to_string())
            .unwrap_or_else(|| "(default 128 in discrete/compact mode)".to_string())
    );

    if let Some(ref stats) = ctx_stats {
        println!(
            "context: project={} sources={} events={} spool={} saved={}B ({:.1}%)",
            stats.project_key,
            stats.source_count,
            stats.event_count,
            stats.pending_spool_count,
            stats.project.saved_bytes,
            stats.project.reduction_pct
        );
    }

    println!("agents :");
    for a in &agents {
        if a.installed || a.mcp_registered || a.hooks_registered {
            println!(
                "         {:<12} mcp={} hooks={}",
                a.agent,
                if a.mcp_registered { "ok" } else { "no" },
                if a.hooks_registered { "ok" } else { "no" }
            );
            if let Some(ref w) = a.warning {
                println!("         WARN: {w}");
            }
        }
    }

    if let Some(ref canonical) = canonical_opt {
        let resolved_branch = branch
            .map(|b| kb::resolve_branch_arg(Some(b), Some(canonical)))
            .transpose()?;
        println!("source : {}", canonical.display());
        match lookup_kb_spec(canonical, None) {
            Ok(spec) => {
                println!("kb     : {}", spec.kb_dir.display());
                println!("mode   : {}", spec.mode.as_str());
                let lock_path = spec.kb_dir.join("LOCK");
                if lock_path.exists() {
                    let holders = find_lock_holders(&lock_path);
                    if holders.is_empty() {
                        println!(
                            "lock   : {} exists, no local process currently has it open",
                            lock_path.display()
                        );
                    } else {
                        println!("lock   : {} held/open by:", lock_path.display());
                        for pid in holders {
                            let cmd = proc_cmdline(pid).unwrap_or_else(|| "(unknown)".to_string());
                            println!("         pid {pid}: {cmd}");
                        }
                    }
                } else {
                    println!("lock   : no LOCK file at {}", lock_path.display());
                }
                print_resume_state(&spec.kb_dir);
                print_quality_phase(&spec.kb_dir);
                print_kb_live_stats(&spec.kb_dir, resolved_branch.as_deref());
                if hygiene {
                    print_doctor_hygiene(canonical, &spec.kb_dir, resolved_branch.as_deref());
                }
            }
            Err(_) => println!("kb     : no KB configured for {}", canonical.display()),
        }
    } else if hygiene {
        print_cwd_cache_warning(None);
    }

    if let Some(url) = mcp_url {
        print_mcp_http_info(url);
    }

    Ok(())
}

fn print_cwd_cache_warning(source: Option<&std::path::Path>) {
    if let Ok(cwd) = std::env::current_dir() {
        let stale = cwd.join(".fastembed_cache");
        if stale.exists() {
            println!(
                "hygiene WARN: stale .fastembed_cache directory at {} (models now resolve via {})",
                stale.display(),
                embedder::resolve_cache_dir().display()
            );
        }
    }
    if let Some(src) = source {
        let stale = src.join(".fastembed_cache");
        if stale.exists() {
            println!(
                "hygiene WARN: stale .fastembed_cache inside source tree at {}",
                stale.display()
            );
        }
    }
}

fn print_doctor_hygiene(source: &std::path::Path, kb_dir: &std::path::Path, branch: Option<&str>) {
    print_cwd_cache_warning(Some(source));
    let Ok(db) = EmbeddedDatabase::open_read_only(kb_dir) else {
        println!(
            "hygiene: could not open KB read-only at {}",
            kb_dir.display()
        );
        return;
    };
    let _ = kb::with_branch_scope(&db, branch, || {
        print_doctor_hygiene_inner(&db);
        Ok(())
    });
}

fn print_doctor_hygiene_inner(db: &EmbeddedDatabase) {
    let preset = embedder::load_kb_embed_model(db);
    println!(
        "hygiene: embed_model={} multilingual={}",
        preset.as_str(),
        preset.is_multilingual()
    );

    let mut warnings = 0usize;
    let v_str = |v: Option<&heliosdb_nano::Value>| match v {
        Some(heliosdb_nano::Value::String(s)) => Some(s.clone()),
        _ => None,
    };

    // 1. Check DocChunk single-file byte dominance (>25%) and non-English prose ratio.
    if let Ok(rows) = db.query(
        "SELECT COALESCE(source_ref, ''), COALESCE(text, '') FROM _hdb_graph_nodes WHERE node_kind = 'DocChunk'",
        &[],
    ) {
        let mut by_doc: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut total_bytes: usize = 0;
        let mut total_alpha: usize = 0;
        let mut non_ascii_letters: usize = 0;
        let mut non_en_stop_hits: usize = 0;
        let mut word_count: usize = 0;

        for r in rows {
            let sref = v_str(r.values.first()).unwrap_or_default();
            let text = v_str(r.values.get(1)).unwrap_or_default();
            let body = frontmatter::strip_breadcrumb_header(&text);
            let rel = frontmatter::parse_doc_rel_path_from_source_ref(&sref)
                .unwrap_or(&sref)
                .to_string();
            *by_doc.entry(rel).or_insert(0) += body.len();
            total_bytes += body.len();
            // Sample up to 600 chars / 80 words per chunk so a single huge log/trace
            // blob does not skew language detection across prose runbooks.
            for c in body.chars().take(600) {
                if c.is_alphabetic() {
                    total_alpha += 1;
                    if !c.is_ascii() {
                        non_ascii_letters += 1;
                    }
                }
            }
            for w in body.split_whitespace().take(80) {
                word_count += 1;
                let lw = w.trim_matches(|c: char| !c.is_alphabetic()).to_ascii_lowercase();
                if matches!(
                    lw.as_str(),
                    "und"
                        | "oder"
                        | "für"
                        | "über"
                        | "nicht"
                        | "eine"
                        | "einer"
                        | "einen"
                        | "wird"
                        | "werden"
                        | "sind"
                        | "mit"
                        | "bei"
                        | "vom"
                        | "zum"
                        | "zur"
                        | "avec"
                        | "pour"
                        | "dans"
                        | "sont"
                        | "une"
                ) {
                    non_en_stop_hits += 1;
                }
            }
        }

        if total_bytes > 0 {
            if let Some((top_doc, top_bytes)) = by_doc.iter().max_by_key(|(_, b)| *b) {
                let share = (*top_bytes as f64 / total_bytes as f64) * 100.0;
                if share > 25.0 && by_doc.len() >= 2 {
                    println!(
                        "hygiene WARN: `{top_doc}` accounts for {share:.1}% of DocChunk bytes ({top_bytes}/{total_bytes}); consider excluding data blobs via .heliosignore or --max-data-file-bytes"
                    );
                    warnings += 1;
                }
            }
        }
        let non_ascii_pct = if total_alpha > 0 {
            (non_ascii_letters as f64 / total_alpha as f64) * 100.0
        } else {
            0.0
        };
        let stop_pct = if word_count > 0 {
            (non_en_stop_hits as f64 / word_count as f64) * 100.0
        } else {
            0.0
        };
        if !preset.is_multilingual() && (non_ascii_pct > 1.5 || stop_pct > 1.5) {
            println!(
                "hygiene WARN: detected non-English prose (non-ASCII={non_ascii_pct:.1}%, stopword_hits={stop_pct:.1}%) with English-only `{}`; re-ingest with `--embed-model multilingual-e5-small`",
                preset.as_str()
            );
            warnings += 1;
        }

        // 2. Check cross-doc connectivity on multi-doc corpora.
        if by_doc.len() >= 3 {
            let edge_count = db
                .query(
                    "SELECT count(*) FROM _hdb_graph_edges WHERE edge_kind IN ('DOC_LINKS_TO', 'REFERENCES_ARTIFACT', 'MENTIONS')",
                    &[],
                )
                .ok()
                .and_then(|rs| rs.first().and_then(|r| r.values.first()).cloned())
                .and_then(|v| match v {
                    heliosdb_nano::Value::Int8(n) => Some(n),
                    heliosdb_nano::Value::Int4(n) => Some(i64::from(n)),
                    _ => None,
                })
                .unwrap_or(0);
            if edge_count == 0 {
                println!(
                    "hygiene WARN: 0 cross-doc or artifact edges found across {} doc files",
                    by_doc.len()
                );
                warnings += 1;
            }
        }
    }

    if warnings == 0 {
        println!("hygiene OK: no corpus hygiene anomalies detected");
    }
}

fn resolve_kb_for_cli(
    source: Option<&std::path::Path>,
    kb: Option<&std::path::Path>,
) -> Result<(PathBuf, String)> {
    if let Some(kb_path) = kb {
        let label = source
            .and_then(|s| s.file_name())
            .or_else(|| kb_path.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("hybrid-kb")
            .to_string();
        return Ok((kb_path.to_path_buf(), label));
    }
    let Some(src) = source else {
        bail!("pass either --source <PATH> or --kb <PATH>");
    };
    let canonical = src.canonicalize().unwrap_or_else(|_| src.to_path_buf());
    let kb_dir = match lookup_kb_spec(&canonical, None) {
        Ok(spec) => spec.kb_dir,
        Err(_) if canonical.join(".helios-kb").exists() => canonical.join(".helios-kb"),
        Err(e) => return Err(e),
    };
    let label = canonical
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("codekb")
        .to_string();
    Ok((kb_dir, label))
}

fn emit_agents_md_cli(
    source: Option<&std::path::Path>,
    kb: Option<&std::path::Path>,
    branch: Option<&str>,
    out: Option<&std::path::Path>,
) -> Result<()> {
    let (kb_dir, label) = resolve_kb_for_cli(source, kb)?;
    let resolved_branch = branch
        .map(|b| kb::resolve_branch_arg(Some(b), source))
        .transpose()?;
    let atlas = if let Ok(db_ro) = EmbeddedDatabase::open_read_only(&kb_dir) {
        if let Ok(Some(a)) = kb::with_branch_scope(&db_ro, resolved_branch.as_deref(), || {
            distill::read_kb_atlas(&db_ro)
        }) {
            a
        } else {
            drop(db_ro);
            let db_rw = EmbeddedDatabase::new(&kb_dir)?;
            kb::with_branch_scope(&db_rw, resolved_branch.as_deref(), || {
                distill::build_kb_atlas(&db_rw)
            })?
        }
    } else {
        let db_rw = EmbeddedDatabase::new(&kb_dir)?;
        kb::with_branch_scope(&db_rw, resolved_branch.as_deref(), || {
            distill::build_kb_atlas(&db_rw)
        })?
    };
    let block = distill::render_agents_md_block(&atlas, &label);
    if let Some(target) = out {
        const START: &str = "<!-- HELIOS-CODEKB-ATLAS:START -->";
        const END: &str = "<!-- HELIOS-CODEKB-ATLAS:END -->";
        let updated = if target.exists() {
            let existing = std::fs::read_to_string(target)
                .with_context(|| format!("read {}", target.display()))?;
            if let (Some(s), Some(e)) = (existing.find(START), existing.find(END)) {
                let end_idx = e + END.len();
                let tail = existing[end_idx..].trim_start_matches('\n');
                let head = &existing[..s];
                if tail.is_empty() {
                    format!("{head}{block}")
                } else {
                    format!("{head}{block}\n{tail}")
                }
            } else if existing.is_empty() {
                block.clone()
            } else if existing.ends_with('\n') {
                format!("{existing}\n{block}")
            } else {
                format!("{existing}\n\n{block}")
            }
        } else {
            block.clone()
        };
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(target, updated).with_context(|| format!("write {}", target.display()))?;
        eprintln!("wrote KB atlas block to {}", target.display());
    } else {
        print!("{block}");
    }
    Ok(())
}

fn drift_cli(
    source: Option<&std::path::Path>,
    kb: Option<&std::path::Path>,
    branch: Option<&str>,
    limit: usize,
    path_prefix: Option<&str>,
    as_json: bool,
    fail_on_drift: bool,
) -> Result<()> {
    let (kb_dir, _) = resolve_kb_for_cli(source, kb)?;
    let resolved_branch = branch
        .map(|b| kb::resolve_branch_arg(Some(b), source))
        .transpose()?;
    let db = EmbeddedDatabase::open_read_only(&kb_dir)
        .or_else(|_| EmbeddedDatabase::new(&kb_dir))
        .with_context(|| format!("open KB at {}", kb_dir.display()))?;
    let report = kb::with_branch_scope(&db, resolved_branch.as_deref(), || {
        drift::detect_doc_drift(&db, limit, path_prefix)
    })?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "drift check: docs_checked={} links_checked={} stale={}",
            report.docs_checked,
            report.links_checked,
            report.stale_docs.len()
        );
        for item in &report.stale_docs {
            println!(
                "  [{}] {} -> {} (via {} `{}` | lag {}s)",
                item.doc_updated_at.as_deref().unwrap_or("untagged"),
                item.doc_path,
                item.code_path,
                item.via,
                item.evidence,
                item.lag_seconds
            );
        }
    }
    if fail_on_drift && !report.stale_docs.is_empty() {
        bail!(
            "detected {} potentially stale document(s)",
            report.stale_docs.len()
        );
    }
    Ok(())
}

fn print_mcp_http_info(url: &str) {
    let info_url = if url.trim_end_matches('/').ends_with("/info") {
        url.to_string()
    } else {
        format!("{}/info", url.trim_end_matches('/'))
    };
    let resp = match ureq::get(&info_url)
        .timeout(std::time::Duration::from_millis(1000))
        .call()
    {
        Ok(r) => r,
        Err(e) => {
            println!("http   : could not reach {info_url}: {e}");
            return;
        }
    };
    let info: serde_json::Value = match resp.into_json() {
        Ok(v) => v,
        Err(e) => {
            println!("http   : response from {info_url} was not JSON: {e}");
            return;
        }
    };
    let name = info["serverInfo"]["name"].as_str().unwrap_or("(unknown)");
    let protocol = info["protocolVersion"].as_str().unwrap_or("(unknown)");
    let tool_count = info["tool_count"]
        .as_u64()
        .or_else(|| info["tools"].as_array().map(|a| a.len() as u64))
        .unwrap_or(0);
    println!("http   : reachable at {info_url}");
    println!("         server={name} protocol={protocol} tools={tool_count}");
    if let Some(cache) = info.get("cache") {
        let size = cache.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let cap = cache.get("capacity").and_then(|v| v.as_u64()).unwrap_or(0);
        let hits = cache.get("hits").and_then(|v| v.as_u64()).unwrap_or(0);
        let misses = cache.get("misses").and_then(|v| v.as_u64()).unwrap_or(0);
        println!("         cache={size}/{cap} hits={hits} misses={misses}");
    }
    if let Some(wc) = info.get("wrapper_cache") {
        let size = wc.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let cap = wc.get("capacity").and_then(|v| v.as_u64()).unwrap_or(0);
        let hits = wc.get("hits").and_then(|v| v.as_u64()).unwrap_or(0);
        let misses = wc.get("misses").and_then(|v| v.as_u64()).unwrap_or(0);
        println!("         wrapper_cache={size}/{cap} hits={hits} misses={misses}");
    }
}

#[cfg(target_os = "linux")]
fn find_lock_holders(lock_path: &std::path::Path) -> Vec<u32> {
    let target = lock_path
        .canonicalize()
        .unwrap_or_else(|_| lock_path.to_path_buf());
    let mut out = Vec::new();
    let Ok(proc_entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in proc_entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = std::fs::read_dir(fd_dir) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(link) = std::fs::read_link(fd.path()) {
                if link == target {
                    out.push(pid);
                    break;
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(not(target_os = "linux"))]
fn find_lock_holders(_lock_path: &std::path::Path) -> Vec<u32> {
    Vec::new()
}

fn proc_cmdline(pid: u32) -> Option<String> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let mut s = String::from_utf8_lossy(&bytes).replace('\0', " ");
    if s.len() > 180 {
        s.truncate(180);
        s.push_str("...");
    }
    Some(s.trim().to_string())
}

fn status(
    source: Option<&std::path::Path>,
    branch: Option<&str>,
    mcp_url: Option<&str>,
) -> Result<()> {
    let cfg = Config::load_or_default()?;
    if let Some(s) = source {
        let s = s.canonicalize()?;
        let resolved_branch = branch
            .map(|b| kb::resolve_branch_arg(Some(b), Some(&s)))
            .transpose()?;
        match lookup_kb_spec(&s, None) {
            Ok(spec) => {
                println!("source : {}", s.display());
                println!("kb     : {}", spec.kb_dir.display());
                println!("mode   : {}", spec.mode.as_str());
                if let Some(ref b) = resolved_branch {
                    println!("branch : {b}");
                }
                if let Ok(meta) = std::fs::metadata(&spec.kb_dir) {
                    println!("kb-on-disk : exists ({} bytes top-level)", meta.len());
                } else {
                    println!("kb-on-disk : missing — run `init` again");
                }
                print_resume_state(&spec.kb_dir);
                print_quality_phase(&spec.kb_dir);
                print_kb_live_stats(&spec.kb_dir, resolved_branch.as_deref());
                if let Some(url) = mcp_url {
                    print_mcp_cache_stats(url);
                }
            }
            Err(_) => {
                println!("no KB configured for {}", s.display());
            }
        }
    } else {
        println!("config : {}", Config::path()?.display());
        println!("default-mode : {}", cfg.default_mode.as_str());
        println!("registered KBs ({}):", cfg.kbs.len());
        for (src, spec) in &cfg.kbs {
            println!(
                "  {}  →  {}  ({})",
                src,
                spec.kb_dir.display(),
                spec.mode.as_str()
            );
        }
    }
    Ok(())
}

/// Best-effort read-only open using Nano 5.0's lock-free `open_read_only`
/// so `status` and `doctor` report live counts even while `serve --http`
/// owns the RocksDB writer lock.
fn print_kb_live_stats(kb_dir: &std::path::Path, branch: Option<&str>) {
    if !kb_dir.exists() {
        return;
    }
    let db = match EmbeddedDatabase::open_read_only(kb_dir) {
        Ok(d) => d,
        Err(e) => {
            println!("kb stats  : (read-only open skipped: {e})");
            return;
        }
    };
    let branches = kb::list_branch_names(&db);
    if branches.len() > 1 || branch.is_some() {
        println!("branches  : {}", branches.join(", "));
    }
    let _ = kb::with_branch_scope(&db, branch, || {
        let count_if_exists = |tbl: &str| -> Option<i64> {
            let exists = db
                .query_params(
                    "SELECT 1 FROM information_schema.tables WHERE table_name = $1",
                    &[heliosdb_nano::Value::String(tbl.to_string())],
                )
                .ok()
                .is_some_and(|rows| !rows.is_empty());
            if !exists {
                return None;
            }
            let rows = db.query(&format!("SELECT COUNT(*) FROM {tbl}"), &[]).ok()?;
            match rows.first()?.values.first()? {
                heliosdb_nano::Value::Int8(n) => Some(*n),
                heliosdb_nano::Value::Int4(n) => Some(*n as i64),
                heliosdb_nano::Value::Int2(n) => Some(*n as i64),
                _ => None,
            }
        };
        let src = count_if_exists("src").unwrap_or(0);
        let docs = count_if_exists("docs").unwrap_or(0);
        let docs_md = count_if_exists("docs_md").unwrap_or(0);
        let code_files = count_if_exists("_hdb_code_files").unwrap_or(0);
        let symbols = count_if_exists("_hdb_code_symbols").unwrap_or(0);
        let sym_cards = count_if_exists("_hdb_plugin_symbol_cards").unwrap_or(0);
        let repomap_cards = count_if_exists("_hdb_plugin_repomap_cards").unwrap_or(0);
        let graph_nodes = count_if_exists("_hdb_graph_nodes").unwrap_or(0);

        println!(
            "kb tables : src={src} docs={docs} docs_md={docs_md} code_files={code_files} symbols={symbols}"
        );
        println!(
            "kb distill: symbol_cards={sym_cards} repomap_cards={repomap_cards} graph_nodes={graph_nodes}"
        );
        let embed_preset = embedder::load_kb_embed_model(&db);
        println!(
            "embed model: {} ({}-dim)",
            embed_preset.as_str(),
            embed_preset.dim()
        );
        #[cfg(feature = "wrappers-semantic")]
        {
            match semantic_index::open_symbol_vector_index(&db) {
                Ok(Some(idx)) => println!(
                    "vec index : {} vectors (pq={}, ram_bytes={})",
                    idx.len(),
                    idx.pq_active(),
                    idx.ram_vector_bytes()
                ),
                Ok(None) => println!("vec index : none"),
                Err(e) => println!("vec index : (unavailable: {e})"),
            }
            if let Ok(Some(didx)) = semantic_index::open_doc_chunk_vector_index(&db) {
                println!(
                    "doc vecs  : {} vectors (pq={}, ram_bytes={})",
                    didx.len(),
                    didx.pq_active(),
                    didx.ram_vector_bytes()
                );
            }
        }
        Ok(())
    });
}

/// Best-effort fetch + render of `cache` from the running MCP
/// server's `/info` endpoint.  Cache state is per-process (the
/// engine's `result_cache` is a `static`), so the only way for
/// `status` to see it is to talk to the live server.  A failure
/// is downgraded to a one-line note — never an exit code.
fn print_mcp_cache_stats(url: &str) {
    let info_url = if url.trim_end_matches('/').ends_with("/info") {
        url.to_string()
    } else {
        format!("{}/info", url.trim_end_matches('/'))
    };
    let resp = match ureq::get(&info_url)
        .timeout(std::time::Duration::from_millis(750))
        .call()
    {
        Ok(r) => r,
        Err(e) => {
            println!("mcp cache : (could not reach {info_url}: {e})");
            return;
        }
    };
    let info: serde_json::Value = match resp.into_json() {
        Ok(v) => v,
        Err(e) => {
            println!("mcp cache : (response from {info_url} was not JSON: {e})");
            return;
        }
    };
    let cache = match info.get("cache") {
        Some(c) if c.is_object() => c,
        _ => {
            println!("mcp cache : (server at {info_url} did not include `cache` field)");
            return;
        }
    };
    let size = cache.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
    let cap = cache.get("capacity").and_then(|v| v.as_u64()).unwrap_or(0);
    let gen_n = cache
        .get("generation")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let hits = cache.get("hits").and_then(|v| v.as_u64()).unwrap_or(0);
    let misses = cache.get("misses").and_then(|v| v.as_u64()).unwrap_or(0);
    let hit_rate = cache
        .get("hit_rate")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    println!(
        "mcp cache : {size} / {cap} entries, {:.1}% hit rate ({hits} hit / {misses} miss), gen {gen_n}",
        hit_rate * 100.0,
    );
    if let Some(wc) = info.get("wrapper_cache").filter(|v| v.is_object()) {
        let wsize = wc.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let wcap = wc.get("capacity").and_then(|v| v.as_u64()).unwrap_or(0);
        let whits = wc.get("hits").and_then(|v| v.as_u64()).unwrap_or(0);
        let wmisses = wc.get("misses").and_then(|v| v.as_u64()).unwrap_or(0);
        let whr = wc.get("hit_rate").and_then(|v| v.as_f64()).unwrap_or(0.0);
        println!(
            "wrap cache: {wsize} / {wcap} entries, {:.1}% hit rate ({whits} hit / {wmisses} miss)",
            whr * 100.0,
        );
    }
}

/// Pretty-print the ingest resume state (`.ingest-state.json`).
/// Silent when no checkpoint is present (the steady-state condition
/// — `ingest` clears the file on success).
fn print_resume_state(kb_dir: &std::path::Path) {
    let cp = match checkpoint::read(kb_dir) {
        Ok(Some(cp)) => cp,
        Ok(None) => return,
        Err(e) => {
            println!("ingest resume : (error reading checkpoint: {e})");
            return;
        }
    };
    let now = quality::now_secs();
    let elapsed = now.saturating_sub(cp.started_at_secs);
    println!(
        "ingest resume : interrupted at phase = {:?} ({} ago) — re-run `ingest` to continue",
        cp.phase,
        quality::fmt_duration_secs(elapsed),
    );
}

/// Pretty-print the quality phase (background-embedding child) state.
/// No-op when no progress file exists.
fn print_quality_phase(kb_dir: &std::path::Path) {
    let path = quality::progress_path(kb_dir);
    let progress = match quality::read(&path) {
        Ok(p) => p,
        Err(e) => {
            println!("quality phase : (error reading {}: {e})", path.display());
            return;
        }
    };
    match quality::classify(progress) {
        Phase::NotStarted => {
            // Don't print anything — silence is the right default.
        }
        Phase::Running { p, alive } => {
            let now = quality::now_secs();
            let elapsed = now.saturating_sub(p.started_at_secs);
            if alive {
                println!(
                    "quality phase : running — pid {} ({} elapsed)",
                    p.pid,
                    quality::fmt_duration_secs(elapsed)
                );
            } else {
                println!(
                    "quality phase : stale — pid {} not running and no completion recorded",
                    p.pid
                );
                println!(
                    "              : tail {} or re-run `ingest --background-quality`",
                    p.log_path
                );
            }
            println!("              : log → {}", p.log_path);
        }
        Phase::Complete { p } => {
            let took = p
                .completed_at_secs
                .unwrap_or(p.started_at_secs)
                .saturating_sub(p.started_at_secs);
            let now = quality::now_secs();
            let ago = now.saturating_sub(p.completed_at_secs.unwrap_or(now));
            println!(
                "quality phase : complete — took {}, finished {} ago",
                quality::fmt_duration_secs(took),
                quality::fmt_duration_secs(ago)
            );
        }
    }
}

/// Resolve the KB spec for a source root via config TOML, explicit `--kb`,
/// or automatic linked Git worktree fallback (`--git-common-dir` -> main repo KB).
fn lookup_kb_spec(
    canonical_source: &std::path::Path,
    kb_override: Option<&std::path::Path>,
) -> Result<KbSpec> {
    if let Some(kb_dir) = kb_override {
        return Ok(KbSpec {
            mode: KbMode::Hybrid,
            kb_dir: kb_dir.to_path_buf(),
        });
    }
    let cfg = Config::load_or_default()?;
    if let Some(spec) = cfg.lookup_for_source(canonical_source) {
        return Ok(spec);
    }
    if let Some(main_root) = kb::resolve_git_common_repo_root(canonical_source) {
        if main_root != canonical_source {
            if let Some(spec) = cfg.lookup_for_source(&main_root) {
                return Ok(spec);
            }
            let colocated = main_root.join(".helios-kb");
            if colocated.exists() {
                return Ok(KbSpec {
                    mode: KbMode::CoLocated,
                    kb_dir: colocated,
                });
            }
        }
    }
    bail!(
        "no KB configured for source `{}`. Run `heliosdb-codekb-mcp init --source {} --mode <co-located|global|hybrid>` first.",
        canonical_source.display(),
        canonical_source.display(),
    );
}

fn run_and_print_ingest(opts: &IngestOptions, explicit_kb: bool) -> Result<()> {
    let kb_dir = &opts.kb_dir;

    // Detect "are we the detached background-quality child?" — the
    // parent sets `HELIOS_QUALITY_PROGRESS_FILE` on the child's env
    // when it spawns it.  The child runs the embedding pass inline
    // and finalises the progress file at the end.
    let is_quality_child = std::env::var(quality::PROGRESS_ENV).is_ok();

    // Choose the inline ingest options. Three cases:
    //   * Quality child  → with_embeddings=true, force_reparse=true.
    //   * Parent w/ bg-quality → with_embeddings=false (defer to
    //     child); user-specified force_reparse honoured.
    //   * Plain run → use the user's flags as-is.
    let inline_opts = if is_quality_child {
        IngestOptions {
            with_embeddings: true,
            force_reparse: true,
            background_quality: false,
            ..opts.clone()
        }
    } else if opts.background_quality {
        IngestOptions {
            with_embeddings: false,
            background_quality: false,
            ..opts.clone()
        }
    } else {
        IngestOptions {
            background_quality: false,
            ..opts.clone()
        }
    };

    let db = open_kb_for_ingest(kb_dir, opts.durable_writes)?;
    let summary = run_ingest(&db, inline_opts.clone())?;

    eprintln!("ingest summary");
    eprintln!("  source        : {}", opts.source_root.display());
    eprintln!("  kb            : {}", kb_dir.display());
    if !summary.branch.is_empty() && summary.branch != "main" {
        eprintln!("  branch        : {}", summary.branch);
    }
    eprintln!(
        "  wal sync      : {}",
        if opts.durable_writes {
            "Sync (durable)"
        } else {
            "Async (fast)"
        }
    );
    eprintln!("  files seen    : {}", summary.files_seen);
    eprintln!(
        "  upserted      : {} code, {} text, {} markdown, {} binary-doc",
        summary.code_upserts, summary.doc_upserts, summary.md_doc_upserts, summary.binary_upserts
    );
    eprintln!(
        "  skipped       : {} (data_blobs={})  read errors: {}",
        summary.skipped, summary.skipped_data_blobs, summary.read_errors
    );
    eprintln!("  elapsed       : {} ms", summary.elapsed_ms);
    if !summary.read_error_samples.is_empty() {
        eprintln!(
            "  read error samples ({} of {}):",
            summary.read_error_samples.len(),
            summary.read_errors
        );
        for s in &summary.read_error_samples {
            eprintln!("    {s}");
        }
    }
    if let Some(c) = summary.code {
        eprintln!(
            "  code_index    : files_seen={} parsed={} unchanged={} skipped={} removed={} symbols={} refs={}",
            c.files_seen,
            c.files_parsed,
            c.files_unchanged,
            c.files_skipped,
            c.files_removed,
            c.symbols_written,
            c.refs_written
        );
        // Engine v3.21.0+ per-phase timings + parallelism telemetry.
        // Lets operators see speedup directly instead of stopwatching.
        eprintln!(
            "  code_index ms : parse={} write={} workers={} chunks={}",
            c.parse_elapsed_ms, c.write_elapsed_ms, c.parse_workers, c.chunks_processed
        );
    }
    #[cfg(feature = "wrappers-semantic")]
    if let Some(si) = summary.semantic_index {
        eprintln!(
            "  vec_index     : vectors={} dim={} pq={} ram_bytes={}",
            si.vectors, si.dimension, si.pq_active, si.ram_vector_bytes
        );
    }
    if let Some(d) = summary.docs {
        eprintln!(
            "  graph_rag row : nodes={} edges={} rows_seen={} rows_skipped={}",
            d.nodes_added, d.edges_added, d.rows_seen, d.rows_skipped
        );
    }
    if let Some(d) = summary.docs_md {
        eprintln!(
            "  graph_rag md  : nodes={} edges={} rows_seen={} rows_skipped={}  (breadcrumb DocSection + PART_OF)",
            d.nodes_added, d.edges_added, d.rows_seen, d.rows_skipped
        );
    }
    if summary.artifacts_linked > 0
        || summary.doc_links_added > 0
        || summary.doc_vectors_indexed > 0
    {
        eprintln!(
            "  artifacts/docs: artifact_nodes={} doc_links={} doc_vectors={}",
            summary.artifacts_linked, summary.doc_links_added, summary.doc_vectors_indexed
        );
    }
    if let Some(l) = summary.links {
        eprintln!(
            "  linker        : nodes_scanned={} mentions_added={} candidates={}",
            l.nodes_scanned, l.mentions_added, l.candidates_seen
        );
    }
    if let Some(d) = summary.distill {
        eprintln!(
            "  distill       : symbols_written={} unchanged={} files={} pagerank_iters={} converged={}",
            d.symbols_written,
            d.symbols_unchanged,
            d.files_written,
            d.pagerank_iters,
            d.pagerank_converged
        );
    }
    if summary.files_pruned > 0 {
        eprintln!("  pruned        : {} removed files", summary.files_pruned);
    }

    // Release the embedded DB before either finalising progress or
    // forking a child — the engine doesn't yet support concurrent
    // multi-process writes (FR #9 in ROADMAP, deferred).
    drop(db);

    if is_quality_child {
        // We are the background child; mark the progress file complete.
        let progress_path = quality::progress_path(kb_dir);
        quality::finalize(&progress_path)
            .with_context(|| format!("finalise {}", progress_path.display()))?;
    } else if opts.background_quality {
        spawn_quality_child(opts, kb_dir, explicit_kb)?;
    }

    Ok(())
}

/// Fork a detached `heliosdb-codekb-mcp ingest --with-embeddings
/// --force` child. Parent returns immediately. Child writes progress
/// to `<kb_dir>/quality-progress.json` and stderr to
/// `<kb_dir>/quality.log`; `setsid(2)` puts it in its own session
/// so the user closing the launching TTY doesn't SIGHUP it.
fn spawn_quality_child(
    opts: &IngestOptions,
    kb_dir: &std::path::Path,
    explicit_kb: bool,
) -> Result<()> {
    let source_root = &opts.source_root;
    let progress_path = quality::progress_path(kb_dir);
    let log_path = quality::log_path(kb_dir);

    // Truncate previous log (one fresh log per quality run).
    let log_file = std::fs::File::create(&log_path)
        .with_context(|| format!("create {}", log_path.display()))?;
    let stderr_file = log_file.try_clone()?;

    let exe = std::env::current_exe().context("locate current_exe")?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("ingest")
        .arg("--source")
        .arg(source_root)
        .arg("--with-embeddings")
        .arg("--force")
        .arg("--embed-model")
        .arg(opts.embed_model.as_str())
        .arg("--max-data-file-bytes")
        .arg(opts.max_data_file_bytes.to_string())
        .arg("--vector-compression")
        .arg(opts.vector_compression.as_str());
    if explicit_kb {
        cmd.arg("--kb").arg(kb_dir);
    }
    if let Some(ref b) = opts.branch {
        cmd.arg("--branch").arg(b);
    }
    if let Some(ref fb) = opts.from_branch {
        cmd.arg("--from-branch").arg(fb);
    }
    if opts.include_data_files {
        cmd.arg("--include-data-files");
    }
    if opts.durable_writes {
        cmd.arg("--durable-writes");
    }
    if opts.skip_cross_file_resolve {
        cmd.arg("--skip-cross-file-resolve");
    }
    if opts.skip_code_refs {
        cmd.arg("--skip-code-refs");
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(log_file)
        .stderr(stderr_file)
        .env(quality::PROGRESS_ENV, &progress_path);

    // setsid(2) — child becomes its own session leader, detached
    // from the parent's controlling TTY. Without this the child
    // dies on SIGHUP when the user closes the launching shell.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let child = cmd.spawn().context("spawn quality child")?;
    let pid = child.id();

    // Initial progress JSON — parent owns it; child finalises.
    let progress = QualityProgress {
        pid,
        started_at_secs: quality::now_secs(),
        completed_at_secs: None,
        log_path: log_path.to_string_lossy().into_owned(),
        source_root: source_root.to_string_lossy().into_owned(),
    };
    quality::write(&progress_path, &progress)
        .with_context(|| format!("write {}", progress_path.display()))?;

    eprintln!();
    eprintln!("background quality phase started:");
    eprintln!("  pid       : {pid}");
    eprintln!("  log       : {}", log_path.display());
    eprintln!("  progress  : {}", progress_path.display());
    eprintln!();
    eprintln!("Track via:");
    eprintln!(
        "  heliosdb-codekb-mcp status --source {}",
        source_root.display()
    );
    eprintln!();
    eprintln!("MCP queries can already use the index (BM25 + hop-distance);");
    eprintln!("paraphrase quality lifts once the embedding pass finishes.");

    // Don't wait. Detach by dropping the Child handle.
    drop(child);
    Ok(())
}

fn ensure_gitignore_entry(repo_root: &std::path::Path, entry: &str) -> Result<()> {
    let path = repo_root.join(".gitignore");
    let body = std::fs::read_to_string(&path).unwrap_or_default();
    if body
        .lines()
        .any(|l| l.trim() == entry.trim_end_matches('/') || l.trim() == entry)
    {
        return Ok(());
    }
    let mut new = body;
    if !new.is_empty() && !new.ends_with('\n') {
        new.push('\n');
    }
    new.push_str(entry);
    new.push('\n');
    std::fs::write(&path, new).with_context(|| format!("failed to update {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};
    use heliosdb_nano::mcp::rpc::RpcRequest;

    #[test]
    fn resolve_mega_tool_defaults_to_false() {
        let cfg = Config::default();
        assert!(!resolve_mega_tool(None, None, &cfg));
        assert!(resolve_mega_tool(Some(true), None, &cfg));
        assert!(!resolve_mega_tool(Some(false), None, &cfg));
    }

    #[test]
    fn protocol_version_negotiation_supports_2026_07_28_and_prior() {
        assert_eq!(
            negotiate_protocol_version(&serde_json::json!({})),
            "2026-07-28"
        );
        assert_eq!(
            negotiate_protocol_version(&serde_json::json!({"protocolVersion": "2026-07-28"})),
            "2026-07-28"
        );
        assert_eq!(
            negotiate_protocol_version(&serde_json::json!({"protocolVersion": "2025-11-25"})),
            "2025-11-25"
        );
        assert_eq!(
            negotiate_protocol_version(&serde_json::json!({"protocolVersion": "2025-06-18"})),
            "2025-06-18"
        );
        assert_eq!(
            negotiate_protocol_version(&serde_json::json!({"protocolVersion": "2025-03-26"})),
            "2025-03-26"
        );
        assert_eq!(
            negotiate_protocol_version(&serde_json::json!({"protocolVersion": "2099-01-01"})),
            "2026-07-28"
        );
    }

    #[test]
    fn header_validation_rejects_mismatches_and_accepts_consistent_headers() {
        let req = RpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(1)),
            method: "tools/call".to_string(),
            params: serde_json::json!({
                "name": "get_kb_status",
                "arguments": {},
                "_meta": { "protocolVersion": "2026-07-28" }
            }),
        };

        let mut ok_headers = HeaderMap::new();
        ok_headers.insert(
            "MCP-Protocol-Version",
            HeaderValue::from_static("2026-07-28"),
        );
        ok_headers.insert("Mcp-Method", HeaderValue::from_static("tools/call"));
        ok_headers.insert("Mcp-Name", HeaderValue::from_static("get_kb_status"));
        assert!(validate_mcp_http_headers(&ok_headers, &req).is_ok());

        let mut bad_method = ok_headers.clone();
        bad_method.insert("Mcp-Method", HeaderValue::from_static("tools/list"));
        assert!(validate_mcp_http_headers(&bad_method, &req).is_err());

        let mut bad_name = ok_headers.clone();
        bad_name.insert("Mcp-Name", HeaderValue::from_static("diff_ast"));
        assert!(validate_mcp_http_headers(&bad_name, &req).is_err());

        let mut bad_proto = ok_headers.clone();
        bad_proto.insert(
            "MCP-Protocol-Version",
            HeaderValue::from_static("2025-11-25"),
        );
        assert!(validate_mcp_http_headers(&bad_proto, &req).is_err());
    }

    #[test]
    fn server_discover_and_tools_call_emit_mcp_2026_metadata() {
        let td = tempfile::tempdir().unwrap();
        let db = EmbeddedDatabase::new(td.path()).unwrap();
        let cfg = GatewayCfg {
            profile: mcp_trim::Profile::Discrete,
            strip_desc: mcp_trim::StripDescMode::None,
            max_tool_result_bytes: 0,
            mega_tool: false,
            inject_plugin_tools: true,
            runtime_ctx: None,
        };

        let disc_req = RpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(10)),
            method: "server/discover".to_string(),
            params: serde_json::json!({ "_meta": { "traceId": "abc-123" } }),
        };
        let disc_raw = dispatch_rpc_with_gateway(&db, disc_req, &cfg);
        let disc: serde_json::Value = serde_json::from_str(&disc_raw).unwrap();
        assert_eq!(disc["result"]["protocolVersion"], "2026-07-28");
        assert_eq!(disc["result"]["resultType"], "complete");
        assert_eq!(disc["result"]["ttlMs"], DISCOVERY_TTL_MS);
        assert_eq!(disc["result"]["cacheScope"], "server");
        assert_eq!(disc["result"]["toolCount"], 16);
        assert_eq!(disc["result"]["_meta"]["traceId"], "abc-123");

        let call_req = RpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(serde_json::json!(11)),
            method: "tools/call".to_string(),
            params: serde_json::json!({
                "name": "get_kb_status",
                "arguments": {},
                "_meta": { "traceId": "call-1" }
            }),
        };
        let call_raw = dispatch_rpc_with_gateway(&db, call_req, &cfg);
        let call: serde_json::Value = serde_json::from_str(&call_raw).unwrap();
        assert_eq!(call["result"]["resultType"], "complete");
        assert_eq!(call["result"]["ttlMs"], READ_TTL_MS);
        assert_eq!(call["result"]["cacheScope"], "workspace");
        assert_eq!(call["result"]["_meta"]["traceId"], "call-1");
    }
}
