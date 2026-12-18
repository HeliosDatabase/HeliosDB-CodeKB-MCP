//! MCP tool annotations and input-schema descriptions for `tools/list`.
//!
//! The engine advertises its tools without [`ToolAnnotations`] and, unless
//! the client passes `verbose: true`, without `inputSchema`. This module
//! fills both from the behaviour of the handlers in `heliosdb-nano` 5.0
//! and in [`crate::wrappers`], without changing dispatch.
//!
//! [`ToolAnnotations`]: https://modelcontextprotocol.io/specification/2025-11-25/server/tools

use serde_json::{json, Map, Value as JsonValue};

/// One catalogue entry. `description` replaces the advertised tool
/// description when set. `schema` is installed when the wire tool has
/// no `inputSchema`, and is merged (descriptions and missing keywords
/// only) when a schema is already present.
struct ToolMeta {
    name: &'static str,
    title: &'static str,
    description: Option<&'static str>,
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    schema: Option<fn() -> JsonValue>,
}

pub const DESC_ASK: &str = "Route a natural-language repository question and return a compact answer card with supporting evidence.";
pub const DESC_REPO_SUMMARY: &str =
    "List ingested files ranked by PageRank, with each file's top symbols.";
pub const DESC_FILE_LOOKUP: &str =
    "Look up an ingested file by exact repository path or by a filename or path query.";
pub const DESC_DOC_LOOKUP: &str =
    "Look up ingested documentation by exact path or by a section search query.";
pub const DESC_OUTLINE_FIRST: &str =
    "Return matching documentation headings and one-line summaries, without chunk bodies.";
pub const DESC_DOC_DRILL: &str = "Return the child text chunks of one documentation section.";
#[cfg(feature = "wrappers-semantic")]
pub const DESC_SEMANTIC_FILTER: &str =
    "Rank indexed symbols by semantic similarity, with optional language, kind, and path filters.";
pub const DESC_ATLAS: &str =
    "Read pre-computed KB hub documents, shared artifacts, code hubs, and domain clusters.";
pub const DESC_DOC_DRIFT: &str =
    "Find docs referencing scripts or code modified after the document updated_at timestamp.";
pub const DESC_GIT_SUMMARY: &str =
    "Summarize structural symbol changes (added, removed, and moved) between commits or branches.";
pub const DESC_SYMBOL_CARD: &str =
    "Return one symbol's signature, short documentation, and a bounded list of callers and callees.";

const DESC_QUERY: &str = "Execute SQL against the embedded database and return rows as JSON arrays. INSERT, UPDATE, and DELETE are executed as writes.";
const DESC_SCHEMA: &str = "Return the column list of one table from the catalog.";
const DESC_LIST_TABLES: &str =
    "List user tables on a branch, omitting internal helios_* and mv_* tables.";
const DESC_CREATE_TABLE: &str = "Create a table with the given columns on a branch.";
const DESC_INSERT: &str = "Insert one or more rows into a table.";
const DESC_BRANCH_CREATE: &str = "Create a copy-on-write branch from an existing branch.";
const DESC_BRANCH_LIST: &str = "List every branch in the database.";
const DESC_BRANCH_MERGE: &str = "Merge a source branch into a target branch.";
const DESC_BRANCH_DIFF: &str =
    "Compare a source branch against a target branch and return per-table counts, changed rows, and conflict flags.";
const DESC_BRANCH_DROP: &str =
    "Drop a non-main branch so its rows, tombstones, and history are removed and the branch name can be reused.";
const DESC_SESSION_OPEN: &str =
    "Open an isolated, expiring _mcp_* database branch for the current MCP session.";
const DESC_SESSION_DIFF: &str =
    "Inspect row and table changes made inside the current session branch relative to its parent.";
const DESC_SESSION_MERGE: &str =
    "Merge the current session branch into its parent branch after checking privileges and conflicts.";
const DESC_SESSION_CLOSE: &str =
    "Close the current governed session and optionally drop its temporary branch.";
const DESC_SEARCH: &str =
    "Run a vector-similarity search over a table that has an embedding column.";
const DESC_TIME_TRAVEL: &str = "Run SQL with AS OF TIMESTAMP appended. The query executor still applies INSERT, UPDATE, and DELETE, so the call can write.";
const DESC_BM25: &str =
    "Create or replace an in-memory BM25 index from a list of document id and text pairs.";
const DESC_HYBRID: &str =
    "Fuse BM25 scores with supplied vector hits using RRF, MMR, or weighted linear fusion.";
const DESC_GRAPH_ADD: &str = "Add one directed edge to the in-process graph store.";
const DESC_GRAPH_TRAVERSE: &str =
    "Walk the in-process graph from a start node, with an optional label filter and depth bound.";
const DESC_GRAPH_PATH: &str =
    "Find a shortest path in the in-process graph using BFS, Dijkstra, or bidirectional BFS.";
const DESC_EMBED: &str = "Add one document id and text pair to an in-memory BM25 index, creating the index on first use.";
const DESC_LSP_DEFINITION: &str =
    "Locate where a symbol is defined, with optional file and kind hints.";
const DESC_LSP_REFERENCES: &str = "List call and use sites of a symbol.";
const DESC_LSP_CALL: &str = "List callers or callees of a symbol up to a given depth.";
const DESC_LSP_HOVER: &str =
    "Return the signature, documentation, and stored summary for a symbol.";
const DESC_LSP_DOCUMENT: &str = "List symbols defined in one indexed file, ordered by line.";
const DESC_LSP_RENAME_PREVIEW: &str =
    "Collect the definition and reference sites for a symbol rename. Does not change stored source.";
const DESC_LSP_RENAME_APPLY: &str =
    "Rewrite a symbol name in stored source rows. Set dry_run to report edits without writing.";
