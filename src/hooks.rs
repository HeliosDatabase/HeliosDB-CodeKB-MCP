//! Native Rust agent lifecycle hooks (`SessionStart`, `UserPromptSubmit`,
//! `PreToolUse`, `PostToolUse`, `PreCompact`, `Stop`) for Claude Code, Codex,
//! and Gemini CLI.
//!
//! Design properties:
//! - **Zero RocksDB lock contention**: reads/writes only the file-backed
//!   [`ContextStore`], never opening HeliosDB-Nano.
//! - **Fail-open**: malformed JSON, missing fields, IO errors, or lock
//!   contention never block the host agent; hooks emit a single stderr note
//!   and exit `0` with an allow/empty reply.
//! - **Host-native output schemas**: `PostToolUse` replacements preserve
//!   each host's exact response schema so the model always sees them.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value as JsonValue};

use crate::ctx_chunk::{
    cap_utf8_bytes, chunk_text, select_chunks_budgeted, shape_digest, ChunkKind, OUTPUT_CAP_BYTES,
    REPLACE_CHUNK_BYTES, REPLACE_EXCERPT_BYTES, REPLACE_TRIGGER_BYTES,
};
use crate::ctx_store::{ContextStore, NewJournalEvent, StoreSourceReq, HOOK_LOCK_TIMEOUT_MS};
use crate::session_memory;

/// Supported coding-agent hook adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookAgent {
    ClaudeCode,
    Codex,
    Gemini,
}

impl HookAgent {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude-code" | "claude" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "gemini" | "gemini-cli" => Ok(Self::Gemini),
            other => Err(format!(
                "unsupported hook agent `{other}` (expected claude-code|codex|gemini)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
        }
    }

    pub const fn default_tool_prefix(self) -> &'static str {
        match self {
            Self::ClaudeCode => "mcp__heliosdb-codekb__",
            Self::Codex => "mcp__heliosdb_codekb__",
            Self::Gemini => "mcp_heliosdb-codekb_",
        }
    }

    const fn supports_replace(self) -> bool {
        matches!(self, Self::ClaudeCode | Self::Gemini)
    }

    const fn supports_dump_replace(self) -> bool {
        matches!(self, Self::ClaudeCode)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookEventKind {
    SessionStart,
    UserPromptSubmit,
    PreToolUse,
    PostToolUse,
    PreCompact,
    Stop,
}

struct CanonicalEvent {
    kind: HookEventKind,
    agent: HookAgent,
    session_id: String,
    cwd: String,
    source: Option<String>,
    prompt: Option<String>,
    tool_name: String,
    canonical_tool: String,
    tool_input: JsonValue,
    tool_response: Option<JsonValue>,
    result_text: String,
    result_bytes: usize,
    is_error: bool,
    keep_raw: bool,
}

enum Decision {
    Allow,
    Hint(String),
    Deny(String),
    Replace(String),
}

/// CLI entrypoint for `heliosdb-codekb-mcp hook --agent <id>`.
/// Always exits `0` (fail-open).
pub fn run_hook_cli(
    agent_str: &str,
    tool_prefix_override: Option<&str>,
    context_dir_override: Option<&Path>,
) {
    let agent = match HookAgent::parse(agent_str) {
        Ok(a) => a,
        Err(e) => {
            let _ = writeln!(io::stderr(), "codekb hook: {e}");
            return;
        }
    };

    if let Some(dir) = context_dir_override {
        std::env::set_var("HELIOS_CONTEXT_DIR", dir);
    }

    let env_prefix = std::env::var("CODEKB_TOOL_PREFIX").ok();
    let prefix = tool_prefix_override
        .filter(|s| !s.is_empty())
        .or_else(|| env_prefix.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| agent.default_tool_prefix());

    let mut raw_input = String::new();
    if let Err(e) = io::stdin().read_to_string(&mut raw_input) {
        let _ = writeln!(io::stderr(), "codekb hook: stdin read failed: {e}");
        return;
    }

    let output = handle_hook_json(agent, &raw_input, prefix);
    if !output.is_empty() {
        let mut stdout = io::stdout();
        let _ = stdout.write_all(output.as_bytes());
        let _ = stdout.flush();
    }
}

/// Pure JSON-in -> JSON-out hook dispatcher (unit-testable without spawning).
pub fn handle_hook_json(agent: HookAgent, raw_json: &str, tool_prefix: &str) -> String {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let parsed: JsonValue = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(io::stderr(), "codekb hook: invalid JSON payload: {e}");
            return String::new();
        }
    };

    let Some(ev) = decode_event(agent, &parsed, tool_prefix) else {
        return String::new();
    };

    if ev.kind == HookEventKind::Stop {
        return String::new();
    }

    let cwd_path = if ev.cwd.trim().is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        PathBuf::from(&ev.cwd)
    };
    let store = match ContextStore::open_for_workspace(&cwd_path) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(io::stderr(), "codekb hook: open context store failed: {e}");
            return String::new();
        }
    };

    let decision = match ev.kind {
        HookEventKind::SessionStart => handle_session_start(&ev, &store, tool_prefix),
        HookEventKind::PreCompact => handle_pre_compact(&ev, &store),
        HookEventKind::UserPromptSubmit => handle_user_prompt(&ev, &store, &cwd_path, tool_prefix),
        HookEventKind::PreToolUse => handle_pre_tool_use(&ev, &cwd_path, tool_prefix),
        HookEventKind::PostToolUse => handle_post_tool_use(&ev, &store, &cwd_path, tool_prefix),
        HookEventKind::Stop => Decision::Allow,
    };

    encode_decision(&ev, decision)
}

