//! First-class discrete `verb_noun` `snake_case` MCP tools (Glama Grade A surface).
//!
//! Each tool exposes:
//! - Strict JSON Schema 2020-12 `inputSchema` (`additionalProperties: false`)
//!   and `outputSchema`
//! - Clear "When to use / When not to use" guidance in `description`
//! - MCP `annotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`)
//! - Routing directly to existing internal handlers or `heliosdb-nano` APIs.

use std::path::{Component, Path, PathBuf};

use heliosdb_nano::code_graph::{self, AsOfRef, CallDirection, DefinitionHint};
use heliosdb_nano::graph_rag::{self, Direction, GraphRagOptions, GraphRagScoring};
use heliosdb_nano::mcp::result_cache;
use heliosdb_nano::EmbeddedDatabase;
use ignore::WalkBuilder;
use serde_json::{json, Value as JsonValue};

use crate::embedder::EmbedModelPreset;
use crate::ingest::{self, IngestOptions, VectorCompression};
use crate::kb::{self, KbMode};
use crate::wrappers;

pub const JSON_SCHEMA_2020_12: &str = "https://json-schema.org/draft/2020-12/schema";
pub const NANO_FALLBACK_VERSION: &str = "5.3.1";

#[derive(Debug, Clone)]
pub struct RuntimeContext {
    pub source_root: PathBuf,
    pub kb_dir: PathBuf,
    pub mode: KbMode,
}

impl RuntimeContext {
    pub fn new(source_root: PathBuf, kb_dir: PathBuf, mode: KbMode) -> Self {
        let canonical_root = std::fs::canonicalize(&source_root).unwrap_or(source_root);
        Self {
            source_root: canonical_root,
            kb_dir,
            mode,
        }
    }
}

pub const CODEKB_ONLY_TOOL_NAMES: &[&str] = &[
    "search_code_hybrid",
    "search_graph_context",
    "lookup_file_or_doc",
    "get_symbol_definition",
    "find_symbol_references",
    "get_call_hierarchy",
    "diff_ast",
    "index_repository",
    "refresh_git_changes",
    "get_kb_status",
];

pub const CONTEXT_TOOL_NAMES: &[&str] = &[
    "run_sandbox",
    "batch_execute",
    "index_content",
    "search_context",
    "resume_session",
    "get_context_stats",
];

pub const DISCRETE_TOOL_NAMES: &[&str] = &[
    "search_code_hybrid",
    "search_graph_context",
    "lookup_file_or_doc",
    "get_symbol_definition",
    "find_symbol_references",
    "get_call_hierarchy",
    "diff_ast",
    "index_repository",
    "refresh_git_changes",
    "get_kb_status",
    "run_sandbox",
    "batch_execute",
    "index_content",
    "search_context",
    "resume_session",
    "get_context_stats",
];

pub fn is_codekb_only_tool(name: &str) -> bool {
    CODEKB_ONLY_TOOL_NAMES.contains(&name)
}

pub fn is_context_tool(name: &str) -> bool {
    CONTEXT_TOOL_NAMES.contains(&name)
}

pub fn is_discrete_tool(name: &str) -> bool {
    DISCRETE_TOOL_NAMES.contains(&name)
}

pub fn is_read_only_tool(name: &str) -> bool {
    !matches!(
        name,
        "index_repository"
            | "refresh_git_changes"
            | "run_sandbox"
            | "batch_execute"
            | "index_content"
    )
}

pub fn is_cacheable_tool(name: &str) -> bool {
    is_read_only_tool(name) && !is_context_tool(name)
}

pub struct DiscreteToolDesc {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
    pub input_schema: fn() -> JsonValue,
    pub output_schema: fn() -> JsonValue,
    pub allowed_keys: &'static [&'static str],
    pub handler:
        fn(&EmbeddedDatabase, Option<&RuntimeContext>, &JsonValue) -> Result<JsonValue, String>,
}

pub const DISCRETE_TOOLS: &[DiscreteToolDesc] = &[
    DiscreteToolDesc {
        name: "search_code_hybrid",
        title: "Hybrid code search",
        description: "Search indexed symbols using BM25 + PQ-HNSW semantic similarity with optional language, kind, and path filters. When to use: discovering code by concept or keyword. When not to use: looking up a known file path (call lookup_file_or_doc) or tracing dependency edges (call search_graph_context).",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_search_code_hybrid_in,
        output_schema: schema_search_code_hybrid_out,
        allowed_keys: &["query", "limit", "lang", "kind", "path_glob", "branch"],
        handler: handle_search_code_hybrid,
    },
    DiscreteToolDesc {
        name: "search_graph_context",
        title: "GraphRAG context search",
        description: "Retrieve a dependency and documentation subgraph around seed text via multi-hop graph traversal. When to use: architecture overview or cross-modal code-to-doc context. When not to use: exact symbol definition (call get_symbol_definition) or direct file reads (call lookup_file_or_doc).",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_search_graph_context_in,
        output_schema: schema_search_graph_context_out,
        allowed_keys: &[
            "seed_text",
            "seed_kinds",
            "hops",
            "edge_kinds",
            "direction",
            "limit",
            "scoring",
            "max_chunks_per_doc",
            "branch",
        ],
        handler: handle_search_graph_context,
    },
    DiscreteToolDesc {
        name: "lookup_file_or_doc",
        title: "Lookup file or documentation",
        description: "Fetch an exact file/line slice, YAML frontmatter doc_meta (content_mode=\"frontmatter\"), line_range slice, doc outline, or Markdown/PDF section from the KB. When to use: reading a known path, frontmatter metadata, line range, or doc section. When not to use: semantic symbol discovery (call search_code_hybrid) or symbol call graphs (call get_call_hierarchy).",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_lookup_file_or_doc_in,
        output_schema: schema_lookup_file_or_doc_out,
        allowed_keys: &[
            "path",
            "query",
            "kind",
            "section_id",
            "line_range",
            "content_mode",
            "include_content",
            "max_matches",
            "budget_tokens",
            "branch",
        ],
        handler: handle_lookup_file_or_doc,
    },
    DiscreteToolDesc {
        name: "get_symbol_definition",
        title: "Get symbol definition",
        description: "Locate where a symbol is defined using AST/LSP index lookup with optional file and kind hints. When to use: jumping to a function, struct, or class definition. When not to use: finding all callers/usages (call find_symbol_references) or fuzzy concept search (call search_code_hybrid).",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_get_symbol_definition_in,
        output_schema: schema_get_symbol_definition_out,
        allowed_keys: &["name", "hint_file", "hint_kind", "branch"],
        handler: handle_get_symbol_definition,
    },
    DiscreteToolDesc {
        name: "find_symbol_references",
        title: "Find symbol references",
        description: "List workspace call and use sites for a symbol by symbol_id or symbol name. When to use: impact analysis before editing a symbol. When not to use: locating the symbol definition itself (call get_symbol_definition) or multi-hop call trees (call get_call_hierarchy).",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_find_symbol_references_in,
        output_schema: schema_find_symbol_references_out,
        allowed_keys: &["symbol_id", "name", "hint_file", "branch"],
        handler: handle_find_symbol_references,
    },
    DiscreteToolDesc {
        name: "get_call_hierarchy",
        title: "Get call hierarchy",
        description: "Traverse incoming callers or outgoing callees for a symbol up to a bounded depth. When to use: understanding execution flow or blast radius around a function. When not to use: flat reference lists (call find_symbol_references) or doc relationships (call search_graph_context).",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_get_call_hierarchy_in,
        output_schema: schema_get_call_hierarchy_out,
        allowed_keys: &["symbol_id", "name", "hint_file", "direction", "depth", "branch"],
        handler: handle_get_call_hierarchy,
    },
    DiscreteToolDesc {
        name: "diff_ast",
        title: "Structural AST diff",
        description: "Compute added, removed, and moved AST symbols for a file or across the repository between commits or branches. When to use: reviewing structural symbol changes across revisions. When not to use: refreshing modified files in the KB (call refresh_git_changes).",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_diff_ast_in,
        output_schema: schema_diff_ast_out,
        allowed_keys: &[
            "path",
            "paths",
            "at_a",
            "at_b",
            "commit_a",
            "commit_b",
            "branch_a",
            "branch_b",
            "branch",
        ],
        handler: handle_diff_ast,
    },
    DiscreteToolDesc {
        name: "index_repository",
        title: "Index repository",
        description: "Index or re-index a workspace directory into the KB with strict path-boundary validation. When to use: initial indexing or full subdirectory re-index after bulk changes. When not to use: incremental git-diff updates (call refresh_git_changes) or reading stats (call get_kb_status).",
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_index_repository_in,
        output_schema: schema_index_repository_out,
        allowed_keys: &[
            "path",
            "force_reparse",
            "with_embeddings",
            "include_binary_docs",
            "branch",
        ],
        handler: handle_index_repository,
    },
    DiscreteToolDesc {
        name: "refresh_git_changes",
        title: "Refresh git changes",
        description: "Incrementally re-index only git-modified, staged, or branch-diffed files within the workspace boundary. When to use: syncing the KB after local edits or branch switches. When not to use: full clean re-indexing of non-git directories (call index_repository).",
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_refresh_git_changes_in,
        output_schema: schema_refresh_git_changes_out,
        allowed_keys: &[
            "git_base",
            "include_working_tree",
            "path",
            "force_reparse",
            "with_embeddings",
            "branch",
        ],
        handler: handle_refresh_git_changes,
    },
    DiscreteToolDesc {
        name: "get_kb_status",
        title: "Get KB status",
        description: "Return KB health, indexed file/symbol/doc counts, active branches, embedded HeliosDB-Nano version, and cache stats. When to use: verifying index readiness or diagnosing empty search results. When not to use: searching code or docs (call search_code_hybrid or lookup_file_or_doc).",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_get_kb_status_in,
        output_schema: schema_get_kb_status_out,
        allowed_keys: &["branch", "include_branches"],
        handler: handle_get_kb_status,
    },
    DiscreteToolDesc {
        name: "run_sandbox",
        title: "Run sandboxed script",
        description: "Execute shell, python, javascript, or typescript code in the workspace directory with credential stripping and auto-indexing of large outputs. When to use: analyzing logs, CSVs, JSON payloads, or noisy command outputs so only printed summaries enter context. When not to use: small file reads (call lookup_file_or_doc) or indexed symbol queries (call search_code_hybrid).",
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
        input_schema: schema_run_sandbox_in,
        output_schema: schema_run_sandbox_out,
        allowed_keys: &["language", "code", "file", "intent", "timeout_ms", "summary"],
        handler: handle_run_sandbox_stub,
    },
    DiscreteToolDesc {
        name: "batch_execute",
        title: "Batch shell commands",
        description: "Run multiple shell commands sequentially under one deadline, index combined output losslessly, and answer follow-up queries with deduplication. When to use: gathering diagnostic outputs across several commands in one round-trip. When not to use: running a single script (call run_sandbox) or querying indexed symbols (call search_code_hybrid).",
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
        input_schema: schema_batch_execute_in,
        output_schema: schema_batch_execute_out,
        allowed_keys: &["commands", "queries", "timeout_ms"],
        handler: handle_batch_execute_stub,
    },
    DiscreteToolDesc {
        name: "index_content",
        title: "Index content into context store",
        description: "Chunk and store a workspace file, inline text, or public HTTP/HTTPS URL into the per-project context store under a short handle. When to use: caching large logs, API docs, or web pages for repeated search_context lookups. When not to use: indexing source code into the CodeKB graph (call index_repository or refresh_git_changes).",
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: true,
        input_schema: schema_index_content_in,
        output_schema: schema_index_content_out,
        allowed_keys: &["path", "content", "url", "source"],
        handler: handle_index_content_stub,
    },
    DiscreteToolDesc {
        name: "search_context",
        title: "Search context store",
        description: "Query indexed sandbox outputs, stored documents, JSON arrays, or session timeline inside the per-project context store. When to use: retrieving omitted lines or follow-up excerpts from run_sandbox, batch_execute, index_content, or hook replacements. When not to use: searching AST symbols or repo docs (call search_code_hybrid or lookup_file_or_doc).",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_search_context_in,
        output_schema: schema_search_context_out,
        allowed_keys: &["queries", "scope", "source", "offset", "sort", "after"],
        handler: handle_search_context_stub,
    },
    DiscreteToolDesc {
        name: "resume_session",
        title: "Resume session state",
        description: "Return the compact priority-decayed session state block or fetch one full journal event by sequence number. When to use: recovering context after compaction or inspecting an omitted event referenced by seq. When not to use: keyword searching across stored outputs (call search_context).",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_resume_session_in,
        output_schema: schema_resume_session_out,
        allowed_keys: &["session_id", "seq"],
        handler: handle_resume_session_stub,
    },
    DiscreteToolDesc {
        name: "get_context_stats",
        title: "Get context savings stats",
        description: "Report session and project byte/token savings, hook replacement counts, stored source counts, and spool status from the context store. When to use: auditing context-window efficiency or diagnosing hook activity. When not to use: checking CodeKB AST/graph counts (call get_kb_status).",
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
        input_schema: schema_get_context_stats_in,
        output_schema: schema_get_context_stats_out,
        allowed_keys: &["session_id"],
        handler: handle_get_context_stats_stub,
    },
];