const DESC_LSP_REF_DIFF: &str = "Compare a symbol's reference sites between two points in history.";
const DESC_LSP_BODY: &str = "Line-level diff of a symbol signature between two points in history.";
const DESC_AST: &str = "Structural diff of symbols in one file between two points in history.";
const DESC_GRAPHRAG: &str =
    "Search indexed nodes by seed text, then expand along graph edges up to a hop limit.";

const TOOLS: &[ToolMeta] = &[
    ToolMeta {
        name: "helios",
        title: "CodeKB operations",
        description: None,
        read_only: false,
        destructive: true,
        idempotent: false,
        schema: None,
    },
    ToolMeta {
        name: "helios_ask",
        title: "Ask the knowledge base",
        description: Some(DESC_ASK),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: None,
    },
    ToolMeta {
        name: "helios_repo_summary",
        title: "Repository summary",
        description: Some(DESC_REPO_SUMMARY),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: None,
    },
    ToolMeta {
        name: "helios_file_lookup",
        title: "File lookup",
        description: Some(DESC_FILE_LOOKUP),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: None,
    },
    ToolMeta {
        name: "helios_doc_lookup",
        title: "Document lookup",
        description: Some(DESC_DOC_LOOKUP),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: None,
    },
    ToolMeta {
        name: "helios_outline_first",
        title: "Document outline",
        description: Some(DESC_OUTLINE_FIRST),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: None,
    },
    ToolMeta {
        name: "helios_doc_drill",
        title: "Document section",
        description: Some(DESC_DOC_DRILL),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: None,
    },
    #[cfg(feature = "wrappers-semantic")]
    ToolMeta {
        name: "helios_semantic_filter",
        title: "Semantic symbol filter",
        description: Some(DESC_SEMANTIC_FILTER),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: None,
    },
    ToolMeta {
        name: "helios_atlas",
        title: "Knowledge base atlas",
        description: Some(DESC_ATLAS),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: None,
    },
    ToolMeta {
        name: "helios_doc_drift",
        title: "Detect documentation drift",
        description: Some(DESC_DOC_DRIFT),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: None,
    },
    ToolMeta {
        name: "helios_git_summary",
        title: "Structural git summary",
        description: Some(DESC_GIT_SUMMARY),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: None,
    },
    ToolMeta {
        name: "helios_symbol_card",
        title: "Symbol card",
        description: Some(DESC_SYMBOL_CARD),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: None,
    },
    ToolMeta {
        name: "heliosdb_query",
        title: "SQL query",
        description: Some(DESC_QUERY),
        read_only: false,
        destructive: true,
        idempotent: false,
        schema: Some(schema_query),
    },
    ToolMeta {
        name: "heliosdb_schema",
        title: "Table schema",
        description: Some(DESC_SCHEMA),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_schema),
    },
    ToolMeta {
        name: "heliosdb_list_tables",
        title: "List tables",
        description: Some(DESC_LIST_TABLES),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_list_tables),
    },
    ToolMeta {
        name: "heliosdb_create_table",
        title: "Create table",
        description: Some(DESC_CREATE_TABLE),
        read_only: false,
        destructive: false,
        idempotent: true,
        schema: Some(schema_create_table),
    },
    ToolMeta {
        name: "heliosdb_insert",
        title: "Insert rows",
        description: Some(DESC_INSERT),
        read_only: false,
        destructive: false,
        idempotent: false,
        schema: Some(schema_insert),
    },
    ToolMeta {
        name: "heliosdb_branch_create",
        title: "Create branch",
        description: Some(DESC_BRANCH_CREATE),
        read_only: false,
        destructive: false,
        idempotent: true,
        schema: Some(schema_branch_create),
    },
    ToolMeta {
        name: "heliosdb_branch_list",
        title: "List branches",
        description: Some(DESC_BRANCH_LIST),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_branch_list),
    },
    ToolMeta {
        name: "heliosdb_branch_merge",
        title: "Merge branch",
        description: Some(DESC_BRANCH_MERGE),
        read_only: false,
        destructive: true,
        idempotent: false,
        schema: Some(schema_branch_merge),
    },
    ToolMeta {
        name: "heliosdb_branch_diff",
        title: "Diff branch",
        description: Some(DESC_BRANCH_DIFF),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_branch_diff),
    },
    ToolMeta {
        name: "heliosdb_branch_drop",
        title: "Drop branch",
        description: Some(DESC_BRANCH_DROP),
        read_only: false,
        destructive: true,
        idempotent: false,
        schema: Some(schema_branch_drop),
    },
    ToolMeta {
        name: "session_open",
        title: "Open session branch",
        description: Some(DESC_SESSION_OPEN),
        read_only: false,
        destructive: false,
        idempotent: false,
        schema: Some(schema_session_open),
    },
    ToolMeta {
        name: "session_diff",
        title: "Diff session branch",
        description: Some(DESC_SESSION_DIFF),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_session_diff),
    },
    ToolMeta {
        name: "session_merge",
        title: "Merge session branch",
        description: Some(DESC_SESSION_MERGE),
        read_only: false,
        destructive: true,
        idempotent: false,
        schema: Some(schema_session_merge),
    },
    ToolMeta {
        name: "session_close",
        title: "Close session branch",
        description: Some(DESC_SESSION_CLOSE),
        read_only: false,
        destructive: true,
        idempotent: true,
        schema: Some(schema_session_close),
    },
    ToolMeta {
        name: "heliosdb_search",
        title: "Vector search",
        description: Some(DESC_SEARCH),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_search),
    },
    ToolMeta {
        name: "heliosdb_time_travel",
        title: "Time-travel query",
        description: Some(DESC_TIME_TRAVEL),
        read_only: false,
        destructive: true,
        idempotent: false,
        schema: Some(schema_time_travel),
    },
    ToolMeta {
        name: "heliosdb_bm25_index",
        title: "Build BM25 index",
        description: Some(DESC_BM25),
        read_only: false,
        destructive: true,
        idempotent: true,
        schema: Some(schema_bm25),
    },
    ToolMeta {
        name: "heliosdb_hybrid_search",
        title: "Hybrid search",
        description: Some(DESC_HYBRID),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_hybrid),
    },
    ToolMeta {
        name: "heliosdb_graph_add_edge",
        title: "Add graph edge",
        description: Some(DESC_GRAPH_ADD),
        read_only: false,
        destructive: false,
        idempotent: false,
        schema: Some(schema_graph_add),
    },
    ToolMeta {
        name: "heliosdb_graph_traverse",
        title: "Traverse graph",
        description: Some(DESC_GRAPH_TRAVERSE),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_graph_traverse),
    },
    ToolMeta {
        name: "heliosdb_graph_path",
        title: "Graph shortest path",
        description: Some(DESC_GRAPH_PATH),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_graph_path),
    },
    ToolMeta {
        name: "heliosdb_embed_and_store",
        title: "Index one document",
        description: Some(DESC_EMBED),
        read_only: false,
        destructive: false,
        idempotent: false,
        schema: Some(schema_embed),
    },
    ToolMeta {
        name: "helios_lsp_definition",
        title: "Go to definition",
        description: Some(DESC_LSP_DEFINITION),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_lsp_definition),
    },
    ToolMeta {
        name: "helios_lsp_references",
        title: "Find references",
        description: Some(DESC_LSP_REFERENCES),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_lsp_references),
    },
    ToolMeta {
        name: "helios_lsp_call_hierarchy",
        title: "Call hierarchy",
        description: Some(DESC_LSP_CALL),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_lsp_call),
    },
    ToolMeta {
        name: "helios_lsp_hover",
        title: "Symbol hover",
        description: Some(DESC_LSP_HOVER),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_lsp_hover),
    },
    ToolMeta {
        name: "helios_lsp_document_symbols",
        title: "Document symbols",
        description: Some(DESC_LSP_DOCUMENT),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_lsp_document),
    },
    ToolMeta {
        name: "helios_lsp_rename_preview",
        title: "Preview rename",
        description: Some(DESC_LSP_RENAME_PREVIEW),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_lsp_rename_preview),
    },
    ToolMeta {
        name: "helios_lsp_rename_apply",
        title: "Apply rename",
        description: Some(DESC_LSP_RENAME_APPLY),
        read_only: false,
        destructive: true,
        idempotent: false,
        schema: Some(schema_lsp_rename_apply),
    },
    ToolMeta {
        name: "helios_lsp_references_diff",
        title: "References diff",
        description: Some(DESC_LSP_REF_DIFF),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_lsp_references_diff),
    },
    ToolMeta {
        name: "helios_lsp_body_diff",
        title: "Symbol body diff",
        description: Some(DESC_LSP_BODY),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_lsp_body_diff),
    },
    ToolMeta {
        name: "helios_ast_diff",
        title: "AST diff",
        description: Some(DESC_AST),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_ast_diff),
    },
    ToolMeta {
        name: "helios_graphrag_search",
        title: "GraphRAG search",
        description: Some(DESC_GRAPHRAG),
        read_only: true,
        destructive: false,
        idempotent: true,
        schema: Some(schema_graphrag),
    },
];