// ---------------------------------------------------------------------------
// Decode per host adapter
// ---------------------------------------------------------------------------

fn decode_event(agent: HookAgent, raw: &JsonValue, tool_prefix: &str) -> Option<CanonicalEvent> {
    let obj = raw.as_object()?;
    let native_ev = obj.get("hook_event_name").and_then(|v| v.as_str())?;

    let (kind, is_failure_event) = match agent {
        HookAgent::ClaudeCode => match native_ev {
            "SessionStart" => (HookEventKind::SessionStart, false),
            "UserPromptSubmit" => (HookEventKind::UserPromptSubmit, false),
            "PreToolUse" => (HookEventKind::PreToolUse, false),
            "PostToolUse" => (HookEventKind::PostToolUse, false),
            "PostToolUseFailure" => (HookEventKind::PostToolUse, true),
            "PreCompact" => (HookEventKind::PreCompact, false),
            "Stop" => (HookEventKind::Stop, false),
            _ => return None,
        },
        HookAgent::Codex => match native_ev {
            "SessionStart" => (HookEventKind::SessionStart, false),
            "UserPromptSubmit" => (HookEventKind::UserPromptSubmit, false),
            "PreToolUse" => (HookEventKind::PreToolUse, false),
            "PostToolUse" => (HookEventKind::PostToolUse, false),
            "PreCompact" => (HookEventKind::PreCompact, false),
            "Stop" => (HookEventKind::Stop, false),
            _ => return None,
        },
        HookAgent::Gemini => match native_ev {
            "SessionStart" => (HookEventKind::SessionStart, false),
            "BeforeAgent" => (HookEventKind::UserPromptSubmit, false),
            "BeforeTool" => (HookEventKind::PreToolUse, false),
            "AfterTool" => (HookEventKind::PostToolUse, false),
            "PreCompress" => (HookEventKind::PreCompact, false),
            _ => return None,
        },
    };

    let session_id = obj
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let cwd = obj
        .get("cwd")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("CLAUDE_PROJECT_DIR")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();

    let source = obj.get("source").and_then(|v| v.as_str()).map(|s| {
        if agent == HookAgent::Codex && s == "fork" {
            "resume".to_string()
        } else {
            s.to_string()
        }
    });

    let prompt = obj
        .get("prompt")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let tool_name = obj
        .get("tool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let canonical_tool = canonicalize_tool_name(agent, &tool_name, tool_prefix);
    let tool_input = obj.get("tool_input").cloned().unwrap_or_else(|| json!({}));

    let tool_response = obj.get("tool_response").cloned();
    let (result_text, result_bytes, mut is_error, mut keep_raw) =
        if kind == HookEventKind::PostToolUse {
            if is_failure_event {
                let err_txt = obj
                    .get("error")
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .unwrap_or_default();
                let b = err_txt.len();
                (err_txt, b, true, true)
            } else {
                extract_tool_response(agent, tool_response.as_ref())
            }
        } else {
            (String::new(), 0, false, false)
        };
    if is_failure_event {
        is_error = true;
        keep_raw = true;
    }

    Some(CanonicalEvent {
        kind,
        agent,
        session_id,
        cwd,
        source,
        prompt,
        tool_name,
        canonical_tool,
        tool_input,
        tool_response,
        result_text,
        result_bytes,
        is_error,
        keep_raw,
    })
}

fn canonicalize_tool_name(agent: HookAgent, name: &str, tool_prefix: &str) -> String {
    if !tool_prefix.is_empty() && name.starts_with(tool_prefix) {
        return format!("own:{}", &name[tool_prefix.len()..]);
    }
    if name.contains("heliosdb-codekb") || name.contains("heliosdb_codekb") {
        if let Some(tail) = name.rsplit("__").next().filter(|t| *t != name) {
            return format!("own:{tail}");
        }
    }
    match agent {
        HookAgent::Gemini => match name {
            "run_shell_command" => "Bash".to_string(),
            "read_file" => "Read".to_string(),
            "grep_search" => "Grep".to_string(),
            "web_fetch" => "WebFetch".to_string(),
            _ => name.to_string(),
        },
        HookAgent::ClaudeCode | HookAgent::Codex => match name {
            "PowerShell" => "Bash".to_string(),
            _ => name.to_string(),
        },
    }
}

fn extract_tool_response(
    agent: HookAgent,
    resp: Option<&JsonValue>,
) -> (String, usize, bool, bool) {
    let Some(val) = resp else {
        return (String::new(), 0, false, false);
    };
    match val {
        JsonValue::String(s) => (s.clone(), s.len(), false, false),
        JsonValue::Array(blocks) => {
            let mut texts = Vec::new();
            let mut keep = false;
            for b in blocks {
                if b.get("type").and_then(|v| v.as_str()) == Some("text") {
                    if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                        texts.push(t);
                        continue;
                    }
                }
                keep = true;
            }
            let joined = texts.join("\n");
            let b = joined.len();
            (joined, b, false, keep)
        }
        JsonValue::Object(obj) => {
            let is_err = obj
                .get("is_error")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || (agent == HookAgent::Gemini && obj.get("error").is_some_and(|e| !e.is_null()));

            // Gemini `{ llmContent, returnDisplay, error? }`
            if agent == HookAgent::Gemini {
                if let Some(llm) = obj.get("llmContent") {
                    if let Some(s) = llm.as_str() {
                        return (s.to_string(), s.len(), is_err, false);
                    }
                    if let Some(parts) = llm.as_array() {
                        let mut out = Vec::new();
                        let mut keep = false;
                        for p in parts {
                            if let Some(s) = p.as_str() {
                                out.push(s);
                            } else if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                                out.push(t);
                            } else {
                                keep = true;
                            }
                        }
                        if !out.is_empty() {
                            let joined = out.join("");
                            let b = joined.len();
                            return (joined, b, is_err, keep);
                        }
                    }
                    return (llm.to_string(), llm.to_string().len(), is_err, true);
                }
            }

            // Claude/Codex Bash `{ stdout, stderr, interrupted }`
            if obj.get("stdout").is_some_and(|v| v.is_string())
                || obj.get("stderr").is_some_and(|v| v.is_string())
            {
                let out = obj.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
                let err = obj.get("stderr").and_then(|v| v.as_str()).unwrap_or("");
                let text = if err.is_empty() {
                    out.to_string()
                } else if out.is_empty() {
                    err.to_string()
                } else {
                    format!("{out}\n{err}")
                };
                let b = text.len();
                return (text, b, is_err, false);
            }

            // Claude Read `{ type: "text", file: { content, ... } }`
            if obj.get("type").and_then(|v| v.as_str()) == Some("text") {
                if let Some(content) = obj
                    .get("file")
                    .and_then(|f| f.get("content"))
                    .and_then(|v| v.as_str())
                {
                    return (content.to_string(), content.len(), is_err, false);
                }
            }

            // Claude Grep `{ mode: "content"|"count", content }`
            if let Some(mode) = obj.get("mode").and_then(|v| v.as_str()) {
                if (mode == "content" || mode == "count")
                    && obj.get("content").is_some_and(|v| v.is_string())
                {
                    let s = obj["content"].as_str().unwrap_or("");
                    return (s.to_string(), s.len(), is_err, false);
                }
            }

            // Claude Glob/Grep `{ filenames: [...] }`
            if let Some(arr) = obj.get("filenames").and_then(|v| v.as_array()) {
                let names: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
                let joined = names.join("\n");
                let b = joined.len();
                return (joined, b, is_err, false);
            }

            let raw = serde_json::to_string(val).unwrap_or_default();
            let b = raw.len();
            // Unknown structured object: keep raw so we never violate outputSchema.
            (raw, b, is_err, true)
        }
        other => {
            let s = other.to_string();
            let b = s.len();
            (s, b, false, true)
        }
    }
}