pub fn discrete_tools_descriptors() -> Vec<JsonValue> {
    discrete_tools_descriptors_for_profile(false)
}

pub fn discrete_tools_descriptors_for_profile(codekb_only: bool) -> Vec<JsonValue> {
    DISCRETE_TOOLS
        .iter()
        .filter(|t| !codekb_only || is_codekb_only_tool(t.name))
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": (t.input_schema)(),
                "outputSchema": (t.output_schema)(),
                "annotations": {
                    "title": t.title,
                    "readOnlyHint": t.read_only,
                    "destructiveHint": t.destructive,
                    "idempotentHint": t.idempotent,
                    "openWorldHint": t.open_world,
                }
            })
        })
        .collect()
}

pub fn wrap_discrete_call_result(inner: JsonValue) -> JsonValue {
    let text = serde_json::to_string(&inner).unwrap_or_else(|_| "{}".to_string());
    if inner.is_object() {
        json!({
            "content": [{ "type": "text", "text": text }],
            "structuredContent": inner,
            "isError": false,
        })
    } else {
        json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false,
        })
    }
}

pub fn dispatch_discrete(
    db: &EmbeddedDatabase,
    ctx: Option<&RuntimeContext>,
    name: &str,
    args: &JsonValue,
) -> Option<Result<JsonValue, String>> {
    dispatch_discrete_with_session(db, ctx, name, args, None)
}

pub fn dispatch_discrete_with_session(
    db: &EmbeddedDatabase,
    ctx: Option<&RuntimeContext>,
    name: &str,
    args: &JsonValue,
    session_hint: Option<&str>,
) -> Option<Result<JsonValue, String>> {
    let tool = DISCRETE_TOOLS.iter().find(|t| t.name == name)?;
    if let Err(e) = validate_args_object(args, tool.allowed_keys) {
        return Some(Err(e));
    }

    if is_context_tool(name) {
        return Some(dispatch_context_tool(ctx, name, args, session_hint));
    }

    let branch_arg = args
        .get("branch")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let run = || {
        kb::with_branch_scope_str(db, branch_arg, || (tool.handler)(db, ctx, args)).map(|mut v| {
            if let Some(b) = branch_arg {
                let sanitized = kb::sanitize_branch_name(b).unwrap_or_else(|_| b.to_string());
                if sanitized != "main" {
                    if let Some(obj) = v.as_object_mut() {
                        obj.entry("branch".to_string())
                            .or_insert(JsonValue::String(sanitized));
                    }
                }
            }
            v
        })
    };

    if is_cacheable_tool(name) {
        Some(wrappers::cached_or_run(name, args, run))
    } else {
        let res = run();
        if res.is_ok() {
            wrappers::clear_cache();
        }
        Some(res)
    }
}

fn validate_args_object(args: &JsonValue, allowed_keys: &[&str]) -> Result<(), String> {
    if args.is_null() {
        return Ok(());
    }
    let Some(obj) = args.as_object() else {
        return Err("arguments must be a JSON object".to_string());
    };
    for key in obj.keys() {
        if !allowed_keys.contains(&key.as_str()) {
            return Err(format!(
                "unknown argument `{key}` (additionalProperties: false)"
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Path-boundary validation (strict canonicalized workspace confinement)
// ---------------------------------------------------------------------------

/// Validate that `raw` (relative to `root` or absolute) resolves strictly
/// inside the canonicalized `root` directory, rejecting `..` escapes and
/// symlinks pointing outside `root`.
///
/// When `must_exist` is false (e.g., deleted files in git diff), the deepest
/// existing ancestor directory is canonicalized and verified to stay inside
/// `canonical_root`, and remaining relative components must contain no `..`.
pub fn validate_workspace_path(
    root: &Path,
    raw: &Path,
    must_exist: bool,
) -> Result<PathBuf, String> {
    let raw_str = raw.to_string_lossy();
    if raw_str.trim().is_empty() || raw_str.contains('\0') {
        return Err("path boundary violation: empty or invalid path".to_string());
    }
    let canonical_root = std::fs::canonicalize(root).map_err(|e| {
        format!(
            "workspace root `{}` cannot be canonicalized: {e}",
            root.display()
        )
    })?;

    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        canonical_root.join(raw)
    };

    if candidate.exists() {
        let canonical_target = std::fs::canonicalize(&candidate).map_err(|e| {
            format!(
                "path boundary violation: failed to canonicalize `{}`: {e}",
                candidate.display()
            )
        })?;
        if !canonical_target.starts_with(&canonical_root) {
            return Err(format!(
                "path boundary violation: `{}` resolves to `{}` outside workspace `{}`",
                raw.display(),
                canonical_target.display(),
                canonical_root.display()
            ));
        }
        return Ok(canonical_target);
    }

    if must_exist {
        return Err(format!(
            "path boundary violation: target `{}` does not exist under workspace `{}`",
            raw.display(),
            canonical_root.display()
        ));
    }

    let mut normalized = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(format!(
                        "path boundary violation: `{}` traverses above root",
                        raw.display()
                    ));
                }
            }
            Component::Normal(c) => normalized.push(c),
        }
    }
    if !normalized.starts_with(&canonical_root) {
        return Err(format!(
            "path boundary violation: `{}` escapes workspace `{}`",
            raw.display(),
            canonical_root.display()
        ));
    }

    let mut ancestor = normalized.as_path();
    while !ancestor.exists() {
        let Some(parent) = ancestor.parent() else {
            return Err(format!(
                "path boundary violation: `{}` has no existing ancestor inside workspace",
                raw.display()
            ));
        };
        ancestor = parent;
    }
    let canonical_ancestor = std::fs::canonicalize(ancestor).map_err(|e| {
        format!(
            "path boundary violation: failed to canonicalize ancestor `{}`: {e}",
            ancestor.display()
        )
    })?;
    if !canonical_ancestor.starts_with(&canonical_root) {
        return Err(format!(
            "path boundary violation: symlink ancestor `{}` escapes workspace `{}`",
            canonical_ancestor.display(),
            canonical_root.display()
        ));
    }

    Ok(normalized)
}

fn validate_rel_path_within_workspace(root: &Path, rel: &str) -> Result<String, String> {
    let canonical_root = std::fs::canonicalize(root).map_err(|e| {
        format!(
            "workspace root `{}` cannot be canonicalized: {e}",
            root.display()
        )
    })?;
    let validated = validate_workspace_path(&canonical_root, Path::new(rel), false)?;
    let stripped = validated
        .strip_prefix(&canonical_root)
        .map_err(|_| format!("path boundary violation: `{rel}` is outside workspace"))?;
    let s = stripped.to_string_lossy().replace('\\', "/");
    if s.is_empty() {
        return Err(
            "path boundary violation: relative path resolved to workspace root".to_string(),
        );
    }
    Ok(s)
}

// ---------------------------------------------------------------------------
// Tool Handlers
// ---------------------------------------------------------------------------

fn handle_search_code_hybrid(
    db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    args: &JsonValue,
) -> Result<JsonValue, String> {
    let query = req_nonempty_str(args, "query")?;
    let limit = opt_u64(args, "limit", 10).clamp(1, 50) as usize;
    let lang = opt_str(args, "lang");
    let kind = opt_str(args, "kind");
    let path_glob = opt_str(args, "path_glob");

    #[cfg(feature = "wrappers-semantic")]
    {
        let mut mapped = serde_json::Map::new();
        mapped.insert("query".to_string(), json!(query));
        mapped.insert("k".to_string(), json!(limit));
        if let Some(l) = lang {
            mapped.insert("where_lang".to_string(), json!(l));
        }
        if let Some(k) = kind {
            mapped.insert("where_kind".to_string(), json!(k));
        }
        if let Some(g) = path_glob {
            mapped.insert("where_path_glob".to_string(), json!(g));
        }
        let res = wrappers::dispatch_semantic_filter(db, &JsonValue::Object(mapped))?;
        let status = res
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("ok")
            .to_string();
        let mode = res
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("lexical_fallback")
            .to_string();
        let pq_active = res.get("pq_active").and_then(|v| v.as_bool());
        let matches = res
            .get("matches")
            .cloned()
            .unwrap_or_else(|| JsonValue::Array(Vec::new()));
        let count = matches.as_array().map(|a| a.len()).unwrap_or(0);
        Ok(json!({
            "status": status,
            "query": query,
            "mode": mode,
            "pq_active": pq_active,
            "count": count,
            "matches": matches,
            "filters": {
                "lang": lang,
                "kind": kind,
                "path_glob": path_glob,
            }
        }))
    }

    #[cfg(not(feature = "wrappers-semantic"))]
    {
        let _ = (lang, kind, path_glob);
        if !wrappers::table_exists_pub(db, "_hdb_graph_nodes") {
            return Ok(json!({
                "status": "not_built",
                "query": query,
                "mode": "unavailable",
                "pq_active": JsonValue::Null,
                "count": 0,
                "matches": [],
                "filters": { "lang": JsonValue::Null, "kind": JsonValue::Null, "path_glob": JsonValue::Null }
            }));
        }
        let opts = GraphRagOptions {
            seed_text: query.to_string(),
            seed_kinds: vec!["CodeSymbol".to_string()],
            hops: 0,
            edge_kinds: Vec::new(),
            direction: Direction::Both,
            limit,
            scoring: GraphRagScoring::HybridRrf,
            max_chunks_per_doc: None,
            vector_seeds: Vec::new(),
        };
        let rows = graph_rag::graph_rag_search(db, &opts)
            .map_err(|e| format!("hybrid code search failed: {e}"))?;
        let matches: Vec<JsonValue> = rows
            .into_iter()
            .map(|r| {
                json!({
                    "qualified": r.title,
                    "source_ref": r.source_ref,
                    "score": r.score,
                    "snippet": r.text,
                })
            })
            .collect();
        Ok(json!({
            "status": "ok",
            "query": query,
            "mode": "graph_rag_hybrid_rrf",
            "pq_active": JsonValue::Null,
            "count": matches.len(),
            "matches": matches,
            "filters": { "lang": JsonValue::Null, "kind": JsonValue::Null, "path_glob": JsonValue::Null }
        }))
    }
}