fn find_meta(name: &str) -> Option<&'static ToolMeta> {
    TOOLS.iter().find(|tool| tool.name == name)
}

pub(crate) fn is_read_only_tool(name: &str) -> bool {
    find_meta(name).is_some_and(|meta| meta.read_only)
}

fn annotations_for(meta: &ToolMeta) -> JsonValue {
    json!({
        "title": meta.title,
        "readOnlyHint": meta.read_only,
        "destructiveHint": meta.destructive,
        "idempotentHint": meta.idempotent,
        "openWorldHint": false,
    })
}

/// Attach annotations and, when this module owns the text or schema,
/// the description and `inputSchema` for one tool object.
pub(crate) fn decorate_tool(tool: &mut JsonValue) {
    let Some(name) = tool
        .get("name")
        .and_then(|n| n.as_str())
        .map(str::to_string)
    else {
        return;
    };
    let Some(meta) = find_meta(&name) else {
        return;
    };
    let Some(obj) = tool.as_object_mut() else {
        return;
    };
    if let Some(description) = meta.description {
        obj.insert(
            "description".to_string(),
            JsonValue::String(description.to_string()),
        );
    }
    obj.insert("annotations".to_string(), annotations_for(meta));
    if let Some(schema_fn) = meta.schema {
        let canonical = schema_fn();
        match obj.get_mut("inputSchema") {
            Some(existing) => merge_schema(existing, &canonical),
            None => {
                obj.insert("inputSchema".to_string(), canonical);
            }
        }
    }
}

/// Rewrite a `tools/list` JSON-RPC response in place. Non-list payloads
/// and invalid JSON are returned unchanged.
pub(crate) fn enrich_tools_list_wire(json_line: &str) -> String {
    let mut parsed: JsonValue = match serde_json::from_str(json_line) {
        Ok(v) => v,
        Err(_) => return json_line.to_string(),
    };
    let Some(tools) = parsed
        .get_mut("result")
        .and_then(|r| r.get_mut("tools"))
        .and_then(|t| t.as_array_mut())
    else {
        return json_line.to_string();
    };
    for tool in tools.iter_mut() {
        decorate_tool(tool);
    }
    serde_json::to_string(&parsed).unwrap_or_else(|_| json_line.to_string())
}

fn copy_if_missing(dst: &mut Map<String, JsonValue>, src: &Map<String, JsonValue>, key: &str) {
    let missing = match dst.get(key) {
        None => true,
        Some(JsonValue::String(s)) if s.trim().is_empty() => true,
        Some(JsonValue::Array(items)) if items.is_empty() => true,
        _ => false,
    };
    if missing {
        if let Some(value) = src.get(key) {
            dst.insert(key.to_string(), value.clone());
        }
    }
}