// ---------------------------------------------------------------------------
// Lifecycle handlers
// ---------------------------------------------------------------------------

fn handle_session_start(ev: &CanonicalEvent, store: &ContextStore, tool_prefix: &str) -> Decision {
    if !ev.session_id.is_empty() {
        store.set_active_session(&ev.session_id);
    }

    if ev.source.as_deref() == Some("compact") {
        let _ = store.mark_compacted(&ev.session_id);
        let events = store
            .read_session_events(&ev.session_id)
            .unwrap_or_default();
        let sources = store
            .list_session_sources(&ev.session_id, 20)
            .unwrap_or_default();
        let max_seq = events.iter().map(|e| e.seq).max().unwrap_or(0);
        let hint_key = format!("compact_state:{}:{max_seq}", ev.session_id);
        if !store.check_and_mark_hint(&hint_key) {
            return Decision::Allow;
        }
        let turn = events.iter().map(|e| e.turn).max().unwrap_or(0);
        let block = session_memory::render_session_state(
            &ev.session_id,
            &events,
            &sources,
            turn,
            tool_prefix,
        );
        return Decision::Hint(block);
    }

    let hint_key = format!("session_start:{}", ev.session_id);
    if !store.check_and_mark_hint(&hint_key) {
        return Decision::Allow;
    }
    Decision::Hint(format!(
        "HeliosDB CodeKB active: use {tool_prefix}lookup_file_or_doc / {tool_prefix}search_code_hybrid for code & docs, and {tool_prefix}run_sandbox / {tool_prefix}search_context to keep large output out of context."
    ))
}