fn handle_search_graph_context(
    db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    args: &JsonValue,
) -> Result<JsonValue, String> {
    let seed_text = req_nonempty_str(args, "seed_text")?;
    let hops = opt_u64(args, "hops", 2).clamp(0, 6) as u32;
    let limit = opt_u64(args, "limit", 25).clamp(1, 100) as usize;
    let max_chunks_per_doc = args
        .get("max_chunks_per_doc")
        .and_then(|v| v.as_u64())
        .map(|n| n.clamp(1, 20) as usize);

    let seed_kinds = string_array_arg(args, "seed_kinds");
    let edge_kinds = string_array_arg(args, "edge_kinds");

    let dir_str = opt_str(args, "direction").unwrap_or("both");
    let direction = match dir_str.to_ascii_lowercase().as_str() {
        "out" | "outgoing" => Direction::Out,
        "in" | "incoming" => Direction::In,
        "both" => Direction::Both,
        other => {
            return Err(format!(
                "invalid direction `{other}` (expected out|in|both)"
            ))
        }
    };

    let scoring_str = opt_str(args, "scoring").unwrap_or("hybrid_rrf");
    let scoring = match scoring_str.to_ascii_lowercase().as_str() {
        "substring" => GraphRagScoring::Substring,
        "bm25" => GraphRagScoring::Bm25,
        "hybrid_rrf" | "hybrid" => GraphRagScoring::HybridRrf,
        other => {
            return Err(format!(
                "invalid scoring `{other}` (expected substring|bm25|hybrid_rrf)"
            ))
        }
    };

    if !wrappers::table_exists_pub(db, "_hdb_graph_nodes") {
        return Ok(json!({
            "seed_text": seed_text,
            "hops": hops,
            "direction": dir_str,
            "scoring": scoring_str,
            "count": 0,
            "rows": [],
        }));
    }

    let opts = GraphRagOptions {
        seed_text: seed_text.to_string(),
        seed_kinds,
        hops,
        edge_kinds,
        direction,
        limit,
        scoring,
        max_chunks_per_doc,
        vector_seeds: Vec::new(),
    };
    let rows = graph_rag::graph_rag_search(db, &opts)
        .map_err(|e| format!("graph_rag_search failed: {e}"))?;
    let rendered: Vec<JsonValue> = rows
        .into_iter()
        .map(|r| {
            json!({
                "node_id": r.node_id,
                "node_kind": r.node_kind,
                "title": r.title,
                "text": r.text,
                "source_ref": r.source_ref,
                "hop_distance": r.hop_distance,
                "extra": r.extra,
                "score": r.score,
            })
        })
        .collect();
    Ok(json!({
        "seed_text": seed_text,
        "hops": hops,
        "direction": dir_str,
        "scoring": scoring_str,
        "count": rendered.len(),
        "rows": rendered,
    }))
}

fn handle_lookup_file_or_doc(
    db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    args: &JsonValue,
) -> Result<JsonValue, String> {
    let path = opt_str(args, "path");
    let query = opt_str(args, "query");
    let section_id = args.get("section_id").and_then(|v| v.as_i64());
    let kind = opt_str(args, "kind").unwrap_or("auto");

    if path.is_none() && query.is_none() && section_id.is_none() {
        return Err(
            "lookup_file_or_doc requires at least one of `path`, `query`, or `section_id`"
                .to_string(),
        );
    }

    let mut fwd = args.as_object().cloned().unwrap_or_default();
    let content_mode = opt_str(args, "content_mode").map(|s| s.trim().to_ascii_lowercase());
    match content_mode.as_deref() {
        Some("metadata_only") => {
            fwd.insert("content_mode".to_string(), json!("none"));
            fwd.insert("include_content".to_string(), json!(false));
        }
        Some("none") | Some("frontmatter") => {
            fwd.insert("include_content".to_string(), json!(false));
        }
        Some("excerpt") | Some("full") => {
            if !fwd.contains_key("include_content") {
                fwd.insert("include_content".to_string(), json!(true));
            }
        }
        _ => {
            if !fwd.contains_key("include_content") {
                fwd.insert("include_content".to_string(), json!(true));
            }
        }
    }
    let fwd_val = JsonValue::Object(fwd);

    let result = match kind {
        "section" => {
            if section_id.is_none() {
                return Err("kind=\"section\" requires `section_id`".to_string());
            }
            wrappers::dispatch_doc_drill(db, &fwd_val)?
        }
        "outline" => {
            if query.is_none() && path.is_none() {
                return Err("kind=\"outline\" requires `query` or `path`".to_string());
            }
            let mut outline_args = serde_json::Map::new();
            outline_args.insert(
                "query".to_string(),
                json!(query.or(path).unwrap_or_default()),
            );
            if let Some(m) = args.get("max_matches") {
                outline_args.insert("max_sections".to_string(), m.clone());
            }
            wrappers::dispatch_outline_first(db, &JsonValue::Object(outline_args))?
        }
        "doc" => wrappers::dispatch_doc_lookup(db, &fwd_val)?,
        "file" => wrappers::dispatch_file_lookup(db, &fwd_val)?,
        "auto" => {
            if section_id.is_some() && path.is_none() && query.is_none() {
                wrappers::dispatch_doc_drill(db, &fwd_val)?
            } else if path.is_some_and(is_doc_extension) {
                let doc_res = wrappers::dispatch_doc_lookup(db, &fwd_val)?;
                if doc_res.get("count").and_then(|v| v.as_u64()).unwrap_or(0) > 0 {
                    doc_res
                } else {
                    wrappers::dispatch_file_lookup(db, &fwd_val)?
                }
            } else {
                let file_res = wrappers::dispatch_file_lookup(db, &fwd_val)?;
                if file_res.get("count").and_then(|v| v.as_u64()).unwrap_or(0) == 0
                    && query.is_some()
                {
                    wrappers::dispatch_doc_lookup(db, &fwd_val)?
                } else {
                    file_res
                }
            }
        }
        other => {
            return Err(format!(
                "invalid kind `{other}` (expected auto|file|doc|outline|section)"
            ))
        }
    };

    Ok(result)
}

fn is_doc_extension(path: &str) -> bool {
    let lc = path.to_ascii_lowercase();
    [
        ".md",
        ".markdown",
        ".pdf",
        ".docx",
        ".xlsx",
        ".txt",
        ".rst",
        ".tex",
        ".org",
    ]
    .iter()
    .any(|ext| lc.ends_with(ext))
}

fn handle_get_symbol_definition(
    db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    args: &JsonValue,
) -> Result<JsonValue, String> {
    let name = req_nonempty_str(args, "name")?;
    let hint = DefinitionHint {
        hint_file: opt_str(args, "hint_file").map(str::to_string),
        hint_kind: opt_str(args, "hint_kind").map(str::to_string),
    };
    if !wrappers::table_exists_pub(db, "_hdb_code_symbols") {
        return Ok(json!({
            "name": name,
            "count": 0,
            "definitions": [],
        }));
    }
    let rows = code_graph::lsp_definition(db, name, &hint)
        .map_err(|e| format!("lsp_definition failed: {e}"))?;
    let definitions: Vec<JsonValue> = rows
        .into_iter()
        .map(|r| {
            json!({
                "symbol_id": r.symbol_id,
                "path": r.path,
                "line": r.line,
                "signature": r.signature,
                "qualified": r.qualified,
                "score": r.score,
            })
        })
        .collect();
    Ok(json!({
        "name": name,
        "count": definitions.len(),
        "definitions": definitions,
    }))
}

fn resolve_symbol_id(
    db: &EmbeddedDatabase,
    args: &JsonValue,
) -> Result<(Option<i64>, Option<String>), String> {
    if let Some(sid) = args.get("symbol_id").and_then(|v| v.as_i64()) {
        return Ok((Some(sid), opt_str(args, "name").map(str::to_string)));
    }
    let Some(name) = opt_str(args, "name") else {
        return Err("requires either `symbol_id` or `name`".to_string());
    };
    if !wrappers::table_exists_pub(db, "_hdb_code_symbols") {
        return Ok((None, Some(name.to_string())));
    }
    let hint = DefinitionHint {
        hint_file: opt_str(args, "hint_file").map(str::to_string),
        hint_kind: None,
    };
    let rows = code_graph::lsp_definition(db, name, &hint)
        .map_err(|e| format!("symbol resolution failed: {e}"))?;
    Ok((rows.first().map(|r| r.symbol_id), Some(name.to_string())))
}

fn handle_find_symbol_references(
    db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    args: &JsonValue,
) -> Result<JsonValue, String> {
    let (maybe_id, name) = resolve_symbol_id(db, args)?;
    let Some(symbol_id) = maybe_id else {
        return Ok(json!({
            "symbol_id": JsonValue::Null,
            "name": name,
            "count": 0,
            "references": [],
        }));
    };
    let rows = code_graph::lsp_references(db, symbol_id)
        .map_err(|e| format!("lsp_references failed: {e}"))?;
    let references: Vec<JsonValue> = rows
        .into_iter()
        .map(|r| {
            json!({
                "file_id": r.file_id,
                "path": r.path,
                "line": r.line,
                "kind": r.kind,
                "caller_symbol_id": r.caller_symbol_id,
            })
        })
        .collect();
    Ok(json!({
        "symbol_id": symbol_id,
        "name": name,
        "count": references.len(),
        "references": references,
    }))
}

fn handle_get_call_hierarchy(
    db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    args: &JsonValue,
) -> Result<JsonValue, String> {
    let dir_str = opt_str(args, "direction").unwrap_or("outgoing");
    let direction = match dir_str.to_ascii_lowercase().as_str() {
        "incoming" | "callers" | "in" => CallDirection::Incoming,
        "outgoing" | "callees" | "out" => CallDirection::Outgoing,
        other => {
            return Err(format!(
                "invalid direction `{other}` (expected incoming|outgoing)"
            ))
        }
    };
    let depth = opt_u64(args, "depth", 3).clamp(1, 10) as u32;
    let (maybe_id, name) = resolve_symbol_id(db, args)?;
    let Some(symbol_id) = maybe_id else {
        return Ok(json!({
            "symbol_id": JsonValue::Null,
            "name": name,
            "direction": dir_str,
            "depth": depth,
            "count": 0,
            "nodes": [],
        }));
    };
    let rows = code_graph::lsp_call_hierarchy(db, symbol_id, direction, depth)
        .map_err(|e| format!("lsp_call_hierarchy failed: {e}"))?;
    let nodes: Vec<JsonValue> = rows
        .into_iter()
        .map(|r| {
            json!({
                "depth": r.depth,
                "symbol_id": r.symbol_id,
                "qualified": r.qualified,
                "path": r.path,
                "line": r.line,
            })
        })
        .collect();
    Ok(json!({
        "symbol_id": symbol_id,
        "name": name,
        "direction": dir_str,
        "depth": depth,
        "count": nodes.len(),
        "nodes": nodes,
    }))
}

fn parse_as_of_arg(val: Option<&JsonValue>) -> Result<AsOfRef, String> {
    let Some(v) = val else {
        return Ok(AsOfRef::now());
    };
    if v.is_null() {
        return Ok(AsOfRef::now());
    }
    if let Some(s) = v.as_str() {
        if s.eq_ignore_ascii_case("now") {
            return Ok(AsOfRef::now());
        }
        return Err(format!("invalid as_of string `{s}` (expected \"now\")"));
    }
    let obj = v.as_object().ok_or_else(|| {
        "as_of must be \"now\" or an object {commit|timestamp|branch|now}".to_string()
    })?;
    if obj.get("now").and_then(|x| x.as_bool()) == Some(true) {
        return Ok(AsOfRef::now());
    }
    if let Some(b) = obj.get("branch").and_then(|x| x.as_str()) {
        let s = kb::sanitize_branch_name(b).map_err(|e| e.to_string())?;
        return Ok(AsOfRef::branch(s));
    }
    if let Some(c) = obj.get("commit").and_then(|x| x.as_str()) {
        return Ok(AsOfRef::commit(c));
    }
    if let Some(t) = obj.get("timestamp").and_then(|x| x.as_str()) {
        return Ok(AsOfRef::timestamp(t));
    }
    Err("as_of object must contain one of: commit, timestamp, branch, now".to_string())
}