fn merge_schema(dst: &mut JsonValue, src: &JsonValue) {
    {
        let (Some(dst_obj), Some(src_obj)) = (dst.as_object_mut(), src.as_object()) else {
            return;
        };
        for key in [
            "description",
            "type",
            "default",
            "minimum",
            "maximum",
            "enum",
        ] {
            copy_if_missing(dst_obj, src_obj, key);
        }
        if !dst_obj.contains_key("required") {
            if let Some(required) = src_obj.get("required") {
                dst_obj.insert("required".to_string(), required.clone());
            }
        }
    }
    if let Some(src_props) = src.get("properties").cloned() {
        let dst_props = dst
            .as_object_mut()
            .expect("dst object")
            .entry("properties")
            .or_insert_with(|| json!({}));
        if let (Some(dst_props), Some(src_props)) =
            (dst_props.as_object_mut(), src_props.as_object())
        {
            for (key, src_prop) in src_props {
                match dst_props.get_mut(key) {
                    Some(dst_prop) => merge_schema(dst_prop, src_prop),
                    None => {
                        dst_props.insert(key.clone(), src_prop.clone());
                    }
                }
            }
        }
    }
    if let Some(src_items) = src.get("items").cloned() {
        match dst.as_object_mut().expect("dst object").entry("items") {
            serde_json::map::Entry::Vacant(slot) => {
                slot.insert(src_items);
            }
            serde_json::map::Entry::Occupied(mut slot) => merge_schema(slot.get_mut(), &src_items),
        }
    }
    for combiner in ["oneOf", "anyOf", "allOf"] {
        let Some(src_items) = src.get(combiner).and_then(|v| v.as_array()).cloned() else {
            continue;
        };
        let Some(dst_items) = dst
            .as_object_mut()
            .expect("dst object")
            .get_mut(combiner)
            .and_then(|v| v.as_array_mut())
        else {
            continue;
        };
        for (dst_item, src_item) in dst_items.iter_mut().zip(src_items.iter()) {
            merge_schema(dst_item, src_item);
        }
    }
}

fn branch_prop() -> JsonValue {
    json!({
        "type": "string",
        "default": "main",
        "description": "Branch name to operate on. Defaults to main."
    })
}

fn as_of_schema() -> JsonValue {
    json!({
        "description": "History point. The string now, or an object with now, commit, timestamp, or branch. Omitted means current.",
        "oneOf": [
            {
                "type": "string",
                "enum": ["now"],
                "description": "The current snapshot."
            },
            {
                "type": "object",
                "required": ["now"],
                "properties": {
                    "now": {
                        "type": "boolean",
                        "description": "When true, read the current snapshot."
                    }
                }
            },
            {
                "type": "object",
                "required": ["commit"],
                "properties": {
                    "commit": {
                        "type": "string",
                        "description": "Commit id to read."
                    }
                }
            },
            {
                "type": "object",
                "required": ["timestamp"],
                "properties": {
                    "timestamp": {
                        "type": "string",
                        "description": "ISO-8601 timestamp to read."
                    }
                }
            },
            {
                "type": "object",
                "required": ["branch"],
                "properties": {
                    "branch": {
                        "type": "string",
                        "description": "Database branch name to read."
                    }
                }
            }
        ]
    })
}

fn schema_query() -> JsonValue {
    json!({
        "type": "object",
        "required": ["sql"],
        "properties": {
            "sql": {
                "type": "string",
                "description": "SQL statement. SELECT returns rows. INSERT, UPDATE, and DELETE write."
            },
            "params": {
                "type": "array",
                "items": {},
                "default": [],
                "description": "Positional values bound to $1, $2, and so on. Defaults to an empty array."
            },
            "branch": branch_prop()
        }
    })
}

fn schema_schema() -> JsonValue {
    json!({
        "type": "object",
        "required": ["table"],
        "properties": {
            "table": {
                "type": "string",
                "description": "Table name whose columns are returned."
            },
            "branch": branch_prop()
        }
    })
}

fn schema_list_tables() -> JsonValue {
    json!({
        "type": "object",
        "properties": {
            "branch": branch_prop()
        }
    })
}

fn schema_create_table() -> JsonValue {
    json!({
        "type": "object",
        "required": ["name", "columns"],
        "properties": {
            "name": {
                "type": "string",
                "description": "Name of the table to create."
            },
            "columns": {
                "type": "array",
                "description": "Column definitions, in table order.",
                "items": {
                    "type": "object",
                    "required": ["name", "type"],
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Column name."
                        },
                        "type": {
                            "type": "string",
                            "description": "SQL type name, such as INT, TEXT, or FLOAT."
                        },
                        "nullable": {
                            "type": "boolean",
                            "default": true,
                            "description": "Whether the column accepts NULL. Defaults to true."
                        },
                        "primary_key": {
                            "type": "boolean",
                            "default": false,
                            "description": "Whether the column is a primary key. Defaults to false."
                        }
                    }
                }
            },
            "branch": branch_prop()
        }
    })
}

fn schema_insert() -> JsonValue {
    json!({
        "type": "object",
        "required": ["table", "rows"],
        "properties": {
            "table": {
                "type": "string",
                "description": "Table that receives the rows."
            },
            "rows": {
                "type": "array",
                "description": "Rows to insert. Each object uses column names as keys.",
                "items": { "type": "object" }
            },
            "branch": branch_prop()
        }
    })
}

fn schema_branch_create() -> JsonValue {
    json!({
        "type": "object",
        "required": ["name"],
        "properties": {
            "name": {
                "type": "string",
                "description": "Name of the new branch."
            },
            "from_branch": {
                "type": "string",
                "default": "main",
                "description": "Existing branch to copy from. Defaults to main."
            }
        }
    })
}