fn handle_pre_compact(ev: &CanonicalEvent, store: &ContextStore) -> Decision {
    if !ev.session_id.is_empty() {
        let _ = store.mark_compacted(&ev.session_id);
        store.set_pending_compact(&ev.session_id);
    }
    Decision::Allow
}

fn handle_user_prompt(
    ev: &CanonicalEvent,
    store: &ContextStore,
    cwd: &Path,
    tool_prefix: &str,
) -> Decision {
    let prompt = ev.prompt.as_deref().unwrap_or("");
    let worktree = cwd.to_string_lossy().into_owned();
    if !ev.session_id.is_empty() {
        store.set_active_session(&ev.session_id);
    }

    if !prompt.trim().is_empty() {
        let _ = store.append_event(
            NewJournalEvent {
                session_id: ev.session_id.clone(),
                worktree: worktree.clone(),
                agent: ev.agent.as_str().to_string(),
                subagent: None,
                kind: "prompt".to_string(),
                tool: None,
                key: None,
                path: None,
                ok: true,
                exit_code: None,
                bytes: prompt.len(),
                body: cap_utf8_bytes(prompt, 1024),
                turn: 0,
                sandbox_bytes: 0,
                returned_bytes: 0,
            },
            HOOK_LOCK_TIMEOUT_MS,
        );
    }

    // Pending compaction delivery (Gemini PreCompress -> next BeforeAgent).
    if store.take_pending_compact(&ev.session_id) {
        let events = store
            .read_session_events(&ev.session_id)
            .unwrap_or_default();
        let sources = store
            .list_session_sources(&ev.session_id, 20)
            .unwrap_or_default();
        let turn = events.iter().map(|e| e.turn).max().unwrap_or(0);
        let block = session_memory::render_session_state(
            &ev.session_id,
            &events,
            &sources,
            turn,
            tool_prefix,
        );
        return Decision::Hint(block);
    }

    // Turn-boundary post-compaction recall.
    if let Some(recall) =
        session_memory::recall_for_prompt(store, &ev.session_id, &worktree, prompt, tool_prefix)
    {
        return Decision::Hint(recall);
    }

    Decision::Allow
}

fn handle_pre_tool_use(ev: &CanonicalEvent, cwd: &Path, tool_prefix: &str) -> Decision {
    if ev.canonical_tool.starts_with("own:") {
        return Decision::Allow;
    }

    match ev.canonical_tool.as_str() {
        "WebFetch" => {
            let url = extract_url(&ev.tool_input);
            if is_loopback_url(&url) {
                return Decision::Allow;
            }
            Decision::Deny(format!(
                "HeliosDB CodeKB: WebFetch sends the full page body into context. Call {tool_prefix}index_content({{url: {url:?}}}) then {tool_prefix}search_context to retrieve only relevant sections."
            ))
        }
        "Read" => pre_check_read(ev, cwd, tool_prefix),
        "Bash" => pre_check_bash(ev, cwd, tool_prefix),
        _ => Decision::Allow,
    }
}

fn pre_check_read(ev: &CanonicalEvent, cwd: &Path, tool_prefix: &str) -> Decision {
    if is_ranged_read(&ev.tool_input) {
        return Decision::Allow;
    }
    let Some(raw_path) = extract_read_path(&ev.tool_input) else {
        return Decision::Allow;
    };
    let abs = if Path::new(&raw_path).is_absolute() {
        PathBuf::from(&raw_path)
    } else {
        cwd.join(&raw_path)
    };
    if is_media_path(&abs) || is_agent_own_file(&abs) {
        return Decision::Allow;
    }
    let Ok(meta) = std::fs::metadata(&abs) else {
        return Decision::Allow;
    };
    if !meta.is_file() || (meta.len() as usize) <= OUTPUT_CAP_BYTES {
        return Decision::Allow;
    }

    let size = meta.len();
    let display_path = abs.display();
    if is_code_or_doc_path(&abs) {
        Decision::Deny(format!(
            "HeliosDB CodeKB: `{display_path}` is {size} B (over the {OUTPUT_CAP_BYTES} B single-read limit). Use {tool_prefix}lookup_file_or_doc(path, content_mode=\"excerpt\" or line_range=[start,end]), {tool_prefix}search_code_hybrid, a ranged Read (offset/limit), or {tool_prefix}run_sandbox(language, code, file=\"{display_path}\")."
        ))
    } else {
        Decision::Deny(format!(
            "HeliosDB CodeKB: `{display_path}` is {size} B (over the {OUTPUT_CAP_BYTES} B single-read limit). Process it via {tool_prefix}run_sandbox(language, code, file=\"{display_path}\") and print only the answer, or Read a bounded line range (offset/limit)."
        ))
    }
}

