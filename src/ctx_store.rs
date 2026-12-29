//! Per-project concurrent context store and session journal.
//!
//! Uses a file-backed layout separate from HeliosDB-Nano's RocksDB directory so
//! `hook`, `serve`, and CLI `context` commands operate concurrently without
//! contending on the KB writer lock.
//!
//! Layout under `${HELIOS_CONTEXT_DIR:-$XDG_DATA_HOME/heliosdb-codekb-mcp/context}/<key>/`:
//! - `store.lock`       advisory lock (`flock(2)` on Unix)
//! - `sources.jsonl`    append-only metadata index for stored output/content sources
//! - `sources/s<N>.json` atomic JSON payload holding `Vec<ContextChunk>`
//! - `events.jsonl`     append-only session event journal
//! - `meta.json`        atomic metadata (active session, compaction boundaries, lost bets)
//! - `pending/`         lock-free spool files written by hooks on lock contention

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::ctx_chunk::{
    cap_utf8_bytes, extract_json_array_rows, matches_all_query_terms, rank_texts_bm25,
    ContextChunk, OUTPUT_CAP_BYTES, SNIPPET_MAX_BYTES,
};
use crate::kb;

/// Default lock wait timeout for MCP tool calls and CLI writers.
pub const DEFAULT_LOCK_TIMEOUT_MS: u64 = 5_000;

/// Short lock wait timeout for hooks before falling back to the lock-free spool.
pub const HOOK_LOCK_TIMEOUT_MS: u64 = 250;

const SEARCH_PAGE_SIZE: usize = 5;
const SEARCH_LEAN_HITS: usize = 3;
const JSON_ROWS_PAGE: usize = 5;
const TIMELINE_PAGE_SIZE: usize = 20;

/// Metadata record for one stored context source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceRecord {
    pub id: u64,
    pub handle: String,
    pub session_id: String,
    pub worktree: String,
    pub agent: String,
    pub kind: String,
    pub label: String,
    pub bytes_total: usize,
    pub chunk_count: usize,
    pub created_at_ms: u64,
    pub accessed_at_ms: u64,
    #[serde(default)]
    pub superseded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bet_key: Option<String>,
}

/// One append-only session journal event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalEvent {
    pub seq: u64,
    pub session_id: String,
    pub worktree: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<String>,
    /// One of: `prompt`, `edit`, `cmd`, `toolerr`, `index`, `decision`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub bytes: usize,
    pub body: String,
    pub turn: u64,
    pub sandbox_bytes: usize,
    pub returned_bytes: usize,
    pub created_at_ms: u64,
}

/// Input payload for appending a new journal event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewJournalEvent {
    pub session_id: String,
    pub worktree: String,
    pub agent: String,
    pub subagent: Option<String>,
    pub kind: String,
    pub tool: Option<String>,
    pub key: Option<String>,
    pub path: Option<String>,
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub bytes: usize,
    pub body: String,
    pub turn: u64,
    pub sandbox_bytes: usize,
    pub returned_bytes: usize,
}

/// Input payload for storing a new chunked context source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreSourceReq {
    pub session_id: String,
    pub worktree: String,
    pub agent: String,
    pub kind: String,
    pub label: String,
    pub bytes_total: usize,
    /// When true, supersedes earlier active sources with the same `(kind, label, worktree)`.
    pub dedup_doc: bool,
    /// Optional tool key for adaptive lost-bet tracking (e.g. full Read file path).
    pub bet_key: Option<String>,
}

/// Result returned after storing or deduplicating a context source.
#[derive(Debug, Clone)]
pub struct StoreSourceResult {
    #[allow(dead_code)]
    pub id: u64,
    pub handle: String,
    pub spooled: bool,
    pub unchanged: bool,
    pub chunk_count: usize,
}

/// Compaction boundary snapshot stored per session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactBoundary {
    pub seq: u64,
    pub source_id: u64,
    pub at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoreMeta {
    #[serde(default)]
    active_session: Option<String>,
    #[serde(default = "default_next_id")]
    next_source_id: u64,
    #[serde(default = "default_next_id")]
    next_seq: u64,
    #[serde(default)]
    compacted: HashMap<String, CompactBoundary>,
    #[serde(default)]
    pending_compact: HashSet<String>,
    #[serde(default)]
    hints_sent: HashSet<String>,
    #[serde(default)]
    lost_bets: HashMap<String, HashSet<String>>,
    #[serde(default)]
    active_bets: HashMap<String, HashMap<String, String>>,
    #[serde(default)]
    recall_seen_seqs: HashMap<String, Vec<u64>>,
    #[serde(default)]
    recall_seen_sources: HashMap<String, Vec<u64>>,
}

impl Default for StoreMeta {
    fn default() -> Self {
        Self {
            active_session: None,
            next_source_id: 1,
            next_seq: 1,
            compacted: HashMap::new(),
            pending_compact: HashSet::new(),
            hints_sent: HashSet::new(),
            lost_bets: HashMap::new(),
            active_bets: HashMap::new(),
            recall_seen_seqs: HashMap::new(),
            recall_seen_sources: HashMap::new(),
        }
    }
}

fn default_next_id() -> u64 {
    1
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum SpoolOp {
    Event {
        event: NewJournalEvent,
        at_ms: u64,
    },
    Source {
        req: StoreSourceReq,
        chunks: Vec<ContextChunk>,
        at_ms: u64,
    },
}

/// Search request against the per-project context store.
#[derive(Debug, Clone)]
pub struct SearchRequest<'a> {
    pub session_id: &'a str,
    pub worktree: &'a str,
    pub queries: &'a [String],
    pub scope: &'a str,
    pub source: Option<&'a str>,
    pub offset: usize,
    pub sort: &'a str,
    pub after: Option<u64>,
}

/// Search response returned by [`ContextStore::search`].
#[derive(Debug, Clone, Serialize)]
pub struct SearchResponse {
    pub text: String,
    pub mode: String,
    pub scope: String,
    pub hit_count: usize,
    pub has_more: bool,
    pub next_offset: Option<usize>,
    pub next_after: Option<u64>,
}