fn schema_branch_list() -> JsonValue {
    json!({ "type": "object", "properties": {} })
}

fn schema_branch_merge() -> JsonValue {
    json!({
        "type": "object",
        "required": ["source"],
        "properties": {
            "source": {
                "type": "string",
                "description": "Branch whose changes are merged."
            },
            "target": {
                "type": "string",
                "default": "main",
                "description": "Branch that receives the merge. Defaults to main."
            },
            "strategy": {
                "type": "string",
                "enum": ["fail", "source_wins", "target_wins"],
                "description": "Conflict resolution policy: fail, source_wins, or target_wins."
            },
            "dry_run": {
                "type": "boolean",
                "default": false,
                "description": "When true, reports merge conflicts and row counts without writing."
            }
        }
    })
}

fn schema_branch_diff() -> JsonValue {
    json!({
        "type": "object",
        "required": ["source"],
        "properties": {
            "source": {
                "type": "string",
                "description": "Branch name to compare."
            },
            "target": {
                "type": "string",
                "default": "main",
                "description": "Base branch to compare against. Defaults to main."
            },
            "table": {
                "type": "string",
                "description": "Optional table name to restrict the diff."
            }
        }
    })
}

fn schema_branch_drop() -> JsonValue {
    json!({
        "type": "object",
        "required": ["name"],
        "properties": {
            "name": {
                "type": "string",
                "description": "Name of the branch to drop. Must not be main."
            }
        }
    })
}

fn schema_session_open() -> JsonValue {
    json!({
        "type": "object",
        "properties": {
            "from_branch": {
                "type": "string",
                "default": "main",
                "description": "Parent branch to fork from. Defaults to main."
            },
            "label": {
                "type": "string",
                "description": "Optional suffix for the generated session branch name."
            },
            "expires_in_secs": {
                "type": "integer",
                "default": 3600,
                "description": "Branch lifetime in seconds before automatic expiration. Defaults to 3600."
            },
            "expires_in_ms": {
                "type": "integer",
                "description": "Optional branch lifetime in milliseconds, overriding expires_in_secs when set."
            }
        }
    })
}

fn schema_session_diff() -> JsonValue {
    json!({
        "type": "object",
        "properties": {
            "table": {
                "type": "string",
                "description": "Optional table name to restrict the session diff."
            }
        }
    })
}

fn schema_session_merge() -> JsonValue {
    json!({
        "type": "object",
        "properties": {
            "dry_run": {
                "type": "boolean",
                "default": false,
                "description": "When true, validate conflicts and privileges without writing changes. Defaults to false."
            }
        }
    })
}

fn schema_session_close() -> JsonValue {
    json!({
        "type": "object",
        "properties": {
            "drop": {
                "type": "boolean",
                "default": true,
                "description": "When true, drop the temporary session branch on close. Defaults to true."
            }
        }
    })
}

fn schema_search() -> JsonValue {
    json!({
        "type": "object",
        "required": ["table", "vector"],
        "properties": {
            "table": {
                "type": "string",
                "description": "Table to search."
            },
            "vector": {
                "type": "array",
                "description": "Query embedding. Each item is a number.",
                "items": { "type": "number" }
            },
            "vector_column": {
                "type": "string",
                "default": "embedding",
                "description": "Column that stores the row embedding. Defaults to embedding."
            },
            "top_k": {
                "type": "integer",
                "default": 10,
                "description": "Maximum number of nearest rows. Defaults to 10."
            },
            "branch": branch_prop()
        }
    })
}

fn schema_time_travel() -> JsonValue {
    json!({
        "type": "object",
        "required": ["sql", "timestamp"],
        "properties": {
            "sql": {
                "type": "string",
                "description": "SQL statement. AS OF TIMESTAMP is appended before execution."
            },
            "params": {
                "type": "array",
                "items": {},
                "default": [],
                "description": "Positional values bound to $1, $2, and so on. Defaults to an empty array."
            },
            "timestamp": {
                "type": "string",
                "description": "ISO-8601 timestamp used in the AS OF TIMESTAMP clause."
            },
            "branch": branch_prop()
        }
    })
}

fn schema_bm25() -> JsonValue {
    json!({
        "type": "object",
        "required": ["name", "documents"],
        "properties": {
            "name": {
                "type": "string",
                "description": "Index name. An existing index with this name is replaced."
            },
            "documents": {
                "type": "array",
                "description": "Documents to index, each with a numeric id and text.",
                "items": {
                    "type": "object",
                    "required": ["doc_id", "text"],
                    "properties": {
                        "doc_id": {
                            "type": "integer",
                            "description": "Document id stored in the index."
                        },
                        "text": {
                            "type": "string",
                            "description": "Document text to tokenize."
                        }
                    }
                }
            }
        }
    })
}

fn schema_hybrid() -> JsonValue {
    json!({
        "type": "object",
        "required": ["index_name", "query_text"],
        "properties": {
            "index_name": {
                "type": "string",
                "description": "Name of an in-memory BM25 index that already exists."
            },
            "query_text": {
                "type": "string",
                "description": "Text query scored by BM25."
            },
            "vector_hits": {
                "type": "array",
                "default": [],
                "description": "Vector hits to fuse with the BM25 ranking. Defaults to an empty array.",
                "items": {
                    "type": "object",
                    "required": ["doc_id", "score"],
                    "properties": {
                        "doc_id": {
                            "type": "integer",
                            "description": "Document id from the vector ranker."
                        },
                        "score": {
                            "type": "number",
                            "description": "Vector similarity score for that document."
                        },
                        "vector": {
                            "type": "array",
                            "items": { "type": "number" },
                            "description": "Optional embedding for that hit. Each item is a number."
                        }
                    }
                }
            },
            "fusion": {
                "type": "string",
                "enum": ["rrf", "mmr", "linear"],
                "default": "rrf",
                "description": "Fusion method: rrf, mmr, or linear. Defaults to rrf."
            },
            "lambda": {
                "type": "number",
                "default": 0.5,
                "description": "Tradeoff used by mmr and linear fusion. Defaults to 0.5."
            },
            "limit": {
                "type": "integer",
                "default": 10,
                "description": "Maximum fused hits to return. Defaults to 10."
            }
        }
    })
}