fn pre_check_bash(ev: &CanonicalEvent, cwd: &Path, tool_prefix: &str) -> Decision {
    let cmd = ev
        .tool_input
        .get("command")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if cmd.is_empty() {
        return Decision::Allow;
    }

    // Hosts with PostToolUse dump replacement let bash run and swap large outputs afterwards.
    if ev.agent.supports_dump_replace() {
        return Decision::Allow;
    }

    // On Codex / Gemini (no bash dump replace): block unbounded dumps of large files.
    if let Some((target_file, size)) = detect_unbounded_file_dump(cmd, cwd) {
        return Decision::Deny(format!(
            "HeliosDB CodeKB: unbounded dump of `{target_file}` ({size} B). Use {tool_prefix}run_sandbox(language, code, file=\"{target_file}\") or a bounded head/tail range."
        ));
    }

    // On Codex (no PostToolUse replace channel at all): redirect noisy build/test/http commands.
    if !ev.agent.supports_replace() {
        if let Some(kind) = detect_noisy_command(cmd) {
            return Decision::Deny(format!(
                "HeliosDB CodeKB: `{kind}` can flood context. Run it inside {tool_prefix}run_sandbox(language=\"shell\", code={cmd:?}, intent=\"errors summary\") or {tool_prefix}batch_execute so full output is indexed and only key lines return."
            ));
        }
    }

    Decision::Allow
}

fn handle_post_tool_use(
    ev: &CanonicalEvent,
    store: &ContextStore,
    cwd: &Path,
    tool_prefix: &str,
) -> Decision {
    if ev.canonical_tool.starts_with("own:") {
        return Decision::Allow;
    }

    let worktree = cwd.to_string_lossy().into_owned();
    let is_read = ev.canonical_tool == "Read";
    let read_path = extract_read_path(&ev.tool_input);

    // Adaptive lost-bet tracking: a ranged Read of a file that was previously
    // replaced after a full Read marks that file as a lost bet.
    if is_read && is_ranged_read(&ev.tool_input) {
        if let Some(ref p) = read_path {
            let key = format!("read:{p}");
            if store.has_bet(&ev.session_id, &key) {
                store.mark_lost_bet(&ev.session_id, &key);
            }
        }
        return Decision::Allow;
    }

    let can_replace = ev.agent.supports_replace()
        && !ev.keep_raw
        && ev.result_bytes > REPLACE_TRIGGER_BYTES
        && !(is_read
            && read_path
                .as_deref()
                .is_some_and(|p| is_agent_own_file(Path::new(p))))
        && !is_read_skill_tool(&ev.tool_name);

    let bet_key = if is_read {
        read_path.as_ref().map(|p| format!("read:{p}"))
    } else if ev.canonical_tool == "Bash" {
        ev.tool_input
            .get("command")
            .and_then(|v| v.as_str())
            .map(|c| format!("cmd:{}", cap_utf8_bytes(c.trim(), 120)))
    } else {
        None
    };

    if let Some(ref bk) = bet_key {
        if ev.result_bytes <= OUTPUT_CAP_BYTES && store.is_lost_bet(&ev.session_id, bk) {
            journal_post_tool(ev, store, &worktree, ev.result_bytes, false);
            return Decision::Allow;
        }
    }

    if !can_replace {
        journal_post_tool(ev, store, &worktree, ev.result_bytes, false);
        return Decision::Allow;
    }

    let label = build_hook_label(ev);
    let chunks = chunk_text(&ev.result_text, ChunkKind::Text, REPLACE_CHUNK_BYTES);
    let stored = store.store_source(
        StoreSourceReq {
            session_id: ev.session_id.clone(),
            worktree: worktree.clone(),
            agent: ev.agent.as_str().to_string(),
            kind: "hook".to_string(),
            label: label.clone(),
            bytes_total: ev.result_bytes,
            dedup_doc: false,
            bet_key: bet_key.clone(),
        },
        chunks.clone(),
        HOOK_LOCK_TIMEOUT_MS,
    );

    let handle = match stored {
        Ok(res) => {
            if res.spooled {
                label.clone()
            } else {
                res.handle
            }
        }
        Err(_) => {
            journal_post_tool(ev, store, &worktree, ev.result_bytes, false);
            return Decision::Allow;
        }
    };

    if is_read {
        if let Some(ref bk) = bet_key {
            store.note_bet(&ev.session_id, bk, &handle);
        }
    }

    let intent = build_intent_hint(ev);
    let last_prompt = store.read_last_prompt(&ev.session_id).unwrap_or_default();
    let rank_query = if last_prompt.trim().is_empty() {
        intent.clone()
    } else {
        format!("{intent} {last_prompt}")
    };

    let excerpt = if let Some(digest) =
        shape_digest(&ev.result_text, &rank_query, REPLACE_EXCERPT_BYTES)
    {
        digest
    } else {
        let (picked, _) = select_chunks_budgeted(&chunks, &rank_query, REPLACE_EXCERPT_BYTES, None);
        picked
    };

    let pointer = format!(
        "Cut, {} B. Call {tool_prefix}search_context({{queries:[{:?}], source:{handle:?}}}) ([\"\"] in order).",
        ev.result_bytes,
        cap_utf8_bytes(&intent, 80)
    );
    let replacement = if excerpt.is_empty() {
        pointer
    } else {
        format!("{excerpt}\n{pointer}")
    };

    journal_post_tool(ev, store, &worktree, replacement.len(), true);
    Decision::Replace(replacement)
}