fn handle_diff_ast(
    db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    args: &JsonValue,
) -> Result<JsonValue, String> {
    if let Some(path) = opt_str(args, "path") {
        let at_a = if args.get("at_a").is_some() {
            parse_as_of_arg(args.get("at_a"))?
        } else if let Some(ba) = opt_str(args, "branch_a") {
            AsOfRef::branch(kb::sanitize_branch_name(ba).map_err(|e| e.to_string())?)
        } else if let Some(ca) = opt_str(args, "commit_a") {
            AsOfRef::commit(ca)
        } else {
            AsOfRef::now()
        };
        let at_b = if args.get("at_b").is_some() {
            parse_as_of_arg(args.get("at_b"))?
        } else if let Some(bb) = opt_str(args, "branch_b") {
            AsOfRef::branch(kb::sanitize_branch_name(bb).map_err(|e| e.to_string())?)
        } else if let Some(cb) = opt_str(args, "commit_b") {
            AsOfRef::commit(cb)
        } else {
            AsOfRef::now()
        };
        let rows = db
            .ast_diff(path, &at_a, &at_b)
            .map_err(|e| format!("ast_diff failed: {e}"))?;
        let changes: Vec<JsonValue> = rows
            .into_iter()
            .map(|r| {
                json!({
                    "change": r.change.as_str(),
                    "kind": r.kind,
                    "qualified": r.qualified,
                    "line_a": r.line_a,
                    "line_b": r.line_b,
                })
            })
            .collect();
        return Ok(json!({
            "mode": "file",
            "path": path,
            "count": changes.len(),
            "changes": changes,
        }));
    }

    let mut fwd = serde_json::Map::new();
    for k in ["paths", "commit_a", "commit_b", "branch_a", "branch_b"] {
        if let Some(v) = args.get(k) {
            fwd.insert(k.to_string(), v.clone());
        }
    }
    if !fwd.contains_key("commit_a") && !fwd.contains_key("branch_a") {
        fwd.insert("branch_a".to_string(), json!("main"));
        if let Some(b) = opt_str(args, "branch") {
            fwd.insert("branch_b".to_string(), json!(b));
        }
    }
    let summary = wrappers::dispatch_git_summary(db, &JsonValue::Object(fwd))?;
    Ok(json!({
        "mode": "repository",
        "ref_a": summary.get("ref_a").cloned().unwrap_or(JsonValue::Null),
        "ref_b": summary.get("ref_b").cloned().unwrap_or(JsonValue::Null),
        "scanned_paths": summary.get("scanned_paths").cloned().unwrap_or(json!(0)),
        "added": summary.get("added").cloned().unwrap_or_else(|| json!([])),
        "removed": summary.get("removed").cloned().unwrap_or_else(|| json!([])),
        "moved": summary.get("moved").cloned().unwrap_or_else(|| json!([])),
    }))
}

fn collect_subpath_rel_files(root: &Path, sub: &Path) -> Result<Vec<String>, String> {
    let canonical_root =
        std::fs::canonicalize(root).map_err(|e| format!("failed to canonicalize root: {e}"))?;
    if sub.is_file() {
        let rel = sub
            .strip_prefix(&canonical_root)
            .map_err(|_| "path boundary violation: file outside workspace".to_string())?;
        return Ok(vec![rel.to_string_lossy().replace('\\', "/")]);
    }
    let mut files = Vec::new();
    for entry in WalkBuilder::new(sub).hidden(true).build().flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Ok(canon) = std::fs::canonicalize(p) else {
            continue;
        };
        if let Ok(rel) = canon.strip_prefix(&canonical_root) {
            files.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(files)
}

fn handle_index_repository(
    db: &EmbeddedDatabase,
    ctx: Option<&RuntimeContext>,
    args: &JsonValue,
) -> Result<JsonValue, String> {
    let ctx = ctx.ok_or_else(|| "index_repository requires server runtime context".to_string())?;
    let canonical_root = std::fs::canonicalize(&ctx.source_root)
        .map_err(|e| format!("workspace root error: {e}"))?;

    let target = match opt_str(args, "path") {
        Some(raw) => validate_workspace_path(&canonical_root, Path::new(raw), true)?,
        None => canonical_root.clone(),
    };

    let only_paths = if target == canonical_root {
        None
    } else {
        Some(collect_subpath_rel_files(&canonical_root, &target)?)
    };

    let force_reparse = args
        .get("force_reparse")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let with_embeddings = args
        .get("with_embeddings")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let include_binary_docs = args
        .get("include_binary_docs")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let branch = opt_str(args, "branch").map(str::to_string);

    let opts = IngestOptions {
        source_root: canonical_root.clone(),
        kb_dir: ctx.kb_dir.clone(),
        include_binary_docs,
        force_reparse,
        durable_writes: false,
        with_embeddings,
        embed_model: EmbedModelPreset::default(),
        include_data_files: false,
        max_data_file_bytes: ingest::DEFAULT_MAX_DATA_FILE_BYTES,
        background_quality: false,
        skip_linker: false,
        skip_cross_file_resolve: false,
        skip_code_refs: false,
        skip_code_graph: false,
        only_paths,
        vector_compression: VectorCompression::Auto,
        branch,
        from_branch: None,
        reset_branch: false,
        is_hybrid_kb: ctx.mode == KbMode::Hybrid,
        llm_distill: None,
    };

    let summary = ingest::ingest(db, opts).map_err(|e| format!("ingest failed: {e}"))?;
    Ok(json!({
        "status": "ok",
        "source_root": canonical_root.display().to_string(),
        "indexed_path": target.display().to_string(),
        "branch": summary.branch,
        "files_seen": summary.files_seen,
        "code_upserts": summary.code_upserts,
        "doc_upserts": summary.doc_upserts,
        "md_doc_upserts": summary.md_doc_upserts,
        "binary_upserts": summary.binary_upserts,
        "skipped": summary.skipped,
        "files_pruned": summary.files_pruned,
        "elapsed_ms": summary.elapsed_ms,
    }))
}

fn validate_git_ref_arg(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
        || trimmed.contains("..")
    {
        return Err(format!("invalid git_base ref `{raw}`"));
    }
    Ok(trimmed)
}

fn handle_refresh_git_changes(
    db: &EmbeddedDatabase,
    ctx: Option<&RuntimeContext>,
    args: &JsonValue,
) -> Result<JsonValue, String> {
    let ctx =
        ctx.ok_or_else(|| "refresh_git_changes requires server runtime context".to_string())?;
    let canonical_root = std::fs::canonicalize(&ctx.source_root)
        .map_err(|e| format!("workspace root error: {e}"))?;

    let scope_rel = match opt_str(args, "path") {
        Some(raw) => {
            let scoped = validate_workspace_path(&canonical_root, Path::new(raw), true)?;
            if scoped == canonical_root {
                None
            } else {
                let rel = scoped
                    .strip_prefix(&canonical_root)
                    .map_err(|_| "path boundary violation".to_string())?
                    .to_string_lossy()
                    .replace('\\', "/");
                Some(rel)
            }
        }
        None => None,
    };

    let git_base = match opt_str(args, "git_base") {
        Some(r) => Some(validate_git_ref_arg(r)?),
        None => None,
    };
    let include_working_tree = args
        .get("include_working_tree")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    if git_base.is_none() && !include_working_tree {
        return Err(
            "refresh_git_changes requires `git_base` or `include_working_tree=true`".to_string(),
        );
    }

    let raw_changed =
        kb::collect_git_changed_paths(&canonical_root, git_base, include_working_tree)
            .map_err(|e| e.to_string())?;

    let mut validated_paths = Vec::with_capacity(raw_changed.len());
    for rel in raw_changed {
        let clean_rel = validate_rel_path_within_workspace(&canonical_root, &rel)?;
        if let Some(ref prefix) = scope_rel {
            let exact = clean_rel == *prefix;
            let under = clean_rel.starts_with(&format!("{prefix}/"));
            if !exact && !under {
                continue;
            }
        }
        validated_paths.push(clean_rel);
    }

    let branch = opt_str(args, "branch").map(str::to_string);
    let active_branch = branch
        .as_deref()
        .map(kb::sanitize_branch_name)
        .transpose()
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| db.current_branch());

    if validated_paths.is_empty() {
        return Ok(json!({
            "status": "clean",
            "source_root": canonical_root.display().to_string(),
            "branch": active_branch,
            "changed_paths": [],
            "files_seen": 0,
            "code_upserts": 0,
            "doc_upserts": 0,
            "md_doc_upserts": 0,
            "binary_upserts": 0,
            "files_pruned": 0,
            "elapsed_ms": 0,
        }));
    }

    let force_reparse = args
        .get("force_reparse")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let with_embeddings = args
        .get("with_embeddings")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let opts = IngestOptions {
        source_root: canonical_root.clone(),
        kb_dir: ctx.kb_dir.clone(),
        include_binary_docs: true,
        force_reparse,
        durable_writes: false,
        with_embeddings,
        embed_model: EmbedModelPreset::default(),
        include_data_files: false,
        max_data_file_bytes: ingest::DEFAULT_MAX_DATA_FILE_BYTES,
        background_quality: false,
        skip_linker: false,
        skip_cross_file_resolve: false,
        skip_code_refs: false,
        skip_code_graph: false,
        only_paths: Some(validated_paths.clone()),
        vector_compression: VectorCompression::Auto,
        branch,
        from_branch: None,
        reset_branch: false,
        is_hybrid_kb: ctx.mode == KbMode::Hybrid,
        llm_distill: None,
    };

    let summary =
        ingest::ingest(db, opts).map_err(|e| format!("incremental ingest failed: {e}"))?;
    Ok(json!({
        "status": "ok",
        "source_root": canonical_root.display().to_string(),
        "branch": summary.branch,
        "changed_paths": validated_paths,
        "files_seen": summary.files_seen,
        "code_upserts": summary.code_upserts,
        "doc_upserts": summary.doc_upserts,
        "md_doc_upserts": summary.md_doc_upserts,
        "binary_upserts": summary.binary_upserts,
        "files_pruned": summary.files_pruned,
        "elapsed_ms": summary.elapsed_ms,
    }))
}

pub fn embedded_nano_version() -> &'static str {
    static NANO_VER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NANO_VER.get_or_init(|| {
        let req = heliosdb_nano::mcp::rpc::RpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(0)),
            method: "initialize".to_string(),
            params: json!({}),
        };
        let resp = heliosdb_nano::mcp::rpc::handle_rpc(req);
        resp.result
            .as_ref()
            .and_then(|r| r.get("serverInfo"))
            .and_then(|s| s.get("version"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(NANO_FALLBACK_VERSION)
            .to_string()
    })
}

fn count_table_rows(db: &EmbeddedDatabase, table: &str) -> i64 {
    if !wrappers::table_exists_pub(db, table) {
        return 0;
    }
    let sql = format!("SELECT COUNT(*) FROM {table}");
    let Ok(rows) = db.query(&sql, &[]) else {
        return 0;
    };
    rows.first()
        .and_then(|r| wrappers::tuple_int_pub(r, 0))
        .unwrap_or(0)
}