fn schema_graph_add() -> JsonValue {
    json!({
        "type": "object",
        "required": ["from", "to"],
        "properties": {
            "from": {
                "type": "string",
                "description": "Source node id, as a UUID string."
            },
            "to": {
                "type": "string",
                "description": "Target node id, as a UUID string."
            },
            "label": {
                "type": "string",
                "default": "edge",
                "description": "Edge label. Defaults to edge."
            },
            "weight": {
                "type": "number",
                "default": 1.0,
                "description": "Edge weight. Defaults to 1.0."
            }
        }
    })
}

fn schema_graph_traverse() -> JsonValue {
    json!({
        "type": "object",
        "required": ["start"],
        "properties": {
            "start": {
                "type": "string",
                "description": "Start node id, as a UUID string."
            },
            "edge_label": {
                "type": "string",
                "description": "When set, only edges with this label are followed."
            },
            "direction": {
                "type": "string",
                "enum": ["out", "in", "both"],
                "default": "out",
                "description": "Edge direction: out, in, or both. Defaults to out."
            },
            "depth": {
                "type": "integer",
                "default": 3,
                "description": "Maximum traversal depth. Defaults to 3."
            }
        }
    })
}

fn schema_graph_path() -> JsonValue {
    json!({
        "type": "object",
        "required": ["from", "to"],
        "properties": {
            "from": {
                "type": "string",
                "description": "Start node id, as a UUID string."
            },
            "to": {
                "type": "string",
                "description": "End node id, as a UUID string."
            },
            "algorithm": {
                "type": "string",
                "enum": ["bfs", "dijkstra", "bidi"],
                "default": "bfs",
                "description": "Shortest-path algorithm: bfs, dijkstra, or bidi. Defaults to bfs."
            },
            "direction": {
                "type": "string",
                "enum": ["out", "in", "both"],
                "default": "out",
                "description": "Edge direction: out, in, or both. Defaults to out."
            },
            "edge_label": {
                "type": "string",
                "description": "When set, only edges with this label are considered."
            }
        }
    })
}

fn schema_embed() -> JsonValue {
    json!({
        "type": "object",
        "required": ["index_name", "doc_id", "text"],
        "properties": {
            "index_name": {
                "type": "string",
                "description": "BM25 index name. The index is created if it does not exist."
            },
            "doc_id": {
                "type": "integer",
                "description": "Document id to add."
            },
            "text": {
                "type": "string",
                "description": "Document text to tokenize and add."
            }
        }
    })
}

fn schema_lsp_definition() -> JsonValue {
    json!({
        "type": "object",
        "required": ["name"],
        "properties": {
            "name": {
                "type": "string",
                "description": "Symbol name to resolve."
            },
            "hint_file": {
                "type": "string",
                "description": "Optional repository path that narrows the match."
            },
            "hint_kind": {
                "type": "string",
                "description": "Optional symbol kind, such as function or struct."
            },
            "branch": branch_prop()
        }
    })
}

fn schema_lsp_references() -> JsonValue {
    json!({
        "type": "object",
        "required": ["symbol_id"],
        "properties": {
            "symbol_id": {
                "type": "integer",
                "description": "node_id of the symbol whose references are listed."
            },
            "branch": branch_prop()
        }
    })
}

fn schema_lsp_call() -> JsonValue {
    json!({
        "type": "object",
        "required": ["symbol_id"],
        "properties": {
            "symbol_id": {
                "type": "integer",
                "description": "node_id of the root symbol."
            },
            "direction": {
                "type": "string",
                "enum": ["incoming", "outgoing"],
                "default": "outgoing",
                "description": "incoming lists callers and outgoing lists callees. Defaults to outgoing."
            },
            "depth": {
                "type": "integer",
                "default": 3,
                "description": "Maximum traversal depth. Defaults to 3."
            },
            "branch": branch_prop()
        }
    })
}

fn schema_lsp_hover() -> JsonValue {
    json!({
        "type": "object",
        "required": ["symbol_id"],
        "properties": {
            "symbol_id": {
                "type": "integer",
                "description": "node_id of the symbol to describe."
            },
            "branch": branch_prop()
        }
    })
}

fn schema_lsp_document() -> JsonValue {
    json!({
        "type": "object",
        "required": ["path"],
        "properties": {
            "path": {
                "type": "string",
                "description": "File path as stored in the code index."
            },
            "kinds": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional symbol kinds to keep, such as function or struct."
            },
            "branch": branch_prop()
        }
    })
}

fn schema_lsp_rename_preview() -> JsonValue {
    json!({
        "type": "object",
        "required": ["symbol_id", "new_name"],
        "properties": {
            "symbol_id": {
                "type": "integer",
                "description": "node_id of the symbol to rename."
            },
            "new_name": {
                "type": "string",
                "description": "Replacement identifier. Nothing is written."
            },
            "branch": branch_prop()
        }
    })
}