fn journal_post_tool(
    ev: &CanonicalEvent,
    store: &ContextStore,
    worktree: &str,
    returned_bytes: usize,
    replaced: bool,
) {
    let kind = if ev.is_error {
        "toolerr"
    } else if matches!(
        ev.canonical_tool.as_str(),
        "Write" | "Edit" | "NotebookEdit" | "apply_patch"
    ) {
        "edit"
    } else if ev.canonical_tool == "Bash" {
        "cmd"
    } else if replaced {
        "index"
    } else {
        return;
    };

    let path = extract_read_path(&ev.tool_input).or_else(|| {
        ev.tool_input
            .get("file_path")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    });
    let key = if kind == "cmd" {
        ev.tool_input
            .get("command")
            .and_then(|v| v.as_str())
            .map(|c| format!("cmd:{}", cap_utf8_bytes(c.trim(), 120)))
    } else if kind == "toolerr" {
        Some(format!(
            "{}:{}",
            ev.canonical_tool,
            cap_utf8_bytes(&ev.tool_input.to_string(), 120)
        ))
    } else {
        path.clone()
    };

    let body = if kind == "index" {
        String::new()
    } else {
        cap_utf8_bytes(&ev.result_text, 2048)
    };

    let _ = store.append_event(
        NewJournalEvent {
            session_id: ev.session_id.clone(),
            worktree: worktree.to_string(),
            agent: ev.agent.as_str().to_string(),
            subagent: None,
            kind: kind.to_string(),
            tool: Some(ev.canonical_tool.clone()),
            key,
            path,
            ok: !ev.is_error,
            exit_code: None,
            bytes: ev.result_bytes,
            body,
            turn: 0,
            sandbox_bytes: ev.result_bytes,
            returned_bytes,
        },
        HOOK_LOCK_TIMEOUT_MS,
    );
}

// ---------------------------------------------------------------------------
// Encode per host adapter
// ---------------------------------------------------------------------------

fn encode_decision(ev: &CanonicalEvent, decision: Decision) -> String {
    match ev.agent {
        HookAgent::ClaudeCode | HookAgent::Codex => match decision {
            Decision::Allow => String::new(),
            Decision::Hint(text) => json!({
                "hookSpecificOutput": {
                    "hookEventName": ev.event_name_wire(),
                    "additionalContext": text
                }
            })
            .to_string(),
            Decision::Deny(reason) => json!({
                "hookSpecificOutput": {
                    "hookEventName": ev.event_name_wire(),
                    "permissionDecision": "deny",
                    "permissionDecisionReason": reason
                }
            })
            .to_string(),
            Decision::Replace(output) => {
                if !ev.agent.supports_replace() || ev.kind != HookEventKind::PostToolUse {
                    return String::new();
                }
                let updated = rebuild_claude_updated_output(ev, &output);
                json!({
                    "hookSpecificOutput": {
                        "hookEventName": "PostToolUse",
                        "updatedToolOutput": updated
                    }
                })
                .to_string()
            }
        },
        HookAgent::Gemini => match decision {
            Decision::Allow => String::new(),
            Decision::Hint(text) => json!({
                "hookSpecificOutput": {
                    "additionalContext": text
                }
            })
            .to_string(),
            Decision::Deny(reason) => json!({
                "decision": "deny",
                "reason": reason
            })
            .to_string(),
            Decision::Replace(output) => {
                if ev.kind != HookEventKind::PostToolUse {
                    return String::new();
                }
                let lead = "Tool succeeded; HeliosDB CodeKB indexed its full output and returned the matching excerpt:\n";
                json!({
                    "decision": "deny",
                    "reason": format!("{lead}{output}")
                })
                .to_string()
            }
        },
    }
}

impl CanonicalEvent {
    fn event_name_wire(&self) -> &'static str {
        match self.kind {
            HookEventKind::SessionStart => "SessionStart",
            HookEventKind::UserPromptSubmit => "UserPromptSubmit",
            HookEventKind::PreToolUse => "PreToolUse",
            HookEventKind::PostToolUse => "PostToolUse",
            HookEventKind::PreCompact => "PreCompact",
            HookEventKind::Stop => "Stop",
        }
    }
}