fn handle_get_kb_status(
    db: &EmbeddedDatabase,
    ctx: Option<&RuntimeContext>,
    args: &JsonValue,
) -> Result<JsonValue, String> {
    let include_branches = args
        .get("include_branches")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let branches = if include_branches {
        kb::list_branch_names(db)
    } else {
        vec![db.current_branch()]
    };

    let src_files = count_table_rows(db, "src");
    let text_docs = count_table_rows(db, "docs");
    let md_docs = count_table_rows(db, "docs_md");
    let code_files = count_table_rows(db, "_hdb_code_files");
    let code_symbols = count_table_rows(db, "_hdb_code_symbols");
    let symbol_cards = count_table_rows(db, "_hdb_plugin_symbol_cards");
    let graph_nodes = count_table_rows(db, "_hdb_graph_nodes");
    let graph_edges = count_table_rows(db, "_hdb_graph_edges");

    let engine_cache = result_cache::stats();
    let engine_total = engine_cache.hits + engine_cache.misses;
    let engine_hit_rate = if engine_total == 0 {
        0.0
    } else {
        engine_cache.hits as f64 / engine_total as f64
    };

    let ready = code_files > 0 || text_docs > 0 || md_docs > 0 || src_files > 0;
    Ok(json!({
        "status": if ready { "ready" } else { "empty" },
        "server_version": env!("CARGO_PKG_VERSION"),
        "nano_version": embedded_nano_version(),
        "source_root": ctx.map(|c| c.source_root.display().to_string()),
        "kb_dir": ctx.map(|c| c.kb_dir.display().to_string()),
        "mode": ctx.map(|c| c.mode.as_str()),
        "current_branch": db.current_branch(),
        "branches": branches,
        "counts": {
            "src_files": src_files,
            "text_docs": text_docs,
            "markdown_docs": md_docs,
            "code_files": code_files,
            "code_symbols": code_symbols,
            "symbol_cards": symbol_cards,
            "graph_nodes": graph_nodes,
            "graph_edges": graph_edges,
        },
        "cache": {
            "wrapper_cache": wrappers::cache_stats_json(),
            "engine_cache": {
                "size": engine_cache.size,
                "capacity": engine_cache.capacity,
                "generation": engine_cache.generation,
                "hits": engine_cache.hits,
                "misses": engine_cache.misses,
                "evictions": engine_cache.evictions,
                "stale_drops": engine_cache.stale_drops,
                "hit_rate": engine_hit_rate,
            }
        }
    }))
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

fn req_nonempty_str<'a>(args: &'a JsonValue, key: &str) -> Result<&'a str, String> {
    let val = args
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing required non-empty string `{key}`"))?;
    Ok(val)
}

fn opt_str<'a>(args: &'a JsonValue, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn opt_u64(args: &JsonValue, key: &str, default: u64) -> u64 {
    args.get(key).and_then(|v| v.as_u64()).unwrap_or(default)
}

fn string_array_arg(args: &JsonValue, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// JSON Schema 2020-12 input & output schemas
// ---------------------------------------------------------------------------

fn branch_prop() -> JsonValue {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": 63,
        "default": "main",
        "description": "CoW database branch name to query or update. Defaults to main."
    })
}

fn schema_search_code_hybrid_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "required": ["query"],
        "properties": {
            "query": { "type": "string", "minLength": 1, "description": "Natural-language, symbol, or keyword search query." },
            "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10, "description": "Maximum number of ranked symbol matches to return." },
            "lang": { "type": "string", "minLength": 1, "description": "Optional language filter (e.g. rust, python, typescript)." },
            "kind": { "type": "string", "minLength": 1, "description": "Optional symbol kind filter (e.g. function, struct, class, method)." },
            "path_glob": { "type": "string", "minLength": 1, "description": "Optional repository-relative path glob filter (e.g. src/**/*.rs)." },
            "branch": branch_prop()
        }
    })
}

fn schema_search_code_hybrid_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["status", "query", "mode", "count", "matches"],
        "properties": {
            "status": { "type": "string", "enum": ["ok", "not_built"] },
            "query": { "type": "string" },
            "mode": { "type": "string" },
            "pq_active": { "type": ["boolean", "null"] },
            "count": { "type": "integer", "minimum": 0 },
            "matches": { "type": "array", "items": { "type": "object" } },
            "filters": { "type": "object" },
            "branch": { "type": "string" }
        }
    })
}

fn schema_search_graph_context_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "required": ["seed_text"],
        "properties": {
            "seed_text": { "type": "string", "minLength": 1, "description": "Seed text, symbol name, or concept to match starting graph nodes." },
            "seed_kinds": { "type": "array", "maxItems": 20, "items": { "type": "string", "minLength": 1 }, "description": "Optional node_kind filter for seed nodes (e.g. CodeSymbol, DocSection, DocChunk, Artifact)." },
            "hops": { "type": "integer", "minimum": 0, "maximum": 6, "default": 2, "description": "Maximum BFS traversal hops from matched seed nodes." },
            "edge_kinds": { "type": "array", "maxItems": 20, "items": { "type": "string", "minLength": 1 }, "description": "Optional edge_kind filter (e.g. CALLS, IMPORTS, MENTIONS, REFERENCES_ARTIFACT, DOC_LINKS_TO, PART_OF)." },
            "direction": { "type": "string", "enum": ["out", "in", "both"], "default": "both", "description": "Graph edge traversal direction." },
            "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 25, "description": "Maximum context rows to return." },
            "scoring": { "type": "string", "enum": ["substring", "bm25", "hybrid_rrf"], "default": "hybrid_rrf", "description": "Seed ranking mode." },
            "max_chunks_per_doc": { "type": "integer", "minimum": 1, "maximum": 20, "description": "Optional cap on chunks returned from a single document." },
            "branch": branch_prop()
        }
    })
}

fn schema_search_graph_context_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["seed_text", "hops", "direction", "scoring", "count", "rows"],
        "properties": {
            "seed_text": { "type": "string" },
            "hops": { "type": "integer", "minimum": 0 },
            "direction": { "type": "string" },
            "scoring": { "type": "string" },
            "count": { "type": "integer", "minimum": 0 },
            "rows": { "type": "array", "items": { "type": "object" } },
            "branch": { "type": "string" }
        }
    })
}

fn schema_lookup_file_or_doc_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "path": { "type": "string", "minLength": 1, "description": "Exact or suffix repository-relative file or document path." },
            "query": { "type": "string", "minLength": 1, "description": "Filename, heading, or text query when exact path is unknown." },
            "kind": { "type": "string", "enum": ["auto", "file", "doc", "outline", "section"], "default": "auto", "description": "Lookup mode: auto-detect, file, doc, heading outline, or section drill-down." },
            "section_id": { "type": "integer", "minimum": 1, "description": "DocSection node_id when kind is section." },
            "line_range": {
                "type": "array",
                "minItems": 2,
                "maxItems": 2,
                "items": { "type": "integer", "minimum": 1 },
                "description": "Optional 1-based inclusive [start_line, end_line] slice."
            },
            "content_mode": { "type": "string", "enum": ["excerpt", "frontmatter", "full", "metadata_only"], "default": "excerpt", "description": "How much content to return: frontmatter returns inherited YAML doc_meta without the body, excerpt returns a bounded slice, metadata_only returns path/size stats, full returns full text within budget." },
            "include_content": { "type": "boolean", "default": true, "description": "Whether to include file/doc text content in matches." },
            "max_matches": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10, "description": "Maximum number of file/doc matches or sections to return." },
            "budget_tokens": { "type": "integer", "minimum": 100, "maximum": 20000, "default": 1200, "description": "Approximate token budget for returned text excerpts." },
            "branch": branch_prop()
        }
    })
}

fn schema_lookup_file_or_doc_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "properties": {
            "count": { "type": "integer", "minimum": 0 },
            "matches": { "type": "array", "items": { "type": "object" } },
            "sections": { "type": "array", "items": { "type": "object" } },
            "chunks": { "type": "array", "items": { "type": "object" } },
            "branch": { "type": "string" }
        }
    })
}

fn schema_get_symbol_definition_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "required": ["name"],
        "properties": {
            "name": { "type": "string", "minLength": 1, "description": "Symbol name or qualified name to resolve." },
            "hint_file": { "type": "string", "minLength": 1, "description": "Optional path substring to disambiguate matching files." },
            "hint_kind": { "type": "string", "minLength": 1, "description": "Optional symbol kind filter (e.g. function, struct, class)." },
            "branch": branch_prop()
        }
    })
}

fn schema_get_symbol_definition_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["name", "count", "definitions"],
        "properties": {
            "name": { "type": "string" },
            "count": { "type": "integer", "minimum": 0 },
            "definitions": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["symbol_id", "path", "line", "signature", "qualified", "score"],
                    "properties": {
                        "symbol_id": { "type": "integer" },
                        "path": { "type": "string" },
                        "line": { "type": "integer" },
                        "signature": { "type": "string" },
                        "qualified": { "type": "string" },
                        "score": { "type": "number" }
                    }
                }
            },
            "branch": { "type": "string" }
        }
    })
}

fn schema_find_symbol_references_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "symbol_id": { "type": "integer", "minimum": 1, "description": "Target symbol node_id from get_symbol_definition." },
            "name": { "type": "string", "minLength": 1, "description": "Symbol name to resolve when symbol_id is omitted." },
            "hint_file": { "type": "string", "minLength": 1, "description": "Optional path substring when resolving by name." },
            "branch": branch_prop()
        }
    })
}

fn schema_find_symbol_references_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["symbol_id", "count", "references"],
        "properties": {
            "symbol_id": { "type": ["integer", "null"] },
            "name": { "type": ["string", "null"] },
            "count": { "type": "integer", "minimum": 0 },
            "references": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["file_id", "path", "line", "kind"],
                    "properties": {
                        "file_id": { "type": "integer" },
                        "path": { "type": "string" },
                        "line": { "type": "integer" },
                        "kind": { "type": "string" },
                        "caller_symbol_id": { "type": ["integer", "null"] }
                    }
                }
            },
            "branch": { "type": "string" }
        }
    })
}

fn schema_get_call_hierarchy_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "symbol_id": { "type": "integer", "minimum": 1, "description": "Root symbol node_id from get_symbol_definition." },
            "name": { "type": "string", "minLength": 1, "description": "Symbol name to resolve when symbol_id is omitted." },
            "hint_file": { "type": "string", "minLength": 1, "description": "Optional path substring when resolving by name." },
            "direction": { "type": "string", "enum": ["incoming", "outgoing"], "default": "outgoing", "description": "Traverse incoming callers or outgoing callees." },
            "depth": { "type": "integer", "minimum": 1, "maximum": 10, "default": 3, "description": "Maximum traversal depth." },
            "branch": branch_prop()
        }
    })
}

fn schema_get_call_hierarchy_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["symbol_id", "direction", "depth", "count", "nodes"],
        "properties": {
            "symbol_id": { "type": ["integer", "null"] },
            "name": { "type": ["string", "null"] },
            "direction": { "type": "string" },
            "depth": { "type": "integer", "minimum": 1 },
            "count": { "type": "integer", "minimum": 0 },
            "nodes": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["depth", "symbol_id", "qualified", "path", "line"],
                    "properties": {
                        "depth": { "type": "integer" },
                        "symbol_id": { "type": "integer" },
                        "qualified": { "type": "string" },
                        "path": { "type": "string" },
                        "line": { "type": "integer" }
                    }
                }
            },
            "branch": { "type": "string" }
        }
    })
}