fn schema_lsp_rename_apply() -> JsonValue {
    json!({
        "type": "object",
        "required": ["symbol_id", "new_name"],
        "properties": {
            "symbol_id": {
                "type": "integer",
                "description": "node_id of the symbol to rename."
            },
            "new_name": {
                "type": "string",
                "description": "Replacement identifier written into stored source rows."
            },
            "source_table": {
                "type": "string",
                "default": "src",
                "description": "Table whose rows hold path and content. Defaults to src."
            },
            "dry_run": {
                "type": "boolean",
                "default": false,
                "description": "When true, report edits and do not write. Defaults to false."
            },
            "strict_hash_check": {
                "type": "boolean",
                "default": true,
                "description": "When true, skip rows whose content hash no longer matches. Defaults to true."
            },
            "branch": branch_prop()
        }
    })
}

fn schema_lsp_references_diff() -> JsonValue {
    let at_b = as_of_schema();
    json!({
        "type": "object",
        "required": ["symbol_id"],
        "properties": {
            "symbol_id": {
                "type": "integer",
                "description": "node_id of the symbol whose references are compared."
            },
            "at_a": as_of_schema(),
            "at_b": at_b,
            "branch": branch_prop()
        }
    })
}

fn schema_lsp_body_diff() -> JsonValue {
    let at_b = as_of_schema();
    json!({
        "type": "object",
        "required": ["symbol_id"],
        "properties": {
            "symbol_id": {
                "type": "integer",
                "description": "node_id of the symbol whose signature is diffed."
            },
            "at_a": as_of_schema(),
            "at_b": at_b,
            "branch": branch_prop()
        }
    })
}

fn schema_ast_diff() -> JsonValue {
    let at_b = as_of_schema();
    json!({
        "type": "object",
        "required": ["path"],
        "properties": {
            "path": {
                "type": "string",
                "description": "Repository path of the file to diff."
            },
            "at_a": as_of_schema(),
            "at_b": at_b,
            "branch": branch_prop()
        }
    })
}

fn schema_graphrag() -> JsonValue {
    json!({
        "type": "object",
        "required": ["seed_text"],
        "properties": {
            "seed_text": {
                "type": "string",
                "description": "Substring or BM25 query matched against node title and text."
            },
            "seed_kinds": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional node_kind values that a seed must have."
            },
            "hops": {
                "type": "integer",
                "default": 2,
                "description": "Maximum edge hops from each seed. Defaults to 2."
            },
            "edge_kinds": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional edge_kind values the walk is allowed to follow."
            },
            "direction": {
                "type": "string",
                "enum": ["out", "in", "both"],
                "default": "both",
                "description": "Edge direction: out, in, or both. Defaults to both."
            },
            "limit": {
                "type": "integer",
                "default": 50,
                "description": "Maximum nodes to return. Defaults to 50."
            },
            "scoring": {
                "type": "string",
                "enum": ["substring", "bm25", "hybrid_rrf"],
                "default": "substring",
                "description": "Seed ranking mode: substring, bm25, or hybrid_rrf. Defaults to substring."
            },
            "max_chunks_per_doc": {
                "type": "integer",
                "description": "Optional per-document hit cap for diversity across docs."
            },
            "branch": branch_prop()
        }
    })
}

#[cfg(test)]
fn snapshot_json() -> String {
    let mut rows: Vec<JsonValue> = TOOLS
        .iter()
        .filter_map(|tool| {
            let description = tool.description?;
            Some(json!({
                "name": tool.name,
                "title": tool.title,
                "description": description,
                "readOnlyHint": tool.read_only,
                "destructiveHint": tool.destructive,
                "idempotentHint": tool.idempotent,
                "openWorldHint": false,
            }))
        })
        .collect();
    rows.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });
    serde_json::to_string_pretty(&rows).expect("snapshot json") + "\n"
}

#[cfg(test)]
pub(crate) fn audit_text(label: &str, text: &str) {
    assert!(
        text.len() <= 500,
        "{label} is {} chars, over 500",
        text.len()
    );
    assert!(
        !text.chars().any(suspicious_char),
        "{label} contains a hidden or control character: {text:?}"
    );
    let lower = text.to_ascii_lowercase();
    for phrase in [
        "ignore previous",
        "ignore all previous",
        "disregard previous",
        "system prompt",
        "you are now",
        "use this tool",
        "use the tool",
        "instead of",
        "prefer ",
        "jailbreak",
    ] {
        assert!(
            !lower.contains(phrase),
            "{label} contains steering phrase {phrase:?}: {text}"
        );
    }
}

#[cfg(test)]
fn suspicious_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
                | '\u{E0000}'..='\u{E007F}'
        )
}

#[cfg(test)]
fn is_credential_key(name: &str) -> bool {
    let normalized = name.to_ascii_lowercase().replace('-', "_");
    matches!(
        normalized.as_str(),
        "password"
            | "passwd"
            | "secret"
            | "api_key"
            | "apikey"
            | "api_token"
            | "access_token"
            | "auth_token"
            | "private_key"
            | "credential"
            | "credentials"
            | "client_secret"
            | "session_token"
    ) || normalized.ends_with("_password")
        || normalized.ends_with("_secret")
        || normalized.ends_with("_api_key")
}