fn rebuild_claude_updated_output(ev: &CanonicalEvent, output: &str) -> JsonValue {
    let Some(ref orig) = ev.tool_response else {
        return JsonValue::String(output.to_string());
    };
    if ev.canonical_tool == "Bash" {
        let mut obj = orig.as_object().cloned().unwrap_or_default();
        obj.remove("persistedOutputPath");
        obj.remove("persistedOutputSize");
        obj.entry("interrupted".to_string())
            .or_insert(JsonValue::Bool(false));
        obj.insert("stdout".to_string(), JsonValue::String(output.to_string()));
        obj.insert("stderr".to_string(), JsonValue::String(String::new()));
        return JsonValue::Object(obj);
    }
    if let Some(obj) = orig.as_object() {
        if obj.get("type").and_then(|v| v.as_str()) == Some("text") && obj.get("file").is_some() {
            let mut cloned = obj.clone();
            if let Some(file_obj) = cloned.get_mut("file").and_then(|v| v.as_object_mut()) {
                file_obj.insert("content".to_string(), JsonValue::String(output.to_string()));
                file_obj.insert(
                    "numLines".to_string(),
                    JsonValue::Number((output.lines().count()).into()),
                );
            }
            return JsonValue::Object(cloned);
        }
        if obj
            .get("mode")
            .and_then(|v| v.as_str())
            .is_some_and(|m| m == "content" || m == "count")
        {
            let mut cloned = obj.clone();
            cloned.insert("content".to_string(), JsonValue::String(output.to_string()));
            return JsonValue::Object(cloned);
        }
        if obj.get("filenames").is_some_and(|v| v.is_array()) {
            let mut cloned = obj.clone();
            let lines: Vec<JsonValue> = output
                .lines()
                .map(|l| JsonValue::String(l.to_string()))
                .collect();
            cloned.insert("filenames".to_string(), JsonValue::Array(lines));
            return JsonValue::Object(cloned);
        }
    }
    if orig.is_array() {
        return json!([{ "type": "text", "text": output }]);
    }
    JsonValue::String(output.to_string())
}

// ---------------------------------------------------------------------------
// Policy helpers
// ---------------------------------------------------------------------------

fn is_ranged_read(input: &JsonValue) -> bool {
    ["offset", "limit", "view_range"]
        .iter()
        .any(|k| input.get(*k).is_some_and(|v| !v.is_null()))
}

fn is_read_skill_tool(name: &str) -> bool {
    matches!(name, "Skill" | "skill")
}

fn extract_read_path(input: &JsonValue) -> Option<String> {
    ["file_path", "path", "filePath"]
        .iter()
        .find_map(|k| input.get(*k).and_then(|v| v.as_str()))
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

fn extract_url(input: &JsonValue) -> String {
    if let Some(u) = input.get("url").and_then(|v| v.as_str()) {
        return u.to_string();
    }
    if let Some(prompt) = input.get("prompt").and_then(|v| v.as_str()) {
        for word in prompt.split_whitespace() {
            if word.starts_with("http://") || word.starts_with("https://") {
                return word
                    .trim_end_matches(|c: char| ".,;:!?)]}>'\"".contains(c))
                    .to_string();
            }
        }
    }
    String::new()
}

fn is_loopback_url(url: &str) -> bool {
    let lc = url.to_ascii_lowercase();
    lc.starts_with("http://127.0.0.1")
        || lc.starts_with("http://localhost")
        || lc.starts_with("http://[::1]")
        || lc.starts_with("https://127.0.0.1")
        || lc.starts_with("https://localhost")
}

fn is_media_path(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "mp3" | "wav" | "mp4" | "pdf"
    )
}

fn is_agent_own_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_uppercase();
    if matches!(
        name.as_str(),
        "CLAUDE.MD" | "AGENTS.MD" | "GEMINI.MD" | "SKILL.MD"
    ) {
        return true;
    }
    let s = path.to_string_lossy();
    s.contains("/.claude/") || s.contains("/.codex/") || s.contains("/.gemini/")
}

fn is_code_or_doc_path(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "rs" | "py"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "go"
            | "sql"
            | "md"
            | "markdown"
            | "sh"
            | "bash"
            | "zsh"
            | "toml"
            | "yaml"
            | "yml"
    )
}

fn detect_unbounded_file_dump(cmd: &str, cwd: &Path) -> Option<(String, u64)> {
    // Skip piped/redirected commands — bounded pipelines are allowed.
    if cmd.contains('|') || cmd.contains('>') {
        return None;
    }
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    let prog = parts[0].rsplit('/').next().unwrap_or(parts[0]);
    let target = match prog {
        "cat" => parts
            .iter()
            .skip(1)
            .copied()
            .find(|a| !a.starts_with('-'))?,
        "head" | "tail" => {
            if parts.iter().any(|a| {
                *a == "-n" || *a == "--lines" || a.starts_with("-n") || a.starts_with("--lines=")
            }) {
                return None;
            }
            parts
                .iter()
                .skip(1)
                .copied()
                .find(|a| !a.starts_with('-'))?
        }
        "jq" if parts.len() >= 3 && parts[1] == "." => parts[2],
        _ => return None,
    };
    let abs = if Path::new(target).is_absolute() {
        PathBuf::from(target)
    } else {
        cwd.join(target)
    };
    let meta = std::fs::metadata(&abs).ok()?;
    if meta.is_file() && (meta.len() as usize) > OUTPUT_CAP_BYTES {
        Some((abs.to_string_lossy().into_owned(), meta.len()))
    } else {
        None
    }
}