fn as_of_ref_schema() -> JsonValue {
    json!({
        "description": "Snapshot reference: \"now\" or an object with commit, timestamp, branch, or now.",
        "oneOf": [
            { "type": "string", "enum": ["now"] },
            { "type": "object", "required": ["now"], "additionalProperties": false, "properties": { "now": { "type": "boolean", "description": "Read the current live snapshot when true." } } },
            { "type": "object", "required": ["commit"], "additionalProperties": false, "properties": { "commit": { "type": "string", "minLength": 1, "description": "Commit identifier to read." } } },
            { "type": "object", "required": ["timestamp"], "additionalProperties": false, "properties": { "timestamp": { "type": "string", "minLength": 1, "description": "ISO-8601 timestamp to read." } } },
            { "type": "object", "required": ["branch"], "additionalProperties": false, "properties": { "branch": { "type": "string", "minLength": 1, "description": "CoW database branch name to read." } } }
        ]
    })
}

fn schema_diff_ast_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "path": { "type": "string", "minLength": 1, "description": "Optional repository-relative file path for single-file AST diff. Omit for repository-wide diff." },
            "paths": { "type": "array", "maxItems": 100, "items": { "type": "string", "minLength": 1 }, "description": "Optional list of paths when running repository-wide diff." },
            "at_a": as_of_ref_schema(),
            "at_b": as_of_ref_schema(),
            "commit_a": { "type": "string", "minLength": 1, "description": "Baseline commit id for comparison." },
            "commit_b": { "type": "string", "minLength": 1, "description": "Target commit id for comparison (defaults to now)." },
            "branch_a": { "type": "string", "minLength": 1, "description": "Baseline CoW branch name (defaults to main for repo diff)." },
            "branch_b": { "type": "string", "minLength": 1, "description": "Target CoW branch name (defaults to now)." },
            "branch": branch_prop()
        }
    })
}

fn schema_diff_ast_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["mode"],
        "properties": {
            "mode": { "type": "string", "enum": ["file", "repository"] },
            "path": { "type": "string" },
            "count": { "type": "integer", "minimum": 0 },
            "changes": { "type": "array", "items": { "type": "object" } },
            "ref_a": { "type": ["string", "null"] },
            "ref_b": { "type": ["string", "null"] },
            "scanned_paths": { "type": "integer", "minimum": 0 },
            "added": { "type": "array", "items": { "type": "object" } },
            "removed": { "type": "array", "items": { "type": "object" } },
            "moved": { "type": "array", "items": { "type": "object" } },
            "branch": { "type": "string" }
        }
    })
}

fn schema_index_repository_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "path": { "type": "string", "minLength": 1, "description": "Directory or file path strictly within the workspace root (defaults to workspace root)." },
            "force_reparse": { "type": "boolean", "default": false, "description": "Re-parse files even when content hashes match." },
            "with_embeddings": { "type": "boolean", "default": false, "description": "Compute in-process ONNX vector embeddings when compiled with code-embed." },
            "include_binary_docs": { "type": "boolean", "default": true, "description": "Extract text from PDF, DOCX, and XLSX documents." },
            "branch": branch_prop()
        }
    })
}

fn schema_index_repository_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["status", "source_root", "indexed_path", "branch", "files_seen", "code_upserts", "doc_upserts", "md_doc_upserts", "binary_upserts", "skipped", "files_pruned", "elapsed_ms"],
        "properties": {
            "status": { "type": "string", "enum": ["ok"] },
            "source_root": { "type": "string" },
            "indexed_path": { "type": "string" },
            "branch": { "type": "string" },
            "files_seen": { "type": "integer", "minimum": 0 },
            "code_upserts": { "type": "integer", "minimum": 0 },
            "doc_upserts": { "type": "integer", "minimum": 0 },
            "md_doc_upserts": { "type": "integer", "minimum": 0 },
            "binary_upserts": { "type": "integer", "minimum": 0 },
            "skipped": { "type": "integer", "minimum": 0 },
            "files_pruned": { "type": "integer", "minimum": 0 },
            "elapsed_ms": { "type": "integer", "minimum": 0 }
        }
    })
}

fn schema_refresh_git_changes_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "git_base": { "type": "string", "minLength": 1, "maxLength": 128, "description": "Optional git ref/branch to diff against HEAD (e.g. main)." },
            "include_working_tree": { "type": "boolean", "default": true, "description": "Include modified, staged, and untracked working-tree files." },
            "path": { "type": "string", "minLength": 1, "description": "Optional subdirectory strictly within the workspace root to scope the refresh." },
            "force_reparse": { "type": "boolean", "default": false, "description": "Re-parse changed files regardless of content hash." },
            "with_embeddings": { "type": "boolean", "default": false, "description": "Update vector embeddings for changed symbols when code-embed is enabled." },
            "branch": branch_prop()
        }
    })
}

fn schema_refresh_git_changes_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["status", "source_root", "branch", "changed_paths", "files_seen", "code_upserts", "doc_upserts", "md_doc_upserts", "binary_upserts", "files_pruned", "elapsed_ms"],
        "properties": {
            "status": { "type": "string", "enum": ["ok", "clean"] },
            "source_root": { "type": "string" },
            "branch": { "type": "string" },
            "changed_paths": { "type": "array", "items": { "type": "string" } },
            "files_seen": { "type": "integer", "minimum": 0 },
            "code_upserts": { "type": "integer", "minimum": 0 },
            "doc_upserts": { "type": "integer", "minimum": 0 },
            "md_doc_upserts": { "type": "integer", "minimum": 0 },
            "binary_upserts": { "type": "integer", "minimum": 0 },
            "files_pruned": { "type": "integer", "minimum": 0 },
            "elapsed_ms": { "type": "integer", "minimum": 0 }
        }
    })
}

fn schema_get_kb_status_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "branch": branch_prop(),
            "include_branches": { "type": "boolean", "default": true, "description": "Include all CoW branch names in the status payload." }
        }
    })
}

fn schema_get_kb_status_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["status", "server_version", "nano_version", "current_branch", "branches", "counts", "cache"],
        "properties": {
            "status": { "type": "string", "enum": ["ready", "empty"] },
            "server_version": { "type": "string" },
            "nano_version": { "type": "string" },
            "source_root": { "type": ["string", "null"] },
            "kb_dir": { "type": ["string", "null"] },
            "mode": { "type": ["string", "null"] },
            "current_branch": { "type": "string" },
            "branches": { "type": "array", "items": { "type": "string" } },
            "counts": {
                "type": "object",
                "required": ["src_files", "text_docs", "markdown_docs", "code_files", "code_symbols", "symbol_cards", "graph_nodes", "graph_edges"],
                "properties": {
                    "src_files": { "type": "integer", "minimum": 0 },
                    "text_docs": { "type": "integer", "minimum": 0 },
                    "markdown_docs": { "type": "integer", "minimum": 0 },
                    "code_files": { "type": "integer", "minimum": 0 },
                    "code_symbols": { "type": "integer", "minimum": 0 },
                    "symbol_cards": { "type": "integer", "minimum": 0 },
                    "graph_nodes": { "type": "integer", "minimum": 0 },
                    "graph_edges": { "type": "integer", "minimum": 0 }
                }
            },
            "cache": { "type": "object" },
            "branch": { "type": "string" }
        }
    })
}

// ---------------------------------------------------------------------------
// Context Mode tool handlers (v0.5.0)
// ---------------------------------------------------------------------------

fn handle_run_sandbox_stub(
    _db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    _args: &JsonValue,
) -> Result<JsonValue, String> {
    Err("internal error: run_sandbox routed outside context dispatcher".to_string())
}

fn handle_batch_execute_stub(
    _db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    _args: &JsonValue,
) -> Result<JsonValue, String> {
    Err("internal error: batch_execute routed outside context dispatcher".to_string())
}

fn handle_index_content_stub(
    _db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    _args: &JsonValue,
) -> Result<JsonValue, String> {
    Err("internal error: index_content routed outside context dispatcher".to_string())
}

fn handle_search_context_stub(
    _db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    _args: &JsonValue,
) -> Result<JsonValue, String> {
    Err("internal error: search_context routed outside context dispatcher".to_string())
}

fn handle_resume_session_stub(
    _db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    _args: &JsonValue,
) -> Result<JsonValue, String> {
    Err("internal error: resume_session routed outside context dispatcher".to_string())
}

fn handle_get_context_stats_stub(
    _db: &EmbeddedDatabase,
    _ctx: Option<&RuntimeContext>,
    _args: &JsonValue,
) -> Result<JsonValue, String> {
    Err("internal error: get_context_stats routed outside context dispatcher".to_string())
}