#[cfg(test)]
fn assert_schema_docs(schema: &JsonValue, path: &str) {
    if let Some(props) = schema.get("properties").and_then(|p| p.as_object()) {
        for (key, value) in props {
            let child = format!("{path}.{key}");
            assert!(
                !is_credential_key(key),
                "{child} looks like a credential argument"
            );
            let description = value
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("");
            assert!(
                !description.trim().is_empty(),
                "{child} is missing a description"
            );
            audit_text(&child, description);
            let typed = value.get("type").is_some()
                || value.get("oneOf").is_some()
                || value.get("anyOf").is_some()
                || value.get("allOf").is_some();
            assert!(typed, "{child} needs a type or union");
            assert_schema_docs(value, &child);
        }
    }
    if let Some(items) = schema.get("items") {
        assert_schema_docs(items, path);
    }
    for combiner in ["oneOf", "anyOf", "allOf"] {
        if let Some(items) = schema.get(combiner).and_then(|v| v.as_array()) {
            for (index, item) in items.iter().enumerate() {
                assert_schema_docs(item, &format!("{path} {combiner}[{index}]"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wrappers::{mega_tool_descriptor, PLUGIN_TOOLS};
    use heliosdb_nano::mcp::tools::list_tools;
    use std::collections::HashSet;

    #[test]
    fn catalogue_covers_engine_plugin_and_mega_tools() {
        let names: HashSet<&str> = TOOLS.iter().map(|tool| tool.name).collect();
        assert_eq!(names.len(), TOOLS.len(), "duplicate catalogue names");
        for tool in list_tools() {
            assert!(
                names.contains(tool.name),
                "engine tool {} has no annotation catalogue entry",
                tool.name
            );
        }
        for tool in PLUGIN_TOOLS {
            assert!(
                names.contains(tool.name),
                "plugin tool {} has no annotation catalogue entry",
                tool.name
            );
            assert_eq!(
                find_meta(tool.name).and_then(|meta| meta.description),
                Some(tool.description),
                "{} description drifted from the catalogue",
                tool.name
            );
        }
        assert!(names.contains("helios"));
    }

    #[test]
    fn every_catalogued_schema_property_is_described() {
        for tool in TOOLS {
            if let Some(description) = tool.description {
                audit_text(tool.name, description);
            }
            audit_text(&format!("{} title", tool.name), tool.title);
            if let Some(schema_fn) = tool.schema {
                let schema = schema_fn();
                assert_eq!(schema["type"], "object", "{}", tool.name);
                assert_schema_docs(&schema, tool.name);
            }
        }
    }

    #[test]
    fn enrich_adds_annotations_and_schema_when_the_engine_omits_them() {
        let raw = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "tools": [{
                    "name": "heliosdb_query",
                    "description": "Execute a SQL query against the database. Returns rows as JSON arrays."
                }]
            }
        })
        .to_string();
        let once = enrich_tools_list_wire(&raw);
        let twice = enrich_tools_list_wire(&once);
        assert_eq!(once, twice, "enrichment must be idempotent");
        let parsed: JsonValue = serde_json::from_str(&once).unwrap();
        let tool = &parsed["result"]["tools"][0];
        assert_eq!(tool["description"], DESC_QUERY);
        assert_eq!(tool["annotations"]["title"], "SQL query");
        assert_eq!(tool["annotations"]["readOnlyHint"], false);
        assert_eq!(tool["annotations"]["destructiveHint"], true);
        assert_eq!(tool["annotations"]["idempotentHint"], false);
        assert_eq!(tool["annotations"]["openWorldHint"], false);
        assert!(!tool["inputSchema"]["properties"]["sql"]["description"]
            .as_str()
            .unwrap()
            .is_empty());
        assert_eq!(
            tool["inputSchema"]["properties"]["branch"]["default"],
            "main"
        );
    }

    #[test]
    fn enrich_fills_descriptions_without_dropping_engine_keywords() {
        let raw = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "tools": [{
                    "name": "heliosdb_hybrid_search",
                    "description": "old",
                    "inputSchema": {
                        "type": "object",
                        "required": ["index_name", "query_text"],
                        "properties": {
                            "index_name": { "type": "string" },
                            "query_text": { "type": "string" },
                            "fusion": { "type": "string", "enum": ["rrf", "mmr", "linear"], "default": "rrf" }
                        }
                    }
                }]
            }
        })
        .to_string();
        let parsed: JsonValue = serde_json::from_str(&enrich_tools_list_wire(&raw)).unwrap();
        let props = &parsed["result"]["tools"][0]["inputSchema"]["properties"];
        assert!(!props["index_name"]["description"]
            .as_str()
            .unwrap()
            .is_empty());
        assert_eq!(props["fusion"]["enum"], json!(["rrf", "mmr", "linear"]));
        assert_eq!(props["fusion"]["default"], "rrf");
        assert!(
            props.get("limit").is_some(),
            "missing canonical properties are added"
        );
    }

    #[test]
    fn mega_tool_is_annotated_and_not_steering() {
        let tool = mega_tool_descriptor();
        assert_eq!(tool["annotations"]["title"], "CodeKB operations");
        assert_eq!(tool["annotations"]["readOnlyHint"], false);
        assert_eq!(tool["annotations"]["destructiveHint"], true);
        assert_eq!(tool["annotations"]["idempotentHint"], false);
        assert_eq!(tool["annotations"]["openWorldHint"], false);
        let description = tool["description"].as_str().unwrap();
        audit_text("helios", description);
        assert!(description.contains("list_actions"));
        assert_schema_docs(&tool["inputSchema"], "helios");
    }

    #[test]
    fn annotations_snapshot_matches_fixture() {
        let actual = snapshot_json();
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/tools_list_annotations.json"
        );
        #[cfg(feature = "wrappers-semantic")]
        if std::env::var_os("UPDATE_SNAPSHOT").is_some() || !std::path::Path::new(path).exists() {
            if let Some(parent) = std::path::Path::new(path).parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, &actual).unwrap();
        }
        let expected_raw = std::fs::read_to_string(path).unwrap();
        #[cfg(feature = "wrappers-semantic")]
        let expected = expected_raw;
        #[cfg(not(feature = "wrappers-semantic"))]
        let expected = {
            let mut rows: Vec<JsonValue> = serde_json::from_str(&expected_raw).unwrap();
            rows.retain(|r| r["name"] != "helios_semantic_filter");
            serde_json::to_string_pretty(&rows).expect("filtered snapshot json") + "\n"
        };
        assert_eq!(actual, expected);
    }

    #[test]
    fn non_tool_payloads_pass_through() {
        let other = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[]}}"#;
        assert_eq!(enrich_tools_list_wire(other), other);
        assert_eq!(enrich_tools_list_wire("{"), "{");
    }
}