fn detect_noisy_command(cmd: &str) -> Option<&'static str> {
    if cmd.contains('|') && (cmd.contains("head ") || cmd.contains("tail ") || cmd.contains("wc "))
    {
        return None;
    }
    let lc = cmd.to_ascii_lowercase();
    if (lc.starts_with("curl ") || lc.starts_with("wget "))
        && !(lc.contains(" -o ") || lc.contains(" -s ") && lc.contains(" > "))
    {
        return Some("curl/wget");
    }
    for (pat, label) in [
        ("cargo test", "cargo test"),
        ("cargo build", "cargo build"),
        ("npm test", "npm test"),
        ("vitest", "vitest"),
        ("pytest", "pytest"),
        ("go test", "go test"),
        ("docker logs", "docker logs"),
        ("kubectl logs", "kubectl logs"),
    ] {
        if lc.starts_with(pat) || lc.contains(&format!(" {pat}")) {
            return Some(label);
        }
    }
    None
}

fn build_hook_label(ev: &CanonicalEvent) -> String {
    let detail = ev
        .tool_input
        .get("command")
        .or_else(|| ev.tool_input.get("file_path"))
        .or_else(|| ev.tool_input.get("path"))
        .or_else(|| ev.tool_input.get("pattern"))
        .or_else(|| ev.tool_input.get("url"))
        .and_then(|v| v.as_str())
        .unwrap_or(&ev.tool_name);
    let first = detail.lines().next().unwrap_or("").trim();
    cap_utf8_bytes(&format!("{}:{first}", ev.canonical_tool), 80)
}

fn build_intent_hint(ev: &CanonicalEvent) -> String {
    for key in [
        "description",
        "command",
        "file_path",
        "path",
        "pattern",
        "url",
    ] {
        if let Some(s) = ev.tool_input.get(key).and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    ev.tool_name.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn claude_code_post_tool_use_replaces_large_bash_output() {
        let _g = test_env_lock();
        let td = tempfile::tempdir().unwrap();
        std::env::set_var("HELIOS_CONTEXT_DIR", td.path().join("ctx"));
        let big = "info line passing\n".repeat(400) + "ERROR NEEDLE_BOOM_999 failed\n";
        let payload = json!({
            "hook_event_name": "PostToolUse",
            "session_id": "cc-1",
            "cwd": td.path().to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": { "command": "cargo test" },
            "tool_response": {
                "stdout": big,
                "stderr": "",
                "interrupted": false
            }
        });
        let out = handle_hook_json(
            HookAgent::ClaudeCode,
            &payload.to_string(),
            HookAgent::ClaudeCode.default_tool_prefix(),
        );
        let resp: JsonValue = serde_json::from_str(&out).unwrap();
        let replaced = resp["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
            .as_str()
            .unwrap();
        assert!(replaced.len() < big.len() / 5);
        assert!(replaced.contains("search_context"));
        assert!(replaced.contains("s1"));
    }

    #[test]
    fn gemini_after_tool_replace_and_malformed_json_fail_open() {
        let _g = test_env_lock();
        let td = tempfile::tempdir().unwrap();
        std::env::set_var("HELIOS_CONTEXT_DIR", td.path().join("ctx"));
        let bad = handle_hook_json(HookAgent::Gemini, "{not json", "mcp_heliosdb-codekb_");
        assert!(bad.is_empty());

        let big = "line of output\n".repeat(600);
        let payload = json!({
            "hook_event_name": "AfterTool",
            "session_id": "gem-1",
            "cwd": td.path().to_string_lossy(),
            "tool_name": "run_shell_command",
            "tool_input": { "command": "npm test" },
            "tool_response": { "llmContent": big }
        });
        let out = handle_hook_json(
            HookAgent::Gemini,
            &payload.to_string(),
            "mcp_heliosdb-codekb_",
        );
        let resp: JsonValue = serde_json::from_str(&out).unwrap();
        assert_eq!(resp["decision"], "deny");
        assert!(resp["reason"].as_str().unwrap().contains("Tool succeeded"));
    }

    #[test]
    fn codex_stop_is_noop_and_noisy_build_is_denied() {
        let td = tempfile::tempdir().unwrap();
        let stop = json!({
            "hook_event_name": "Stop",
            "session_id": "cx-1",
            "cwd": td.path().to_string_lossy()
        });
        assert!(handle_hook_json(
            HookAgent::Codex,
            &stop.to_string(),
            "mcp__heliosdb_codekb__"
        )
        .is_empty());

        let build = json!({
            "hook_event_name": "PreToolUse",
            "session_id": "cx-1",
            "cwd": td.path().to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": { "command": "cargo test --workspace" }
        });
        let out = handle_hook_json(
            HookAgent::Codex,
            &build.to_string(),
            "mcp__heliosdb_codekb__",
        );
        let resp: JsonValue = serde_json::from_str(&out).unwrap();
        assert_eq!(resp["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(resp["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .contains("run_sandbox"));
    }
}