fn dispatch_context_tool(
    ctx: Option<&RuntimeContext>,
    name: &str,
    args: &JsonValue,
    session_hint: Option<&str>,
) -> Result<JsonValue, String> {
    let ctx = ctx.ok_or_else(|| format!("{name} requires server runtime context"))?;
    let store = crate::ctx_store::ContextStore::open_for_workspace(&ctx.source_root)
        .map_err(|e| format!("open context store: {e}"))?;
    let worktree = ctx.source_root.to_string_lossy().into_owned();
    let explicit_session = opt_str(args, "session_id");
    let session_id = store.resolve_session_id(explicit_session, session_hint);

    match name {
        "run_sandbox" => {
            let language = req_nonempty_str(args, "language")?.to_string();
            let code = args
                .get("code")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "missing required non-empty string `code`".to_string())?
                .to_string();
            let file = opt_str(args, "file").map(str::to_string);
            let intent = opt_str(args, "intent").map(str::to_string);
            let timeout_ms = opt_u64(args, "timeout_ms", crate::sandbox::DEFAULT_TIMEOUT_MS);
            let summary = args
                .get("summary")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let reply = crate::sandbox::execute_sandbox(
                &ctx.source_root,
                &store,
                &session_id,
                "mcp",
                &crate::sandbox::SandboxRequest {
                    language,
                    code,
                    file,
                    intent,
                    timeout_ms,
                    summary,
                },
            )?;
            serde_json::to_value(reply).map_err(|e| format!("serialize sandbox reply: {e}"))
        }
        "batch_execute" => {
            let commands = string_array_arg(args, "commands");
            let queries = string_array_arg(args, "queries");
            let timeout_ms = opt_u64(args, "timeout_ms", crate::sandbox::DEFAULT_TIMEOUT_MS);
            let reply = crate::sandbox::execute_batch(
                &ctx.source_root,
                &store,
                &session_id,
                "mcp",
                &crate::sandbox::BatchRequest {
                    commands,
                    queries,
                    timeout_ms,
                },
            )?;
            serde_json::to_value(reply).map_err(|e| format!("serialize batch reply: {e}"))
        }
        "index_content" => {
            let path = opt_str(args, "path");
            let content = args.get("content").and_then(|v| v.as_str());
            let url = opt_str(args, "url");
            let custom_source = opt_str(args, "source");

            let provided = usize::from(path.is_some())
                + usize::from(content.is_some())
                + usize::from(url.is_some());
            if provided != 1 {
                return Err(
                    "index_content requires exactly one of `path`, `content`, or `url`".to_string(),
                );
            }

            if let Some(raw_path) = path {
                let target = validate_workspace_path(&ctx.source_root, Path::new(raw_path), true)?;
                if target.is_dir() {
                    let mut sources_indexed = 0usize;
                    let mut total_chunks = 0usize;
                    let mut total_bytes = 0usize;
                    let mut last_handle = String::new();
                    for entry in WalkBuilder::new(&target).build().flatten() {
                        let ep = entry.path();
                        if !ep.is_file() {
                            continue;
                        }
                        let Ok(canonical_entry) = std::fs::canonicalize(ep) else {
                            continue;
                        };
                        if !canonical_entry.starts_with(&ctx.source_root) {
                            continue;
                        }
                        let Ok(bytes) = std::fs::read(&canonical_entry) else {
                            continue;
                        };
                        let Ok(text) = String::from_utf8(bytes) else {
                            continue;
                        };
                        let rel = canonical_entry
                            .strip_prefix(&ctx.source_root)
                            .unwrap_or(&canonical_entry)
                            .to_string_lossy()
                            .replace('\\', "/");
                        let kind = chunk_kind_for_path(&rel);
                        let chunks = crate::ctx_chunk::chunk_text(
                            &text,
                            kind,
                            crate::ctx_chunk::MAX_CHUNK_BYTES,
                        );
                        let stored = store
                            .store_source(
                                crate::ctx_store::StoreSourceReq {
                                    session_id: session_id.clone(),
                                    worktree: worktree.clone(),
                                    agent: "mcp".to_string(),
                                    kind: "path".to_string(),
                                    label: rel,
                                    bytes_total: text.len(),
                                    dedup_doc: true,
                                    bet_key: None,
                                },
                                chunks,
                                crate::ctx_store::DEFAULT_LOCK_TIMEOUT_MS,
                            )
                            .map_err(|e| format!("store source: {e}"))?;
                        sources_indexed += 1;
                        total_chunks += stored.chunk_count;
                        total_bytes += text.len();
                        last_handle = stored.handle;
                    }
                    Ok(json!({
                        "status": "ok",
                        "source_handle": last_handle,
                        "label": raw_path,
                        "sources_indexed": sources_indexed,
                        "chunks": total_chunks,
                        "bytes": total_bytes,
                        "unchanged": false,
                    }))
                } else {
                    let text = std::fs::read_to_string(&target)
                        .map_err(|e| format!("read `{raw_path}`: {e}"))?;
                    let rel = target
                        .strip_prefix(&ctx.source_root)
                        .unwrap_or(&target)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let label = custom_source.unwrap_or(&rel).to_string();
                    let kind = chunk_kind_for_path(&rel);
                    let chunks = crate::ctx_chunk::chunk_text(
                        &text,
                        kind,
                        crate::ctx_chunk::MAX_CHUNK_BYTES,
                    );
                    let stored = store
                        .store_source(
                            crate::ctx_store::StoreSourceReq {
                                session_id: session_id.clone(),
                                worktree: worktree.clone(),
                                agent: "mcp".to_string(),
                                kind: "path".to_string(),
                                label: label.clone(),
                                bytes_total: text.len(),
                                dedup_doc: custom_source.is_none(),
                                bet_key: None,
                            },
                            chunks,
                            crate::ctx_store::DEFAULT_LOCK_TIMEOUT_MS,
                        )
                        .map_err(|e| format!("store source: {e}"))?;
                    let _ = store.append_event(
                        crate::ctx_store::NewJournalEvent {
                            session_id,
                            worktree,
                            agent: "mcp".to_string(),
                            subagent: None,
                            kind: "index".to_string(),
                            tool: Some("index_content".to_string()),
                            key: Some(label.clone()),
                            path: Some(rel),
                            ok: true,
                            exit_code: None,
                            bytes: text.len(),
                            body: format!("indexed {} ({})", label, stored.handle),
                            turn: 0,
                            sandbox_bytes: text.len(),
                            returned_bytes: stored.handle.len() + 48,
                        },
                        crate::ctx_store::DEFAULT_LOCK_TIMEOUT_MS,
                    );
                    Ok(json!({
                        "status": "ok",
                        "source_handle": stored.handle,
                        "label": label,
                        "sources_indexed": 1,
                        "chunks": stored.chunk_count,
                        "bytes": text.len(),
                        "unchanged": stored.unchanged,
                    }))
                }
            } else if let Some(text) = content {
                let label = custom_source.unwrap_or("content").to_string();
                let kind = if crate::ctx_chunk::has_markdown_structure(text) {
                    crate::ctx_chunk::ChunkKind::Markdown
                } else {
                    crate::ctx_chunk::ChunkKind::Text
                };
                let chunks =
                    crate::ctx_chunk::chunk_text(text, kind, crate::ctx_chunk::MAX_CHUNK_BYTES);
                let stored = store
                    .store_source(
                        crate::ctx_store::StoreSourceReq {
                            session_id: session_id.clone(),
                            worktree: worktree.clone(),
                            agent: "mcp".to_string(),
                            kind: "content".to_string(),
                            label: label.clone(),
                            bytes_total: text.len(),
                            dedup_doc: false,
                            bet_key: None,
                        },
                        chunks,
                        crate::ctx_store::DEFAULT_LOCK_TIMEOUT_MS,
                    )
                    .map_err(|e| format!("store source: {e}"))?;
                let _ = store.append_event(
                    crate::ctx_store::NewJournalEvent {
                        session_id,
                        worktree,
                        agent: "mcp".to_string(),
                        subagent: None,
                        kind: "index".to_string(),
                        tool: Some("index_content".to_string()),
                        key: Some(label.clone()),
                        path: None,
                        ok: true,
                        exit_code: None,
                        bytes: text.len(),
                        body: format!("indexed {} ({})", label, stored.handle),
                        turn: 0,
                        sandbox_bytes: text.len(),
                        returned_bytes: stored.handle.len() + 48,
                    },
                    crate::ctx_store::DEFAULT_LOCK_TIMEOUT_MS,
                );
                Ok(json!({
                    "status": "ok",
                    "source_handle": stored.handle,
                    "label": label,
                    "sources_indexed": 1,
                    "chunks": stored.chunk_count,
                    "bytes": text.len(),
                    "unchanged": false,
                }))
            } else {
                let target_url = url.expect("checked exactly one");
                let fetched = crate::sandbox::safe_fetch_url(target_url, false)?;
                let label = custom_source.unwrap_or(&fetched.final_url).to_string();
                let is_html = fetched
                    .content_type
                    .to_ascii_lowercase()
                    .contains("text/html")
                    || fetched.body_text.trim_start().starts_with('<');
                let (kind, indexed_text) = if is_html {
                    let raw_chunks = crate::ctx_chunk::chunk_text(
                        &fetched.body_text,
                        crate::ctx_chunk::ChunkKind::Text,
                        crate::ctx_chunk::MAX_CHUNK_BYTES,
                    );
                    let _ = store.store_source(
                        crate::ctx_store::StoreSourceReq {
                            session_id: session_id.clone(),
                            worktree: worktree.clone(),
                            agent: "mcp".to_string(),
                            kind: "url".to_string(),
                            label: format!("{label} (raw)"),
                            bytes_total: fetched.body_text.len(),
                            dedup_doc: true,
                            bet_key: None,
                        },
                        raw_chunks,
                        crate::ctx_store::DEFAULT_LOCK_TIMEOUT_MS,
                    );
                    (
                        crate::ctx_chunk::ChunkKind::Markdown,
                        crate::ctx_chunk::html_to_readable(&fetched.body_text),
                    )
                } else {
                    (
                        crate::ctx_chunk::ChunkKind::Text,
                        fetched.body_text.clone(),
                    )
                };
                let chunks = crate::ctx_chunk::chunk_text(
                    &indexed_text,
                    kind,
                    crate::ctx_chunk::MAX_CHUNK_BYTES,
                );
                let stored = store
                    .store_source(
                        crate::ctx_store::StoreSourceReq {
                            session_id: session_id.clone(),
                            worktree: worktree.clone(),
                            agent: "mcp".to_string(),
                            kind: "url".to_string(),
                            label: label.clone(),
                            bytes_total: fetched.body_text.len(),
                            dedup_doc: true,
                            bet_key: None,
                        },
                        chunks,
                        crate::ctx_store::DEFAULT_LOCK_TIMEOUT_MS,
                    )
                    .map_err(|e| format!("store url source: {e}"))?;
                let _ = store.append_event(
                    crate::ctx_store::NewJournalEvent {
                        session_id,
                        worktree,
                        agent: "mcp".to_string(),
                        subagent: None,
                        kind: "index".to_string(),
                        tool: Some("index_content".to_string()),
                        key: Some(label.clone()),
                        path: Some(fetched.final_url),
                        ok: true,
                        exit_code: None,
                        bytes: fetched.body_text.len(),
                        body: format!("indexed {} ({})", label, stored.handle),
                        turn: 0,
                        sandbox_bytes: fetched.body_text.len(),
                        returned_bytes: stored.handle.len() + 48,
                    },
                    crate::ctx_store::DEFAULT_LOCK_TIMEOUT_MS,
                );
                Ok(json!({
                    "status": "ok",
                    "source_handle": stored.handle,
                    "label": label,
                    "sources_indexed": 1,
                    "chunks": stored.chunk_count,
                    "bytes": fetched.body_text.len(),
                    "unchanged": stored.unchanged,
                }))
            }
        }
        "search_context" => {
            let queries: Vec<String> = args
                .get("queries")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "search_context requires `queries` array".to_string())?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            let scope = opt_str(args, "scope").unwrap_or("worktree");
            let source = opt_str(args, "source");
            let offset = opt_u64(args, "offset", 0) as usize;
            let sort = opt_str(args, "sort").unwrap_or("relevance");
            let after = args.get("after").and_then(|v| v.as_u64());
            let resp = store
                .search(crate::ctx_store::SearchRequest {
                    session_id: &session_id,
                    worktree: &worktree,
                    queries: &queries,
                    scope,
                    source,
                    offset,
                    sort,
                    after,
                })
                .map_err(|e| format!("search context store: {e}"))?;
            serde_json::to_value(resp).map_err(|e| format!("serialize search response: {e}"))
        }
        "resume_session" => {
            if let Some(seq) = args.get("seq").and_then(|v| v.as_u64()) {
                let ev = store
                    .read_event_by_seq(&session_id, seq)
                    .map_err(|e| format!("read event #{seq}: {e}"))?;
                let Some(ev) = ev else {
                    return Err(format!(
                        "no journal event #{seq} found for session `{session_id}`"
                    ));
                };
                return Ok(json!({
                    "session_id": session_id,
                    "mode": "event",
                    "seq": ev.seq,
                    "kind": ev.kind,
                    "body": ev.body,
                }));
            }
            let events = store
                .read_session_events(&session_id)
                .map_err(|e| format!("read session events: {e}"))?;
            let sources = store
                .list_session_sources(&session_id, 20)
                .map_err(|e| format!("list session sources: {e}"))?;
            let current_turn = events.iter().map(|e| e.turn).max().unwrap_or(0);
            let block = crate::session_memory::render_session_state(
                &session_id,
                &events,
                &sources,
                current_turn,
                "",
            );
            Ok(json!({
                "session_id": session_id,
                "mode": "state_block",
                "event_count": events.len(),
                "source_count": sources.len(),
                "state": block,
            }))
        }
        "get_context_stats" => {
            let stats = store
                .compute_stats(&session_id, "mcp")
                .map_err(|e| format!("compute context stats: {e}"))?;
            serde_json::to_value(stats).map_err(|e| format!("serialize context stats: {e}"))
        }
        other => Err(format!("unknown context tool `{other}`")),
    }
}

fn chunk_kind_for_path(path: &str) -> crate::ctx_chunk::ChunkKind {
    let lc = path.to_ascii_lowercase();
    if lc.ends_with(".md") || lc.ends_with(".markdown") {
        crate::ctx_chunk::ChunkKind::Markdown
    } else if lc.ends_with(".html") || lc.ends_with(".htm") {
        crate::ctx_chunk::ChunkKind::Html
    } else {
        crate::ctx_chunk::ChunkKind::Text
    }
}