/// Aggregated statistics for a project and active session.
#[derive(Debug, Clone, Serialize)]
pub struct ScopeTotals {
    pub calls: u64,
    pub produced_bytes: u64,
    pub returned_bytes: u64,
    pub saved_bytes: u64,
    pub reduction_pct: f64,
    pub est_tokens_saved: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolTotals {
    pub tool: String,
    pub calls: u64,
    pub produced_bytes: u64,
    pub returned_bytes: u64,
    pub saved_bytes: u64,
    pub reduction_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentTotals {
    pub agent: String,
    pub calls: u64,
    pub produced_bytes: u64,
    pub returned_bytes: u64,
    pub saved_bytes: u64,
    pub reduction_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContextStats {
    pub project_key: String,
    pub project_dir: String,
    pub session_id: String,
    pub session: ScopeTotals,
    pub project: ScopeTotals,
    pub by_tool: Vec<ToolTotals>,
    pub by_agent: Vec<AgentTotals>,
    pub hook_replaced_count: u64,
    pub source_count: u64,
    pub total_chunks: u64,
    pub total_source_bytes: u64,
    pub event_count: u64,
    pub pending_spool_count: u64,
    pub disk_bytes: u64,
    pub report: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PurgeReport {
    pub removed_sources: usize,
    pub removed_events: usize,
    pub removed_spool: usize,
    pub kept_sources: usize,
    pub kept_events: usize,
}

/// Handle to one project's concurrent context store.
#[derive(Debug, Clone)]
pub struct ContextStore {
    pub project_key: String,
    pub dir: PathBuf,
}

impl ContextStore {
    /// Open (or create directory layout for) the context store belonging to `workspace`.
    /// Linked git worktrees sharing a `.git` common directory share one store.
    pub fn open_for_workspace(workspace: &Path) -> Result<Self> {
        let base = resolve_context_base_dir()?;
        let canonical = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let identity = kb::resolve_git_common_repo_root(&canonical).unwrap_or(canonical);
        let project_key = project_key_for_path(&identity);
        let dir = base.join(&project_key);
        fs::create_dir_all(dir.join("sources"))
            .with_context(|| format!("create context sources dir under {}", dir.display()))?;
        fs::create_dir_all(dir.join("pending"))
            .with_context(|| format!("create context pending dir under {}", dir.display()))?;
        Ok(Self { project_key, dir })
    }

    /// Resolve the active session identifier from explicit arg, MCP `_meta`,
    /// host environment variables, or the store's recorded `active_session`.
    pub fn resolve_session_id(&self, explicit: Option<&str>, meta_session: Option<&str>) -> String {
        if let Some(s) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
            return s.to_string();
        }
        if let Some(s) = meta_session.map(str::trim).filter(|s| !s.is_empty()) {
            return s.to_string();
        }
        for env_key in ["CLAUDE_CODE_SESSION_ID", "CODEKB_SESSION_ID"] {
            if let Ok(val) = std::env::var(env_key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
        if let Ok(meta) = self.read_meta_unlocked() {
            if let Some(s) = meta.active_session.filter(|s| !s.trim().is_empty()) {
                return s;
            }
        }
        "mcp:default".to_string()
    }

    /// Store chunked output/content into the context store. On lock timeout,
    /// writes an atomic spool file into `pending/` so hooks never block.
    pub fn store_source(
        &self,
        req: StoreSourceReq,
        chunks: Vec<ContextChunk>,
        lock_timeout_ms: u64,
    ) -> Result<StoreSourceResult> {
        let now_ms = now_epoch_ms();
        let Some(_guard) = self.try_lock(lock_timeout_ms)? else {
            self.write_spool_op(&SpoolOp::Source {
                req,
                chunks,
                at_ms: now_ms,
            })?;
            return Ok(StoreSourceResult {
                id: 0,
                handle: "pending".to_string(),
                spooled: true,
                unchanged: false,
                chunk_count: 0,
            });
        };

        self.drain_spool_locked();
        self.store_source_locked(req, chunks, now_ms)
    }

    /// Append one session journal event. Falls back to the spool on lock timeout.
    pub fn append_event(&self, ev: NewJournalEvent, lock_timeout_ms: u64) -> Result<u64> {
        let now_ms = now_epoch_ms();
        let Some(_guard) = self.try_lock(lock_timeout_ms)? else {
            self.write_spool_op(&SpoolOp::Event {
                event: ev,
                at_ms: now_ms,
            })?;
            return Ok(0);
        };

        self.drain_spool_locked();
        self.append_event_locked(ev, now_ms)
    }

    /// Read all events belonging to `session_id` in ascending `seq` order.
    pub fn read_session_events(&self, session_id: &str) -> Result<Vec<JournalEvent>> {
        let mut events = self.read_all_events()?;
        events.retain(|e| e.session_id == session_id);
        events.sort_by_key(|e| e.seq);
        Ok(events)
    }

    /// Read all events across the project in ascending `seq` order.
    pub fn read_all_events(&self) -> Result<Vec<JournalEvent>> {
        read_jsonl::<JournalEvent>(&self.dir.join("events.jsonl"))
    }

    /// Read one journal event by `(session_id, seq)`.
    pub fn read_event_by_seq(&self, session_id: &str, seq: u64) -> Result<Option<JournalEvent>> {
        let events = self.read_all_events()?;
        Ok(events
            .into_iter()
            .find(|e| e.session_id == session_id && e.seq == seq))
    }

    /// Read the most recent user prompt text recorded for `session_id`.
    pub fn read_last_prompt(&self, session_id: &str) -> Option<String> {
        let events = self.read_session_events(session_id).ok()?;
        events
            .into_iter()
            .rev()
            .find(|e| e.kind == "prompt" && !e.body.trim().is_empty())
            .map(|e| e.body)
    }

    /// Return the newest active source records for `session_id` (up to `limit`).
    pub fn list_session_sources(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<SourceRecord>> {
        let mut sources = self.read_all_sources()?;
        sources.retain(|s| s.session_id == session_id && !s.superseded);
        sources.sort_by_key(|b| std::cmp::Reverse(b.id));
        sources.truncate(limit);
        Ok(sources)
    }

    /// Return all source records (including superseded ones only if needed).
    pub fn read_all_sources(&self) -> Result<Vec<SourceRecord>> {
        read_jsonl::<SourceRecord>(&self.dir.join("sources.jsonl"))
    }

    /// Load chunks belonging to one source id.
    pub fn load_chunks(&self, source_id: u64) -> Result<Vec<ContextChunk>> {
        let path = self.dir.join("sources").join(format!("s{source_id}.json"));
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw =
            fs::read_to_string(&path).with_context(|| format!("read chunks {}", path.display()))?;
        serde_json::from_str(&raw).with_context(|| format!("parse chunks {}", path.display()))
    }

    /// Return the active source matching a handle (`s<id>`) or exact label within scope.
    pub fn find_source(
        &self,
        name: &str,
        scope: &str,
        session_id: &str,
        worktree: &str,
    ) -> Result<Option<SourceRecord>> {
        let sources = self.read_all_sources()?;
        let in_scope = |s: &SourceRecord| -> bool {
            if s.superseded {
                return false;
            }
            match scope {
                "session" => s.session_id == session_id,
                "worktree" => s.worktree == worktree,
                _ => true,
            }
        };

        if let Some(id) = parse_source_handle(name) {
            if let Some(rec) = sources.iter().find(|s| s.id == id && !s.superseded) {
                return Ok(Some(rec.clone()));
            }
        }

        // Prefer matching label in requested scope, newest first.
        if let Some(rec) = sources
            .iter()
            .rev()
            .find(|s| in_scope(s) && s.label == name)
        {
            return Ok(Some(rec.clone()));
        }
        // Fallback: newest active source with matching label in project.
        Ok(sources
            .into_iter()
            .rev()
            .find(|s| !s.superseded && s.label == name))
    }

    /// Query the context store across relevance, timeline, source card,
    /// JSON-array rows, or sequential ordered byte read-back.
    pub fn search(&self, req: SearchRequest<'_>) -> Result<SearchResponse> {
        let scope = match req.scope {
            "session" | "worktree" | "project" => req.scope,
            _ => "worktree",
        };
        let sort = if req.sort == "timeline" {
            "timeline"
        } else {
            "relevance"
        };

        if sort == "timeline" {
            return self.search_timeline(&req, scope);
        }

        let all_sources = self.read_all_sources()?;
        let target_source = match req.source.map(str::trim).filter(|s| !s.is_empty()) {
            Some(src_name) => {
                let found = self.find_source(src_name, scope, req.session_id, req.worktree)?;
                let Some(rec) = found else {
                    let recent: Vec<String> = all_sources
                        .iter()
                        .rev()
                        .filter(|s| !s.superseded)
                        .take(5)
                        .map(|s| format!("{} ({})", s.handle, cap_utf8_bytes(&s.label, 48)))
                        .collect();
                    let msg = if recent.is_empty() {
                        format!(
                            "Source `{src_name}` not found in scope `{scope}`. No sources stored yet."
                        )
                    } else {
                        format!(
                            "Source `{src_name}` not found in scope `{scope}`. Recent: {}",
                            recent.join(", ")
                        )
                    };
                    return Ok(SearchResponse {
                        text: msg,
                        mode: "not_found".to_string(),
                        scope: scope.to_string(),
                        hit_count: 0,
                        has_more: false,
                        next_offset: None,
                        next_after: None,
                    });
                };
                Some(rec)
            }
            None => None,
        };

        // Source card mode when source is named with no queries.
        if let Some(ref rec) = target_source {
            if req.queries.is_empty() {
                let text = format!(
                    "Source {}: label=\"{}\", kind={}, chunks={}, bytes={}, session={}, created_at_ms={}",
                    rec.handle,
                    rec.label,
                    rec.kind,
                    rec.chunk_count,
                    rec.bytes_total,
                    rec.session_id,
                    rec.created_at_ms
                );
                return Ok(SearchResponse {
                    text,
                    mode: "source_card".to_string(),
                    scope: scope.to_string(),
                    hit_count: 1,
                    has_more: false,
                    next_offset: None,
                    next_after: None,
                });
            }

            // Explicit ordered read-back when queries is `[""]` or all blank.
            if req.queries.iter().all(|q| q.trim().is_empty()) {
                return self.ordered_read(rec, scope, req.offset);
            }

            // JSON-array structured row search if the source parses as array of objects.
            if let Some(resp) = self.search_json_source(rec, req.queries, scope, req.offset)? {
                return Ok(resp);
            }
        }

        // Gather scoped active sources.
        let scoped_sources: Vec<&SourceRecord> = match target_source {
            Some(ref rec) => all_sources.iter().filter(|s| s.id == rec.id).collect(),
            None => all_sources
                .iter()
                .filter(|s| {
                    !s.superseded
                        && match scope {
                            "session" => s.session_id == req.session_id,
                            "worktree" => s.worktree == req.worktree,
                            _ => true,
                        }
                })
                .collect(),
        };

        if scoped_sources.is_empty() {
            return Ok(SearchResponse {
                text: format!("No hits in scope \"{scope}\" across 0 source(s)."),
                mode: "relevance".to_string(),
                scope: scope.to_string(),
                hit_count: 0,
                has_more: false,
                next_offset: None,
                next_after: None,
            });
        }

        struct CandidateChunk {
            source_id: u64,
            handle: String,
            label: String,
            ord: usize,
            title: String,
            text: String,
            same_session: bool,
        }

        let mut candidates = Vec::new();
        for src in &scoped_sources {
            if let Ok(chunks) = self.load_chunks(src.id) {
                for c in chunks {
                    candidates.push(CandidateChunk {
                        source_id: src.id,
                        handle: src.handle.clone(),
                        label: src.label.clone(),
                        ord: c.ord,
                        title: c.title,
                        text: c.text,
                        same_session: src.session_id == req.session_id,
                    });
                }
            }
        }

        if candidates.is_empty() {
            return Ok(SearchResponse {
                text: format!(
                    "No hits in scope \"{scope}\" across {} source(s).",
                    scoped_sources.len()
                ),
                mode: "relevance".to_string(),
                scope: scope.to_string(),
                hit_count: 0,
                has_more: false,
                next_offset: None,
                next_after: None,
            });
        }

        let texts: Vec<String> = candidates
            .iter()
            .map(|c| {
                if c.title.is_empty() {
                    c.text.clone()
                } else {
                    format!("{}\n{}", c.title, c.text)
                }
            })
            .collect();

        // If a single source was requested and zero query terms match anywhere,
        // automatically fall back to ordered read-back so callers never hit a dead end.
        let mut per_query_hits: Vec<Vec<(usize, f64, bool)>> =
            Vec::with_capacity(req.queries.len());
        let mut total_positive = 0usize;
        for q in req.queries {
            let scores = rank_texts_bm25(&texts, q, true);
            let mut ranked: Vec<(usize, f64, bool)> = scores
                .into_iter()
                .enumerate()
                .filter(|&(_, s)| s > 0.0)
                .map(|(i, s)| {
                    let boost = if candidates[i].same_session {
                        1.15
                    } else {
                        1.0
                    };
                    let full = matches_all_query_terms(&texts[i], q);
                    (i, s * boost, full)
                })
                .collect();
            ranked.sort_by(|a, b| {
                b.2.cmp(&a.2)
                    .then_with(|| b.1.total_cmp(&a.1))
                    .then_with(|| candidates[b.0].source_id.cmp(&candidates[a.0].source_id))
                    .then_with(|| candidates[a.0].ord.cmp(&candidates[b.0].ord))
            });
            total_positive += ranked.len();
            per_query_hits.push(ranked);
        }

        if total_positive == 0 {
            if let Some(ref rec) = target_source {
                return self.ordered_read(rec, scope, req.offset);
            }
            return Ok(SearchResponse {
                text: format!(
                    "No hits in scope \"{scope}\" across {} source(s).",
                    scoped_sources.len()
                ),
                mode: "relevance".to_string(),
                scope: scope.to_string(),
                hit_count: 0,
                has_more: false,
                next_offset: None,
                next_after: None,
            });
        }

        let mut lines = Vec::new();
        let mut shown: HashSet<(u64, usize)> = HashSet::new();
        let mut used = 0usize;
        let mut total_shown = 0usize;
        let mut has_more = false;
        let mut next_offset: Option<usize> = None;

        for (q, ranked) in req.queries.iter().zip(per_query_hits.iter()) {
            let header = format!("Query \"{}\":", q);
            if used + header.len() + 64 > OUTPUT_CAP_BYTES {
                has_more = true;
                break;
            }
            lines.push(header);
            used += lines.last().map(|s| s.len() + 1).unwrap_or(0);

            if req.offset >= ranked.len() {
                lines.push("No hits past offset.".to_string());
                continue;
            }
            let slice = &ranked[req.offset..];
            let page_cap = if slice.first().is_some_and(|h| h.2) {
                let mut n = slice.len().min(SEARCH_LEAN_HITS);
                while n < slice.len() && n < SEARCH_PAGE_SIZE && slice[n].2 {
                    n += 1;
                }
                n
            } else {
                slice.len().min(SEARCH_PAGE_SIZE)
            };

            let mut dup_refs: Vec<String> = Vec::new();
            let mut emitted_here = 0usize;
            for &(cand_idx, _score, _full) in slice.iter().take(page_cap) {
                let cand = &candidates[cand_idx];
                let key = (cand.source_id, cand.ord);
                if shown.contains(&key) {
                    dup_refs.push(format!("{} #{}", cand.handle, cand.ord));
                    emitted_here += 1;
                    continue;
                }
                let snippet = cap_utf8_bytes(&cand.text, SNIPPET_MAX_BYTES);
                let short_label = if cand.label.len() > 48 {
                    format!("{} ({}…)", cand.handle, cap_utf8_bytes(&cand.label, 40))
                } else {
                    format!("{} ({})", cand.handle, cand.label)
                };
                let line = format!("{short_label} #{}: {snippet}", cand.ord);
                if used + line.len() + 80 > OUTPUT_CAP_BYTES {
                    has_more = true;
                    next_offset = Some(req.offset + emitted_here);
                    break;
                }
                shown.insert(key);
                used += line.len() + 1;
                lines.push(line);
                total_shown += 1;
                emitted_here += 1;
            }

            if !dup_refs.is_empty() {
                let dup_line = format!("Same as above: {}", dup_refs.join(", "));
                lines.push(dup_line);
            }

            if req.offset + emitted_here < ranked.len() {
                has_more = true;
                let nxt = req.offset + emitted_here;
                next_offset = Some(nxt);
                let src_part = req
                    .source
                    .map(|s| format!(", source:\"{s}\""))
                    .unwrap_or_default();
                lines.push(format!(
                    "More: search_context({{queries:[\"{q}\"], scope:\"{scope}\"{src_part}, offset:{nxt}}})"
                ));
            }
        }

        Ok(SearchResponse {
            text: cap_utf8_bytes(&lines.join("\n"), OUTPUT_CAP_BYTES),
            mode: "relevance".to_string(),
            scope: scope.to_string(),
            hit_count: total_shown,
            has_more,
            next_offset,
            next_after: None,
        })
    }

    /// Compute live context-window savings statistics for `session_id` and the whole project.
    pub fn compute_stats(&self, session_id: &str, agent: &str) -> Result<ContextStats> {
        let events = self.read_all_events()?;
        let sources = self.read_all_sources()?;
        let active_sources: Vec<&SourceRecord> = sources.iter().filter(|s| !s.superseded).collect();

        let call_events: Vec<&JournalEvent> = events
            .iter()
            .filter(|e| e.tool.as_deref() != Some("get_context_stats") && e.tool.is_some())
            .collect();

        let session_calls: Vec<&JournalEvent> = call_events
            .iter()
            .copied()
            .filter(|e| e.session_id == session_id)
            .collect();

        let session = compute_scope_totals(&session_calls);
        let project = compute_scope_totals(&call_events);

        let mut tool_map: HashMap<String, (u64, u64, u64)> = HashMap::new();
        let mut agent_map: HashMap<String, (u64, u64, u64)> = HashMap::new();
        let mut hook_replaced_count = 0u64;

        for ev in &call_events {
            let t = ev.tool.clone().unwrap_or_else(|| "unknown".to_string());
            let entry = tool_map.entry(t).or_insert((0, 0, 0));
            entry.0 += 1;
            entry.1 = entry.1.saturating_add(ev.sandbox_bytes as u64);
            entry.2 = entry.2.saturating_add(ev.returned_bytes as u64);

            let a_entry = agent_map.entry(ev.agent.clone()).or_insert((0, 0, 0));
            a_entry.0 += 1;
            a_entry.1 = a_entry.1.saturating_add(ev.sandbox_bytes as u64);
            a_entry.2 = a_entry.2.saturating_add(ev.returned_bytes as u64);

            if ev.kind == "index" && ev.returned_bytes < ev.sandbox_bytes {
                hook_replaced_count += 1;
            }
        }
        agent_map.entry(agent.to_string()).or_insert((0, 0, 0));

        let mut by_tool: Vec<ToolTotals> = tool_map
            .into_iter()
            .map(|(tool, (calls, prod, ret))| {
                let saved = prod.saturating_sub(ret);
                ToolTotals {
                    tool,
                    calls,
                    produced_bytes: prod,
                    returned_bytes: ret,
                    saved_bytes: saved,
                    reduction_pct: pct(saved, prod),
                }
            })
            .collect();
        by_tool.sort_by(|a, b| {
            b.saved_bytes
                .cmp(&a.saved_bytes)
                .then_with(|| a.tool.cmp(&b.tool))
        });

        let mut by_agent: Vec<AgentTotals> = agent_map
            .into_iter()
            .map(|(ag, (calls, prod, ret))| {
                let saved = prod.saturating_sub(ret);
                AgentTotals {
                    agent: ag,
                    calls,
                    produced_bytes: prod,
                    returned_bytes: ret,
                    saved_bytes: saved,
                    reduction_pct: pct(saved, prod),
                }
            })
            .collect();
        by_agent.sort_by(|a, b| {
            b.saved_bytes
                .cmp(&a.saved_bytes)
                .then_with(|| a.agent.cmp(&b.agent))
        });

        let source_count = active_sources.len() as u64;
        let total_chunks: u64 = active_sources.iter().map(|s| s.chunk_count as u64).sum();
        let total_source_bytes: u64 = active_sources.iter().map(|s| s.bytes_total as u64).sum();
        let pending_spool_count = fs::read_dir(self.dir.join("pending"))
            .map(|rd| rd.flatten().count() as u64)
            .unwrap_or(0);
        let disk_bytes = dir_size_bytes(&self.dir);

        let report = format!(
            "HeliosDB CodeKB Context Stats (project {})\n\
             Session ({session_id}): {} calls | {} B made -> {} B sent | {} B kept out ({:.1}%, ~{} tokens)\n\
             Project (all-time):     {} calls | {} B made -> {} B sent | {} B kept out ({:.1}%, ~{} tokens)\n\
             Hook replacements: {hook_replaced_count} | Sources: {source_count} ({total_chunks} chunks, {total_source_bytes} B) | Events: {} | Spool: {pending_spool_count} | Disk: {disk_bytes} B",
            self.project_key,
            session.calls,
            session.produced_bytes,
            session.returned_bytes,
            session.saved_bytes,
            session.reduction_pct,
            session.est_tokens_saved,
            project.calls,
            project.produced_bytes,
            project.returned_bytes,
            project.saved_bytes,
            project.reduction_pct,
            project.est_tokens_saved,
            events.len(),
        );

        Ok(ContextStats {
            project_key: self.project_key.clone(),
            project_dir: self.dir.display().to_string(),
            session_id: session_id.to_string(),
            session,
            project,
            by_tool,
            by_agent,
            hook_replaced_count,
            source_count,
            total_chunks,
            total_source_bytes,
            event_count: events.len() as u64,
            pending_spool_count,
            disk_bytes,
            report,
        })
    }

    /// Purge stored sources, events, and spool files (either all or older than `older_than_days`).
    pub fn purge(&self, older_than_days: Option<u64>, all: bool) -> Result<PurgeReport> {
        let Some(_guard) = self.try_lock(DEFAULT_LOCK_TIMEOUT_MS)? else {
            return Err(anyhow!("context store lock timed out during purge"));
        };
        if all {
            let sources = self.read_all_sources()?;
            let events = self.read_all_events()?;
            let removed_spool = fs::read_dir(self.dir.join("pending"))
                .map(|rd| {
                    let mut c = 0;
                    for e in rd.flatten() {
                        if fs::remove_file(e.path()).is_ok() {
                            c += 1;
                        }
                    }
                    c
                })
                .unwrap_or(0);
            if let Ok(rd) = fs::read_dir(self.dir.join("sources")) {
                for e in rd.flatten() {
                    let _ = fs::remove_file(e.path());
                }
            }
            atomic_write(&self.dir.join("sources.jsonl"), "")?;
            atomic_write(&self.dir.join("events.jsonl"), "")?;
            let meta = StoreMeta::default();
            self.write_meta_locked(&meta)?;
            return Ok(PurgeReport {
                removed_sources: sources.len(),
                removed_events: events.len(),
                removed_spool,
                kept_sources: 0,
                kept_events: 0,
            });
        }

        let days = older_than_days.unwrap_or(30);
        let cutoff_ms = now_epoch_ms().saturating_sub(days.saturating_mul(86_400_000));

        let sources = self.read_all_sources()?;
        let mut kept_sources = Vec::new();
        let mut removed_sources = 0usize;
        for s in sources {
            if s.accessed_at_ms < cutoff_ms || s.superseded {
                let _ = fs::remove_file(self.dir.join("sources").join(format!("s{}.json", s.id)));
                removed_sources += 1;
            } else {
                kept_sources.push(s);
            }
        }
        write_jsonl(&self.dir.join("sources.jsonl"), &kept_sources)?;

        let events = self.read_all_events()?;
        let mut kept_events = Vec::new();
        let mut removed_events = 0usize;
        for e in events {
            if e.created_at_ms < cutoff_ms {
                removed_events += 1;
            } else {
                kept_events.push(e);
            }
        }
        write_jsonl(&self.dir.join("events.jsonl"), &kept_events)?;

        Ok(PurgeReport {
            removed_sources,
            removed_events,
            removed_spool: 0,
            kept_sources: kept_sources.len(),
            kept_events: kept_events.len(),
        })
    }

    // -----------------------------------------------------------------------
    // Metadata helpers (active session, compaction, lost-bet tracking)
    // -----------------------------------------------------------------------

    pub fn set_active_session(&self, session_id: &str) {
        if session_id.trim().is_empty() {
            return;
        }
        if let Ok(Some(_g)) = self.try_lock(HOOK_LOCK_TIMEOUT_MS) {
            if let Ok(mut meta) = self.read_meta_unlocked() {
                meta.active_session = Some(session_id.to_string());
                let _ = self.write_meta_locked(&meta);
            }
        }
    }

    pub fn mark_compacted(&self, session_id: &str) -> Result<CompactBoundary> {
        let Some(_g) = self.try_lock(HOOK_LOCK_TIMEOUT_MS)? else {
            return Ok(CompactBoundary::default());
        };
        self.drain_spool_locked();
        let mut meta = self.read_meta_unlocked()?;
        let boundary = CompactBoundary {
            seq: meta.next_seq.saturating_sub(1),
            source_id: meta.next_source_id.saturating_sub(1),
            at_ms: now_epoch_ms(),
        };
        meta.compacted
            .insert(session_id.to_string(), boundary.clone());
        meta.lost_bets.remove(session_id);
        meta.active_bets.remove(session_id);
        self.write_meta_locked(&meta)?;
        Ok(boundary)
    }

    pub fn get_compacted(&self, session_id: &str) -> Option<CompactBoundary> {
        self.read_meta_unlocked()
            .ok()?
            .compacted
            .get(session_id)
            .cloned()
    }

    pub fn set_pending_compact(&self, session_id: &str) {
        if let Ok(Some(_g)) = self.try_lock(HOOK_LOCK_TIMEOUT_MS) {
            if let Ok(mut meta) = self.read_meta_unlocked() {
                meta.pending_compact.insert(session_id.to_string());
                let _ = self.write_meta_locked(&meta);
            }
        }
    }

    pub fn take_pending_compact(&self, session_id: &str) -> bool {
        let Ok(Some(_g)) = self.try_lock(HOOK_LOCK_TIMEOUT_MS) else {
            return false;
        };
        let Ok(mut meta) = self.read_meta_unlocked() else {
            return false;
        };
        let was_set = meta.pending_compact.remove(session_id);
        if was_set {
            let _ = self.write_meta_locked(&meta);
        }
        was_set
    }

    /// Returns `true` the first time `hint_key` is seen and records it.
    pub fn check_and_mark_hint(&self, hint_key: &str) -> bool {
        let Ok(Some(_g)) = self.try_lock(HOOK_LOCK_TIMEOUT_MS) else {
            return true;
        };
        let Ok(mut meta) = self.read_meta_unlocked() else {
            return true;
        };
        if meta.hints_sent.insert(hint_key.to_string()) {
            let _ = self.write_meta_locked(&meta);
            true
        } else {
            false
        }
    }

    pub fn note_bet(&self, session_id: &str, tool_key: &str, handle: &str) {
        if tool_key.is_empty() {
            return;
        }
        if let Ok(Some(_g)) = self.try_lock(HOOK_LOCK_TIMEOUT_MS) {
            if let Ok(mut meta) = self.read_meta_unlocked() {
                meta.active_bets
                    .entry(session_id.to_string())
                    .or_default()
                    .insert(tool_key.to_string(), handle.to_string());
                let _ = self.write_meta_locked(&meta);
            }
        }
    }

    pub fn has_bet(&self, session_id: &str, tool_key: &str) -> bool {
        self.read_meta_unlocked()
            .ok()
            .and_then(|m| {
                m.active_bets
                    .get(session_id)
                    .map(|b| b.contains_key(tool_key))
            })
            .unwrap_or(false)
    }

    pub fn is_lost_bet(&self, session_id: &str, tool_key: &str) -> bool {
        self.read_meta_unlocked()
            .ok()
            .and_then(|m| m.lost_bets.get(session_id).map(|b| b.contains(tool_key)))
            .unwrap_or(false)
    }

    pub fn mark_lost_bet(&self, session_id: &str, tool_key: &str) {
        if tool_key.is_empty() {
            return;
        }
        if let Ok(Some(_g)) = self.try_lock(HOOK_LOCK_TIMEOUT_MS) {
            if let Ok(mut meta) = self.read_meta_unlocked() {
                meta.lost_bets
                    .entry(session_id.to_string())
                    .or_default()
                    .insert(tool_key.to_string());
                let _ = self.write_meta_locked(&meta);
            }
        }
    }

    pub fn get_recall_seen(&self, session_id: &str) -> (HashSet<u64>, HashSet<u64>) {
        let Ok(meta) = self.read_meta_unlocked() else {
            return (HashSet::new(), HashSet::new());
        };
        let seqs = meta
            .recall_seen_seqs
            .get(session_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let srcs = meta
            .recall_seen_sources
            .get(session_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        (seqs, srcs)
    }

    pub fn add_recall_seen(&self, session_id: &str, seqs: &[u64], source_ids: &[u64]) {
        if seqs.is_empty() && source_ids.is_empty() {
            return;
        }
        if let Ok(Some(_g)) = self.try_lock(HOOK_LOCK_TIMEOUT_MS) {
            if let Ok(mut meta) = self.read_meta_unlocked() {
                let s_list = meta
                    .recall_seen_seqs
                    .entry(session_id.to_string())
                    .or_default();
                for &q in seqs {
                    if !s_list.contains(&q) {
                        s_list.push(q);
                    }
                }
                let src_list = meta
                    .recall_seen_sources
                    .entry(session_id.to_string())
                    .or_default();
                for &id in source_ids {
                    if !src_list.contains(&id) {
                        src_list.push(id);
                    }
                }
                let _ = self.write_meta_locked(&meta);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Internal search modes
    // -----------------------------------------------------------------------

    fn ordered_read(
        &self,
        rec: &SourceRecord,
        scope: &str,
        offset: usize,
    ) -> Result<SearchResponse> {
        let chunks = self.load_chunks(rec.id)?;
        let full_text = chunks
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let total = full_text.len();
        if offset >= total {
            return Ok(SearchResponse {
                text: format!(
                    "No more text past offset {offset} in {} ({total} B).",
                    rec.handle
                ),
                mode: "ordered".to_string(),
                scope: scope.to_string(),
                hit_count: 0,
                has_more: false,
                next_offset: None,
                next_after: None,
            });
        }

        // Move start forward to valid UTF-8 char boundary.
        let mut start = offset;
        while start < total && !full_text.is_char_boundary(start) {
            start += 1;
        }

        let header = format!(
            "Source {} ({}) in order, bytes {start}.. of {total} B:\n",
            rec.handle, rec.label
        );
        let footer_reserve = 96usize;
        let room = OUTPUT_CAP_BYTES.saturating_sub(header.len() + footer_reserve);
        let mut end = (start + room).min(total);
        while end > start && !full_text.is_char_boundary(end) {
            end -= 1;
        }
        let body = &full_text[start..end];
        let has_more = end < total;
        let next_offset = has_more.then_some(end);

        // Adaptive lost-bet detection: if caller paged >= 50% of a replaced
        // output in order, mark the tool key as a lost bet so future outputs
        // under OUTPUT_CAP_BYTES pass through whole.
        if end.saturating_mul(2) >= total {
            if let Some(ref bk) = rec.bet_key {
                self.mark_lost_bet(&rec.session_id, bk);
            }
        }

        let mut text = format!("{header}{body}");
        if has_more {
            text.push_str(&format!(
                "\nMore: search_context({{queries:[\"\"], scope:\"{scope}\", source:\"{}\", offset:{end}}})",
                rec.handle
            ));
        }

        Ok(SearchResponse {
            text: cap_utf8_bytes(&text, OUTPUT_CAP_BYTES),
            mode: "ordered".to_string(),
            scope: scope.to_string(),
            hit_count: 1,
            has_more,
            next_offset,
            next_after: None,
        })
    }

    fn search_json_source(
        &self,
        rec: &SourceRecord,
        queries: &[String],
        scope: &str,
        offset: usize,
    ) -> Result<Option<SearchResponse>> {
        let chunks = self.load_chunks(rec.id)?;
        let joined_tight = chunks
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("");
        let parsed = extract_json_array_rows(&joined_tight).or_else(|| {
            let joined_nl = chunks
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            extract_json_array_rows(&joined_nl)
        });
        let Some((objs, keys)) = parsed else {
            return Ok(None);
        };
        let row_texts: Vec<String> = objs
            .iter()
            .map(|o| serde_json::to_string(o).unwrap_or_default())
            .collect();

        let mut out = vec![format!("{} objects {{{}}}", objs.len(), keys.join(","))];
        let mut shown = 0usize;
        let mut has_more = false;
        let mut next_offset: Option<usize> = None;

        for q in queries {
            let scores = rank_texts_bm25(&row_texts, q, true);
            let mut order: Vec<usize> = scores
                .iter()
                .enumerate()
                .filter(|&(_, &s)| s > 0.0)
                .map(|(i, _)| i)
                .collect();
            order.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then_with(|| a.cmp(&b)));

            out.push(format!("Query \"{q}\":"));
            for &idx in order.iter().skip(offset).take(JSON_ROWS_PAGE) {
                let row = cap_utf8_bytes(&row_texts[idx], SNIPPET_MAX_BYTES);
                out.push(format!("{} [{idx}]: {row}", rec.handle));
                shown += 1;
            }
            if order.len() > offset + JSON_ROWS_PAGE {
                has_more = true;
                next_offset = Some(offset + JSON_ROWS_PAGE);
                out.push(format!(
                    "More: search_context({{queries:[\"{q}\"], scope:\"{scope}\", source:\"{}\", offset:{}}})",
                    rec.handle,
                    offset + JSON_ROWS_PAGE
                ));
            }
        }

        if shown == 0 && !has_more {
            return Ok(None);
        }

        Ok(Some(SearchResponse {
            text: cap_utf8_bytes(&out.join("\n"), OUTPUT_CAP_BYTES),
            mode: "json_rows".to_string(),
            scope: scope.to_string(),
            hit_count: shown,
            has_more,
            next_offset,
            next_after: None,
        }))
    }

    fn search_timeline(&self, req: &SearchRequest<'_>, scope: &str) -> Result<SearchResponse> {
        #[derive(Clone)]
        struct Entry {
            ts: u64,
            line: String,
        }

        let after = req.after.unwrap_or(0);
        let mut entries = Vec::new();

        for s in self.read_all_sources()? {
            if s.superseded || s.created_at_ms <= after {
                continue;
            }
            let ok_scope = match scope {
                "session" => s.session_id == req.session_id,
                "worktree" => s.worktree == req.worktree,
                _ => true,
            };
            if !ok_scope {
                continue;
            }
            if let Some(filter) = req.source.filter(|f| !f.trim().is_empty()) {
                if s.handle != filter && s.label != filter {
                    continue;
                }
            }
            entries.push(Entry {
                ts: s.created_at_ms,
                line: format!(
                    "[{}] {} ({}, {} B, {} chunks)",
                    s.created_at_ms, s.handle, s.label, s.bytes_total, s.chunk_count
                ),
            });
        }

        if req.source.filter(|f| !f.trim().is_empty()).is_none() {
            for e in self.read_all_events()? {
                if e.created_at_ms <= after {
                    continue;
                }
                let ok_scope = match scope {
                    "session" => e.session_id == req.session_id,
                    "worktree" => e.worktree == req.worktree,
                    _ => true,
                };
                if !ok_scope {
                    continue;
                }
                let summary = e
                    .body
                    .lines()
                    .next()
                    .or(e.path.as_deref())
                    .or(e.tool.as_deref())
                    .unwrap_or("");
                entries.push(Entry {
                    ts: e.created_at_ms,
                    line: format!(
                        "[{}] event #{} {} {}",
                        e.created_at_ms,
                        e.seq,
                        e.kind,
                        cap_utf8_bytes(summary, 120)
                    ),
                });
            }
        }

        entries.sort_by_key(|e| e.ts);
        if entries.is_empty() {
            return Ok(SearchResponse {
                text: format!("No timeline entries in scope \"{scope}\"."),
                mode: "timeline".to_string(),
                scope: scope.to_string(),
                hit_count: 0,
                has_more: false,
                next_offset: None,
                next_after: None,
            });
        }

        let mut lines = Vec::new();
        let mut used = 0usize;
        let mut last_ts = 0u64;
        let mut has_more = false;
        let mut i = 0;

        while i < entries.len() && lines.len() < TIMELINE_PAGE_SIZE {
            let ts = entries[i].ts;
            let mut group_lines = Vec::new();
            let mut group_bytes = 0usize;
            while i < entries.len() && entries[i].ts == ts {
                group_bytes += entries[i].line.len() + 1;
                group_lines.push(entries[i].line.clone());
                i += 1;
            }
            if !lines.is_empty() && used + group_bytes + 96 > OUTPUT_CAP_BYTES {
                has_more = true;
                break;
            }
            used += group_bytes;
            lines.extend(group_lines);
            last_ts = ts;
        }
        if i < entries.len() {
            has_more = true;
        }
        let next_after = has_more.then_some(last_ts);
        if let Some(after_ts) = next_after {
            lines.push(format!(
                "More: search_context({{queries:[], scope:\"{scope}\", sort:\"timeline\", after:{after_ts}}})"
            ));
        }

        Ok(SearchResponse {
            text: cap_utf8_bytes(&lines.join("\n"), OUTPUT_CAP_BYTES),
            mode: "timeline".to_string(),
            scope: scope.to_string(),
            hit_count: lines.len().saturating_sub(usize::from(has_more)),
            has_more,
            next_offset: None,
            next_after,
        })
    }

    // -----------------------------------------------------------------------
    // Internal locked writers & spool drain
    // -----------------------------------------------------------------------

    fn store_source_locked(
        &self,
        req: StoreSourceReq,
        chunks: Vec<ContextChunk>,
        now_ms: u64,
    ) -> Result<StoreSourceResult> {
        let mut sources = self.read_all_sources()?;
        let unchanged = false;

        if req.dedup_doc {
            // Check if the most recent active source with same (kind, label, worktree)
            // already holds identical chunk text.
            if let Some(existing) = sources.iter_mut().rev().find(|s| {
                !s.superseded
                    && s.kind == req.kind
                    && s.label == req.label
                    && s.worktree == req.worktree
            }) {
                if let Ok(prev_chunks) = self.load_chunks(existing.id) {
                    if prev_chunks == chunks {
                        existing.accessed_at_ms = now_ms;
                        let id = existing.id;
                        let handle = existing.handle.clone();
                        let count = existing.chunk_count;
                        write_jsonl(&self.dir.join("sources.jsonl"), &sources)?;
                        return Ok(StoreSourceResult {
                            id,
                            handle,
                            spooled: false,
                            unchanged: true,
                            chunk_count: count,
                        });
                    }
                }
            }
            for s in &mut sources {
                if !s.superseded
                    && s.kind == req.kind
                    && s.label == req.label
                    && s.worktree == req.worktree
                {
                    s.superseded = true;
                }
            }
        }

        let mut meta = self.read_meta_unlocked()?;
        let id = meta.next_source_id;
        meta.next_source_id = id + 1;
        let handle = format!("s{id}");
        if let Some(ref bk) = req.bet_key {
            if !bk.is_empty() {
                meta.active_bets
                    .entry(req.session_id.clone())
                    .or_default()
                    .insert(bk.clone(), handle.clone());
            }
        }

        let chunk_count = chunks.len();
        let chunk_json = serde_json::to_string(&chunks).context("serialize source chunks")?;
        atomic_write(
            &self.dir.join("sources").join(format!("{handle}.json")),
            &chunk_json,
        )?;

        let rec = SourceRecord {
            id,
            handle: handle.clone(),
            session_id: req.session_id,
            worktree: req.worktree,
            agent: req.agent,
            kind: req.kind,
            label: req.label,
            bytes_total: req.bytes_total,
            chunk_count,
            created_at_ms: now_ms,
            accessed_at_ms: now_ms,
            superseded: false,
            bet_key: req.bet_key,
        };

        if req.dedup_doc {
            sources.push(rec);
            write_jsonl(&self.dir.join("sources.jsonl"), &sources)?;
        } else {
            append_jsonl(&self.dir.join("sources.jsonl"), &rec)?;
        }
        self.write_meta_locked(&meta)?;

        Ok(StoreSourceResult {
            id,
            handle,
            spooled: false,
            unchanged,
            chunk_count,
        })
    }

    fn append_event_locked(&self, ev: NewJournalEvent, now_ms: u64) -> Result<u64> {
        let mut meta = self.read_meta_unlocked()?;
        let seq = meta.next_seq;
        meta.next_seq = seq + 1;
        if !ev.session_id.trim().is_empty() {
            meta.active_session = Some(ev.session_id.clone());
        }

        let record = JournalEvent {
            seq,
            session_id: ev.session_id,
            worktree: ev.worktree,
            agent: ev.agent,
            subagent: ev.subagent,
            kind: ev.kind,
            tool: ev.tool,
            key: ev.key,
            path: ev.path,
            ok: ev.ok,
            exit_code: ev.exit_code,
            bytes: ev.bytes,
            body: ev.body,
            turn: ev.turn,
            sandbox_bytes: ev.sandbox_bytes,
            returned_bytes: ev.returned_bytes,
            created_at_ms: now_ms,
        };
        append_jsonl(&self.dir.join("events.jsonl"), &record)?;
        self.write_meta_locked(&meta)?;
        Ok(seq)
    }

    fn write_spool_op(&self, op: &SpoolOp) -> Result<()> {
        let pending_dir = self.dir.join("pending");
        fs::create_dir_all(&pending_dir)?;
        let ts = now_epoch_ms();
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let path = pending_dir.join(format!("{ts}-{pid}-{nanos}.json"));
        let json = serde_json::to_string(op).context("serialize spool op")?;
        atomic_write(&path, &json)
    }

    fn drain_spool_locked(&self) {
        let pending_dir = self.dir.join("pending");
        let Ok(rd) = fs::read_dir(&pending_dir) else {
            return;
        };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        files.sort();

        for path in files {
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(op) = serde_json::from_str::<SpoolOp>(&raw) {
                let res = match op {
                    SpoolOp::Event { event, at_ms } => {
                        self.append_event_locked(event, at_ms).map(|_| ())
                    }
                    SpoolOp::Source { req, chunks, at_ms } => {
                        self.store_source_locked(req, chunks, at_ms).map(|_| ())
                    }
                };
                if res.is_ok() {
                    let _ = fs::remove_file(&path);
                }
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }

    fn read_meta_unlocked(&self) -> Result<StoreMeta> {
        let path = self.dir.join("meta.json");
        if !path.exists() {
            return Ok(StoreMeta::default());
        }
        let raw = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }

    fn write_meta_locked(&self, meta: &StoreMeta) -> Result<()> {
        let raw = serde_json::to_string_pretty(meta).context("serialize meta.json")?;
        atomic_write(&self.dir.join("meta.json"), &raw)
    }

    fn try_lock(&self, timeout_ms: u64) -> Result<Option<StoreLockGuard>> {
        let lock_path = self.dir.join("store.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("open lock {}", lock_path.display()))?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if try_flock_exclusive(&file) {
                return Ok(Some(StoreLockGuard { file }));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

struct StoreLockGuard {
    file: File,
}

impl Drop for StoreLockGuard {
    fn drop(&mut self) {
        unlock_flock(&self.file);
    }
}

#[cfg(unix)]
fn try_flock_exclusive(file: &File) -> bool {
    use std::os::unix::io::AsRawFd;
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

#[cfg(unix)]
fn unlock_flock(file: &File) {
    use std::os::unix::io::AsRawFd;
    unsafe {
        let _ = libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

#[cfg(not(unix))]
fn try_flock_exclusive(_file: &File) -> bool {
    true
}

#[cfg(not(unix))]
fn unlock_flock(_file: &File) {}

// ---------------------------------------------------------------------------
// Utility helpers
// ---------------------------------------------------------------------------

pub fn parse_source_handle(s: &str) -> Option<u64> {
    let rest = s.strip_prefix('s')?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u64>().ok()
}

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn resolve_context_base_dir() -> Result<PathBuf> {
    if let Ok(override_dir) = std::env::var("HELIOS_CONTEXT_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let pd = ProjectDirs::from("", "", "heliosdb-codekb-mcp")
        .ok_or_else(|| anyhow!("could not resolve XDG data directory for context store"))?;
    Ok(pd.data_dir().join("context"))
}

fn compute_scope_totals(events: &[&JournalEvent]) -> ScopeTotals {
    let calls = events.len() as u64;
    let produced_bytes: u64 = events.iter().map(|e| e.sandbox_bytes as u64).sum();
    let returned_bytes: u64 = events.iter().map(|e| e.returned_bytes as u64).sum();
    let saved_bytes = produced_bytes.saturating_sub(returned_bytes);
    ScopeTotals {
        calls,
        produced_bytes,
        returned_bytes,
        saved_bytes,
        reduction_pct: pct(saved_bytes, produced_bytes),
        est_tokens_saved: saved_bytes / 4,
    }
}

fn pct(saved: u64, produced: u64) -> f64 {
    if produced == 0 {
        0.0
    } else {
        ((saved as f64 / produced as f64) * 1000.0).round() / 10.0
    }
}

fn atomic_write(path: &Path, content: &str) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id(),
        nanos
    ));
    {
        let mut f = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(content.as_bytes())
            .with_context(|| format!("write {}", tmp.display()))?;
        f.flush()?;
    }
    fs::rename(&tmp, path).with_context(|| {
        let _ = fs::remove_file(&tmp);
        format!("rename {} -> {}", tmp.display(), path.display())
    })
}

fn read_jsonl<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    for line in reader.lines() {
        let Ok(line) = line else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(item) = serde_json::from_str::<T>(trimmed) {
            out.push(item);
        }
    }
    Ok(out)
}

fn append_jsonl<T: Serialize>(path: &Path, item: &T) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open {} for append", path.display()))?;
    let line = serde_json::to_string(item).context("serialize jsonl row")?;
    writeln!(file, "{line}").with_context(|| format!("append {}", path.display()))?;
    file.flush()?;
    Ok(())
}

fn write_jsonl<T: Serialize>(path: &Path, items: &[T]) -> Result<()> {
    let mut buf = String::new();
    for item in items {
        let line = serde_json::to_string(item).context("serialize jsonl row")?;
        buf.push_str(&line);
        buf.push('\n');
    }
    atomic_write(path, &buf)
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            total = total.saturating_add(dir_size_bytes(&path));
        } else if let Ok(meta) = entry.metadata() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// First 16 lowercase hex chars of SHA-256 over the canonical path string.
pub fn project_key_for_path(path: &Path) -> String {
    let digest = sha256(path.to_string_lossy().as_bytes());
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Pure-Rust FIPS 180-4 SHA-256 (avoids adding an extra crate dependency).
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx_chunk::{chunk_text, ChunkKind, MAX_CHUNK_BYTES};

    #[test]
    fn sha256_known_vector() {
        let digest = sha256(b"abc");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn parse_source_handle_roundtrip() {
        assert_eq!(parse_source_handle("s1"), Some(1));
        assert_eq!(parse_source_handle("s42"), Some(42));
        assert_eq!(parse_source_handle("s0"), Some(0));
        assert_eq!(parse_source_handle("foo"), None);
        assert_eq!(parse_source_handle("s1a"), None);
    }

    #[test]
    fn store_search_and_stats_roundtrip() {
        let td = tempfile::tempdir().unwrap();
        let store = ContextStore {
            project_key: "testproj00000000".to_string(),
            dir: td.path().to_path_buf(),
        };
        fs::create_dir_all(store.dir.join("sources")).unwrap();
        fs::create_dir_all(store.dir.join("pending")).unwrap();

        let text = "alpha line\n\nneedle_xyz_777 failure in parser\n\nomega line";
        let chunks = chunk_text(text, ChunkKind::Text, MAX_CHUNK_BYTES);
        let stored = store
            .store_source(
                StoreSourceReq {
                    session_id: "sess-1".to_string(),
                    worktree: "/tmp/ws".to_string(),
                    agent: "claude-code".to_string(),
                    kind: "sandbox".to_string(),
                    label: "run_sandbox:echo".to_string(),
                    bytes_total: text.len(),
                    dedup_doc: false,
                    bet_key: None,
                },
                chunks,
                DEFAULT_LOCK_TIMEOUT_MS,
            )
            .unwrap();
        assert_eq!(stored.handle, "s1");

        let resp = store
            .search(SearchRequest {
                session_id: "sess-1",
                worktree: "/tmp/ws",
                queries: &["needle_xyz_777".to_string()],
                scope: "session",
                source: Some("s1"),
                offset: 0,
                sort: "relevance",
                after: None,
            })
            .unwrap();
        assert!(resp.text.contains("needle_xyz_777"));

        store
            .append_event(
                NewJournalEvent {
                    session_id: "sess-1".to_string(),
                    worktree: "/tmp/ws".to_string(),
                    agent: "claude-code".to_string(),
                    subagent: None,
                    kind: "cmd".to_string(),
                    tool: Some("run_sandbox".to_string()),
                    key: Some("cmd:1".to_string()),
                    path: None,
                    ok: true,
                    exit_code: Some(0),
                    bytes: 1000,
                    body: "ok".to_string(),
                    turn: 1,
                    sandbox_bytes: 1000,
                    returned_bytes: 100,
                },
                DEFAULT_LOCK_TIMEOUT_MS,
            )
            .unwrap();

        let stats = store.compute_stats("sess-1", "claude-code").unwrap();
        assert_eq!(stats.session.saved_bytes, 900);
        assert_eq!(stats.session.reduction_pct, 90.0);
    }
}