fn schema_run_sandbox_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "required": ["language", "code"],
        "properties": {
            "language": { "type": "string", "minLength": 1, "description": "Runtime language: shell, python, javascript, typescript, ruby, perl, awk, or jq." },
            "code": { "type": "string", "minLength": 1, "description": "Script source code to execute inside the workspace directory." },
            "file": { "type": "string", "minLength": 1, "description": "Optional workspace-relative file exposed to the script via CODEKB_FILE and CTX_FILE." },
            "intent": { "type": "string", "minLength": 1, "description": "Optional focus phrase for selecting matching chunks when large output is indexed." },
            "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 300000, "default": 30000, "description": "Execution timeout in milliseconds (default 30000, max 300000)." },
            "summary": { "type": "boolean", "default": false, "description": "Include the executed script echo header when output fits directly." }
        }
    })
}

fn schema_run_sandbox_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["exit_code", "is_error", "output", "indexed", "sandbox_bytes", "returned_bytes", "saved_bytes", "reduction_pct"],
        "properties": {
            "exit_code": { "type": "integer" },
            "is_error": { "type": "boolean" },
            "output": { "type": "string" },
            "indexed": { "type": "boolean" },
            "source_handle": { "type": "string" },
            "sandbox_bytes": { "type": "integer", "minimum": 0 },
            "returned_bytes": { "type": "integer", "minimum": 0 },
            "saved_bytes": { "type": "integer", "minimum": 0 },
            "reduction_pct": { "type": "number" }
        }
    })
}

fn schema_batch_execute_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "required": ["commands", "queries"],
        "properties": {
            "commands": { "type": "array", "minItems": 1, "maxItems": 32, "items": { "type": "string", "minLength": 1 }, "description": "Ordered list of shell commands executed under one shared deadline." },
            "queries": { "type": "array", "minItems": 1, "maxItems": 20, "items": { "type": "string", "minLength": 1 }, "description": "Search queries run against the indexed combined output." },
            "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 300000, "default": 30000, "description": "Shared deadline for all commands in milliseconds." }
        }
    })
}

fn schema_batch_execute_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["commands_run", "commands_total", "output", "source_handle", "sandbox_bytes", "returned_bytes", "saved_bytes", "reduction_pct"],
        "properties": {
            "commands_run": { "type": "integer", "minimum": 0 },
            "commands_total": { "type": "integer", "minimum": 1 },
            "output": { "type": "string" },
            "source_handle": { "type": "string" },
            "sandbox_bytes": { "type": "integer", "minimum": 0 },
            "returned_bytes": { "type": "integer", "minimum": 0 },
            "saved_bytes": { "type": "integer", "minimum": 0 },
            "reduction_pct": { "type": "number" }
        }
    })
}

fn schema_index_content_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "path": { "type": "string", "minLength": 1, "description": "Workspace-relative file or directory path to index." },
            "content": { "type": "string", "minLength": 1, "description": "Inline text or Markdown content to index." },
            "url": { "type": "string", "minLength": 1, "description": "Public HTTP or HTTPS URL to fetch safely and index." },
            "source": { "type": "string", "minLength": 1, "description": "Optional human-readable label for the indexed source." }
        }
    })
}

fn schema_index_content_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["status", "source_handle", "label", "sources_indexed", "chunks", "bytes", "unchanged"],
        "properties": {
            "status": { "type": "string", "enum": ["ok"] },
            "source_handle": { "type": "string" },
            "label": { "type": "string" },
            "sources_indexed": { "type": "integer", "minimum": 0 },
            "chunks": { "type": "integer", "minimum": 0 },
            "bytes": { "type": "integer", "minimum": 0 },
            "unchanged": { "type": "boolean" }
        }
    })
}

fn schema_search_context_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "required": ["queries"],
        "properties": {
            "queries": { "type": "array", "items": { "type": "string" }, "description": "Search queries; pass [] with source for a card, or [\"\"] with source for ordered read-back." },
            "scope": { "type": "string", "enum": ["session", "worktree", "project"], "default": "worktree", "description": "Visibility scope across stored context sources." },
            "source": { "type": "string", "minLength": 1, "description": "Optional source handle (e.g. s1) or exact label filter." },
            "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Pagination hit offset or byte offset for ordered read-back." },
            "sort": { "type": "string", "enum": ["relevance", "timeline"], "default": "relevance", "description": "Sort mode: BM25 relevance or chronological timeline." },
            "after": { "type": "integer", "minimum": 0, "description": "Epoch-millisecond cursor for timeline pagination." }
        }
    })
}

fn schema_search_context_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["text", "mode", "scope", "hit_count", "has_more"],
        "properties": {
            "text": { "type": "string" },
            "mode": { "type": "string" },
            "scope": { "type": "string" },
            "hit_count": { "type": "integer", "minimum": 0 },
            "has_more": { "type": "boolean" },
            "next_offset": { "type": ["integer", "null"] },
            "next_after": { "type": ["integer", "null"] }
        }
    })
}

fn schema_resume_session_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "session_id": { "type": "string", "minLength": 1, "description": "Optional session identifier override." },
            "seq": { "type": "integer", "minimum": 1, "description": "Optional journal sequence number to retrieve in full." }
        }
    })
}

fn schema_resume_session_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["session_id", "mode"],
        "properties": {
            "session_id": { "type": "string" },
            "mode": { "type": "string", "enum": ["state_block", "event"] },
            "event_count": { "type": "integer", "minimum": 0 },
            "source_count": { "type": "integer", "minimum": 0 },
            "state": { "type": "string" },
            "seq": { "type": "integer" },
            "kind": { "type": "string" },
            "body": { "type": "string" }
        }
    })
}

fn schema_get_context_stats_in() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "session_id": { "type": "string", "minLength": 1, "description": "Optional session identifier override." }
        }
    })
}

fn schema_get_context_stats_out() -> JsonValue {
    json!({
        "$schema": JSON_SCHEMA_2020_12,
        "type": "object",
        "required": ["project_key", "session_id", "session", "project", "by_tool", "by_agent", "hook_replaced_count", "source_count", "total_chunks", "total_source_bytes", "event_count", "pending_spool_count", "disk_bytes", "report"],
        "properties": {
            "project_key": { "type": "string" },
            "project_dir": { "type": "string" },
            "session_id": { "type": "string" },
            "session": { "type": "object" },
            "project": { "type": "object" },
            "by_tool": { "type": "array", "items": { "type": "object" } },
            "by_agent": { "type": "array", "items": { "type": "object" } },
            "hook_replaced_count": { "type": "integer", "minimum": 0 },
            "source_count": { "type": "integer", "minimum": 0 },
            "total_chunks": { "type": "integer", "minimum": 0 },
            "total_source_bytes": { "type": "integer", "minimum": 0 },
            "event_count": { "type": "integer", "minimum": 0 },
            "pending_spool_count": { "type": "integer", "minimum": 0 },
            "disk_bytes": { "type": "integer", "minimum": 0 },
            "report": { "type": "string" }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discrete_tools_count_and_schemas_are_strict() {
        let tools = discrete_tools_descriptors();
        assert_eq!(tools.len(), 16);
        assert_eq!(discrete_tools_descriptors_for_profile(true).len(), 10);
        for t in &tools {
            let name = t["name"].as_str().unwrap();
            let desc = t["description"].as_str().unwrap();
            assert!(desc.contains("When to use:"), "{name} missing When to use");
            assert!(
                desc.contains("When not to use:"),
                "{name} missing When not to use"
            );
            crate::tool_meta::audit_text(name, desc);
            assert_eq!(t["inputSchema"]["$schema"], JSON_SCHEMA_2020_12);
            assert_eq!(t["inputSchema"]["type"], "object");
            assert_eq!(t["inputSchema"]["additionalProperties"], false);
            assert_eq!(t["outputSchema"]["$schema"], JSON_SCHEMA_2020_12);
            assert_eq!(t["outputSchema"]["type"], "object");
            assert!(t["annotations"]["title"].is_string());
            assert!(t["annotations"]["readOnlyHint"].is_boolean());
            assert!(t["annotations"]["destructiveHint"].is_boolean());
            assert!(t["annotations"]["idempotentHint"].is_boolean());
            let expected_open_world = name == "index_content";
            assert_eq!(
                t["annotations"]["openWorldHint"], expected_open_world,
                "{name} openWorldHint mismatch"
            );
        }
    }

    #[test]
    fn path_boundary_rejects_traversal_and_symlink_escapes() {
        let td = tempfile::tempdir().unwrap();
        let workspace = td.path().join("workspace");
        let outside = td.path().join("outside");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(workspace.join("src/lib.rs"), "pub fn ok() {}").unwrap();
        std::fs::write(outside.join("secret.txt"), "nope").unwrap();

        assert!(validate_workspace_path(&workspace, Path::new("src/lib.rs"), true).is_ok());
        assert!(validate_workspace_path(&workspace, Path::new("../outside"), false).is_err());
        assert!(validate_workspace_path(&workspace, &outside, false).is_err());

        #[cfg(unix)]
        {
            let link = workspace.join("src/escape_link");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(
                validate_workspace_path(&workspace, Path::new("src/escape_link"), true).is_err()
            );
            assert!(validate_workspace_path(
                &workspace,
                Path::new("src/escape_link/nonexistent.txt"),
                false
            )
            .is_err());
        }
    }

    #[test]
    fn unknown_arguments_are_rejected() {
        let td = tempfile::tempdir().unwrap();
        let db = EmbeddedDatabase::new(td.path()).unwrap();
        let err = dispatch_discrete(&db, None, "get_kb_status", &json!({"unexpected_key": 123}))
            .unwrap()
            .unwrap_err();
        assert!(err.contains("additionalProperties"));
    }

    #[test]
    fn get_kb_status_reports_nano_5_3_1() {
        let td = tempfile::tempdir().unwrap();
        let db = EmbeddedDatabase::new(td.path()).unwrap();
        let res = dispatch_discrete(&db, None, "get_kb_status", &json!({}))
            .unwrap()
            .unwrap();
        assert_eq!(res["nano_version"], "5.3.1");
        assert_eq!(res["status"], "empty");
    }

    #[test]
    fn lookup_file_or_doc_frontmatter_and_metadata_only_omit_body() {
        let td = tempfile::tempdir().unwrap();
        let src = td.path().join("repo");
        let kb = td.path().join("kb");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("runbook.md"),
            "---\nid: \"42\"\nsource_url: https://wiki.example.internal/42\nupdated_at: 2026-12-01\n---\n\n# Runbook\n\nBody text that must not appear in frontmatter or metadata_only mode.\n",
        )
        .unwrap();
        let db = EmbeddedDatabase::new(&kb).unwrap();
        ingest::ingest(
            &db,
            IngestOptions {
                source_root: src,
                kb_dir: kb,
                include_binary_docs: false,
                force_reparse: false,
                durable_writes: false,
                with_embeddings: false,
                embed_model: EmbedModelPreset::default(),
                include_data_files: false,
                max_data_file_bytes: ingest::DEFAULT_MAX_DATA_FILE_BYTES,
                background_quality: false,
                skip_linker: false,
                skip_cross_file_resolve: false,
                skip_code_refs: false,
                skip_code_graph: false,
                only_paths: None,
                vector_compression: VectorCompression::Auto,
                branch: None,
                from_branch: None,
                reset_branch: false,
                is_hybrid_kb: false,
                llm_distill: None,
            },
        )
        .unwrap();

        let fm = dispatch_discrete(
            &db,
            None,
            "lookup_file_or_doc",
            &json!({"path": "runbook.md", "content_mode": "frontmatter"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(fm["matches"][0]["doc_meta"]["id"], "42");
        assert!(fm["matches"][0].get("content").is_none());

        let meta = dispatch_discrete(
            &db,
            None,
            "lookup_file_or_doc",
            &json!({"path": "runbook.md", "content_mode": "metadata_only"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(meta["matches"][0]["content_mode"], "none");
        assert!(meta["matches"][0].get("content").is_none());
    }
}
