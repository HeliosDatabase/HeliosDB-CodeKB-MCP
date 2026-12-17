//! Hybrid BM25 + dense vector RRF search over `DocChunk` nodes with
//! per-document diversity (`max_chunks_per_doc`), inherited `doc_meta`,
//! 1-hop graph expansion, and single-call `Artifact` reverse fan-out.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use heliosdb_nano::search::{hybrid_search, Bm25Index, FusionMethod, ScoredHit};
use heliosdb_nano::{EmbeddedDatabase, Value};
use serde_json::{json, Value as JsonValue};

use crate::artifacts::{extract_markdown_signals, ArtifactKind};
use crate::frontmatter::{
    lookup_doc_meta, parse_doc_rel_path_from_source_ref, strip_breadcrumb_header,
};

#[derive(Clone)]
struct DocNodeEntry {
    node_id: u64,
    source_ref: String,
    rel_path: String,
    title: String,
    text: String,
    start_line: Option<usize>,
    end_line: Option<usize>,
    breadcrumb: Option<String>,
}

struct CachedBm25 {
    count: usize,
    max_node_id: u64,
    total_text_bytes: u64,
    index: Arc<Bm25Index>,
    entries: HashMap<u64, DocNodeEntry>,
}

static DOC_BM25_CACHE: OnceLock<Mutex<HashMap<String, Arc<CachedBm25>>>> = OnceLock::new();

/// Ranked document search hit enriched with inherited YAML frontmatter (`doc_meta`),
/// line ranges, and optional 1-hop graph neighbors (`REFERENCES_ARTIFACT`, `DOC_LINKS_TO`, `MENTIONS`).
#[derive(Debug, Clone)]
pub struct DocSearchHit {
    pub node_id: i64,
    pub rel_path: String,
    pub source_ref: String,
    pub title: String,
    pub breadcrumb: Option<String>,
    pub snippet: String,
    pub score: f64,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    pub doc_meta: Option<JsonValue>,
    pub neighbors: Vec<JsonValue>,
}

/// Output of single-call operational artifact reverse fan-out.
#[derive(Debug, Clone)]
pub struct ArtifactFanoutResult {
    pub matched_artifacts: Vec<String>,
    pub references: Vec<JsonValue>,
    pub resolved_targets: Vec<JsonValue>,
}

fn load_or_refresh_bm25(db: &EmbeddedDatabase) -> Result<Arc<CachedBm25>> {
    let storage_key = format!(
        "{}@{}",
        db.storage.db().path().to_string_lossy(),
        db.current_branch()
    );
    let mut cur_count = 0usize;
    let mut cur_max = 0u64;
    let mut cur_text_bytes = 0u64;
    if let Ok(rows) = db.query(
        "SELECT count(*), COALESCE(MAX(node_id), 0), COALESCE(SUM(LENGTH(COALESCE(text, ''))), 0) FROM _hdb_graph_nodes WHERE node_kind = 'DocChunk'",
        &[],
    ) {
        if let Some(r) = rows.first() {
            cur_count = as_u64(r.values.first()).unwrap_or(0) as usize;
            cur_max = as_u64(r.values.get(1)).unwrap_or(0);
            cur_text_bytes = as_u64(r.values.get(2)).unwrap_or(0);
        }
    }

    let map = DOC_BM25_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock() {
        if let Some(cached) = guard.get(&storage_key) {
            if cached.count == cur_count
                && cached.max_node_id == cur_max
                && cached.total_text_bytes == cur_text_bytes
            {
                return Ok(Arc::clone(cached));
            }
        }
    }

    let index = Bm25Index::new();
    let mut entries = HashMap::with_capacity(cur_count);
    let mut actual_count = 0usize;
    let mut actual_max = 0u64;
    let mut actual_text_bytes = 0u64;

    if let Ok(rows) = db.query(
        "SELECT node_id, COALESCE(source_ref, ''), COALESCE(title, ''), COALESCE(text, ''), COALESCE(extra, '') \
         FROM _hdb_graph_nodes WHERE node_kind = 'DocChunk' ORDER BY node_id ASC",
        &[],
    ) {
        for r in rows {
            let Some(nid) = as_u64(r.values.first()) else {
                continue;
            };
            let source_ref = as_str(r.values.get(1)).unwrap_or_default();
            let title = as_str(r.values.get(2)).unwrap_or_default();
            let text = as_str(r.values.get(3)).unwrap_or_default();
            let extra_str = as_str(r.values.get(4)).unwrap_or_default();

            let extra_json: Option<JsonValue> = (!extra_str.is_empty())
                .then(|| serde_json::from_str(&extra_str).ok())
                .flatten();

            let rel_path = extra_json
                .as_ref()
                .and_then(|j| j["rel_path"].as_str())
                .map(str::to_string)
                .or_else(|| {
                    parse_doc_rel_path_from_source_ref(&source_ref).map(str::to_string)
                })
                .unwrap_or_else(|| source_ref.clone());

            let start_line = extra_json
                .as_ref()
                .and_then(|j| j["start_line"].as_u64())
                .map(|n| n as usize);
            let end_line = extra_json
                .as_ref()
                .and_then(|j| j["end_line"].as_u64())
                .map(|n| n as usize);
            let breadcrumb = extra_json
                .as_ref()
                .and_then(|j| j["breadcrumb"].as_str())
                .map(str::to_string);

            let indexed_doc = if title.is_empty() {
                text.clone()
            } else {
                format!("{title}\n{text}")
            };
            index.add_document(nid, &indexed_doc);
            actual_count += 1;
            actual_max = actual_max.max(nid);
            actual_text_bytes = actual_text_bytes.saturating_add(text.len() as u64);
            entries.insert(
                nid,
                DocNodeEntry {
                    node_id: nid,
                    source_ref,
                    rel_path,
                    title,
                    text,
                    start_line,
                    end_line,
                    breadcrumb,
                },
            );
        }
    }

    let built = Arc::new(CachedBm25 {
        count: actual_count,
        max_node_id: actual_max,
        total_text_bytes: actual_text_bytes,
        index: Arc::new(index),
        entries,
    });
    if let Ok(mut guard) = map.lock() {
        guard.insert(storage_key, Arc::clone(&built));
    }
    Ok(built)
}

/// Search `DocChunk` nodes via BM25 + persistent dense vector RRF fusion,
/// enforcing `max_chunks_per_doc` diversity and enriching hits with `doc_meta`
/// and 1-hop graph neighbors.
pub fn hybrid_doc_search(
    db: &EmbeddedDatabase,
    query: &str,
    limit: usize,
    max_chunks_per_doc: usize,
    hops: u32,
) -> Result<Vec<DocSearchHit>> {
    if query.trim().is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let cached = load_or_refresh_bm25(db)?;
    if cached.entries.is_empty() {
        return Ok(Vec::new());
    }

    let pool_k = (limit.saturating_mul(6)).clamp(24, 96);
    let bm25_raw = cached.index.score(query, Some(pool_k));
    let bm25_hits: Vec<ScoredHit> = bm25_raw
        .into_iter()
        .map(|s| ScoredHit {
            doc_id: s.doc_id,
            score: s.score,
            vector: None,
        })
        .collect();

    let vector_hits = vector_search_doc_chunks(db, query, pool_k);

    let mut ranked_ids: Vec<(u64, f64)> = if bm25_hits.is_empty() && vector_hits.is_empty() {
        substring_fallback(&cached.entries, query, pool_k)
    } else {
        hybrid_search(&bm25_hits, &vector_hits, FusionMethod::Rrf, 0.5, pool_k)
            .into_iter()
            .map(|h| (h.doc_id, h.score))
            .collect()
    };

    // If vector + BM25 both returned very little (e.g. non-tokenized acronym),
    // append substring fallback candidates not already present.
    if ranked_ids.len() < limit {
        let mut present: HashSet<u64> = ranked_ids.iter().map(|(id, _)| *id).collect();
        for (id, score) in substring_fallback(&cached.entries, query, pool_k) {
            if present.insert(id) {
                ranked_ids.push((id, score * 0.001));
            }
        }
    }

    // Enforce per-document diversity cap while building hit list.
    let mut per_doc_counts: HashMap<String, usize> = HashMap::new();
    let mut selected: Vec<(&DocNodeEntry, f64)> = Vec::with_capacity(limit);
    let mut overflow: Vec<(&DocNodeEntry, f64)> = Vec::new();

    for (doc_id, score) in ranked_ids {
        let Some(entry) = cached.entries.get(&doc_id) else {
            continue;
        };
        if max_chunks_per_doc > 0 {
            let count = per_doc_counts.entry(entry.rel_path.clone()).or_insert(0);
            if *count >= max_chunks_per_doc {
                overflow.push((entry, score));
                continue;
            }
            *count += 1;
        }
        selected.push((entry, score));
        if selected.len() >= limit {
            break;
        }
    }

    // Fill remaining slots from overflow only if distinct documents didn't reach `limit`.
    if selected.len() < limit {
        for (entry, score) in overflow {
            selected.push((entry, score));
            if selected.len() >= limit {
                break;
            }
        }
    }

    let hit_ids: Vec<i64> = selected.iter().map(|(e, _)| e.node_id as i64).collect();
    let neighbor_map = if hops > 0 && !hit_ids.is_empty() {
        load_one_hop_neighbors(db, &hit_ids)
    } else {
        HashMap::new()
    };

    let mut meta_cache: HashMap<String, Option<JsonValue>> = HashMap::new();
    let mut out = Vec::with_capacity(selected.len());
    for (entry, score) in selected {
        let doc_meta = meta_cache
            .entry(entry.rel_path.clone())
            .or_insert_with(|| lookup_doc_meta(db, &entry.rel_path))
            .clone();
        let neighbors = neighbor_map
            .get(&(entry.node_id as i64))
            .cloned()
            .unwrap_or_default();
        out.push(DocSearchHit {
            node_id: entry.node_id as i64,
            rel_path: entry.rel_path.clone(),
            source_ref: entry.source_ref.clone(),
            title: entry.title.clone(),
            breadcrumb: entry.breadcrumb.clone(),
            snippet: compact_snippet(&entry.text, 560),
            score,
            start_line: entry.start_line,
            end_line: entry.end_line,
            doc_meta,
            neighbors,
        });
    }

    Ok(out)
}

#[cfg(all(feature = "wrappers-semantic", feature = "code-embed"))]
fn vector_search_doc_chunks(db: &EmbeddedDatabase, query: &str, k: usize) -> Vec<ScoredHit> {
    let Ok(Some(idx)) = crate::semantic_index::open_doc_chunk_vector_index(db) else {
        return Vec::new();
    };
    if idx.is_empty() {
        return Vec::new();
    }
    let preset = crate::embedder::load_kb_embed_model(db);
    let Ok(embedder) = crate::embedder::cached_embedder(preset) else {
        return Vec::new();
    };
    let Ok(qvec) = embedder.embed_query(query) else {
        return Vec::new();
    };
    let ef = (k.saturating_mul(2)).clamp(32, 128);
    let Ok(raw) = idx.search(&qvec, k, ef) else {
        return Vec::new();
    };
    raw.into_iter()
        .map(|(nid, dist)| ScoredHit {
            doc_id: nid,
            score: 1.0 / (1.0 + f64::from(dist.max(0.0))),
            vector: None,
        })
        .collect()
}

#[cfg(not(all(feature = "wrappers-semantic", feature = "code-embed")))]
fn vector_search_doc_chunks(_db: &EmbeddedDatabase, _query: &str, _k: usize) -> Vec<ScoredHit> {
    Vec::new()
}

fn substring_fallback(
    entries: &HashMap<u64, DocNodeEntry>,
    query: &str,
    limit: usize,
) -> Vec<(u64, f64)> {
    let q_lower = query.trim().to_ascii_lowercase();
    let terms: Vec<String> = q_lower
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '.' && c != '-')
        .filter(|s| s.len() >= 2)
        .map(str::to_string)
        .collect();
    if terms.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(u64, f64)> = Vec::new();
    for entry in entries.values() {
        let hay = format!("{}\n{}", entry.title, entry.text).to_ascii_lowercase();
        let mut hits = 0usize;
        for t in &terms {
            if hay.contains(t) {
                hits += 1;
            }
        }
        if hits > 0 {
            scored.push((entry.node_id, hits as f64 / terms.len() as f64));
        }
    }
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    scored.truncate(limit);
    scored
}

fn load_one_hop_neighbors(db: &EmbeddedDatabase, node_ids: &[i64]) -> HashMap<i64, Vec<JsonValue>> {
    let mut map: HashMap<i64, Vec<JsonValue>> = HashMap::new();
    let csv = node_ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let mut edge_targets: Vec<(i64, i64, String)> = Vec::new();
    if let Ok(rows) = db.query(
        &format!(
            "SELECT from_node, to_node, edge_kind FROM _hdb_graph_edges \
             WHERE from_node IN ({csv}) AND edge_kind IN ('REFERENCES_ARTIFACT', 'DOC_LINKS_TO', 'MENTIONS')"
        ),
        &[],
    ) {
        for r in rows {
            if let (Some(f), Some(t), Some(k)) = (
                as_i64(r.values.first()),
                as_i64(r.values.get(1)),
                as_str(r.values.get(2)),
            ) {
                edge_targets.push((f, t, k));
            }
        }
    }
    if edge_targets.is_empty() {
        return map;
    }

    let mut target_ids: Vec<i64> = edge_targets.iter().map(|(_, t, _)| *t).collect();
    target_ids.sort_unstable();
    target_ids.dedup();

    let mut node_info: HashMap<i64, (String, String, String)> = HashMap::new();
    for batch in target_ids.chunks(200) {
        let tcsv = batch
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        if let Ok(rows) = db.query(
            &format!(
                "SELECT node_id, node_kind, COALESCE(title, ''), COALESCE(source_ref, '') \
                 FROM _hdb_graph_nodes WHERE node_id IN ({tcsv})"
            ),
            &[],
        ) {
            for r in rows {
                if let (Some(nid), Some(kind), Some(title), Some(sref)) = (
                    as_i64(r.values.first()),
                    as_str(r.values.get(1)),
                    as_str(r.values.get(2)),
                    as_str(r.values.get(3)),
                ) {
                    node_info.insert(nid, (kind, title, sref));
                }
            }
        }
    }

    for (from_id, to_id, edge_kind) in edge_targets {
        if let Some((kind, title, sref)) = node_info.get(&to_id) {
            let bucket = map.entry(from_id).or_default();
            if bucket.len() >= 4 {
                continue;
            }
            bucket.push(json!({
                "edge": edge_kind,
                "kind": kind,
                "title": title,
                "source_ref": sref,
            }));
        }
    }

    map
}

/// Perform a 1-call reverse fan-out when `query` references an indexed `Artifact`
/// node (`*.yml`, `*.bash`, `--flag`, `schema.table`, host FQDN, GitLab URL).
pub fn artifact_fanout_search(
    db: &EmbeddedDatabase,
    query: &str,
    limit: usize,
) -> Result<Option<ArtifactFanoutResult>> {
    if query.trim().is_empty() || limit == 0 {
        return Ok(None);
    }
    if db
        .query("SELECT 1 FROM _hdb_graph_nodes LIMIT 1", &[])
        .is_err()
    {
        return Ok(None);
    }

    // Collect candidate normalized tokens from extracted signals + backtick/quoted spans.
    let mut candidates: HashSet<String> = HashSet::new();
    let sig = extract_markdown_signals(query);
    for a in sig.artifacts {
        candidates.insert(a.canonical);
    }
    for span in extract_quoted_or_backtick_tokens(query) {
        let lower = span.to_ascii_lowercase();
        candidates.insert(lower.clone());
        if let Some(base) = lower.rsplit('/').next() {
            candidates.insert(base.to_string());
        }
    }
    if candidates.is_empty() {
        return Ok(None);
    }

    // Match Artifact nodes in DB cleanly without unbounded scans.
    let rows = db.query(
        "SELECT node_id, COALESCE(source_ref, ''), COALESCE(title, ''), COALESCE(text, '') \
         FROM _hdb_graph_nodes WHERE node_kind = 'Artifact'",
        &[],
    )?;
    if rows.is_empty() {
        return Ok(None);
    }

    let mut matched: Vec<(i64, String, String)> = Vec::new(); // (node_id, title, kind)
    for r in rows {
        let (Some(nid), Some(sref), Some(title), Some(kind)) = (
            as_i64(r.values.first()),
            as_str(r.values.get(1)),
            as_str(r.values.get(2)),
            as_str(r.values.get(3)),
        ) else {
            continue;
        };
        let title_lower = title.to_ascii_lowercase();
        let base_lower = title_lower.rsplit('/').next().unwrap_or(&title_lower);
        let sref_lower = sref.to_ascii_lowercase();
        let sref_tail = ArtifactKind::from_str_lossy(&kind)
            .and_then(|k| sref_lower.strip_prefix(&format!("artifact:{}:", k.as_str())))
            .unwrap_or(sref_lower.as_str());

        if candidates.contains(&title_lower)
            || candidates.contains(base_lower)
            || candidates.contains(sref_tail)
        {
            matched.push((nid, title, kind));
        }
    }

    if matched.is_empty() {
        return Ok(None);
    }

    let art_csv = matched
        .iter()
        .map(|(nid, _, _)| nid.to_string())
        .collect::<Vec<_>>()
        .join(", ");

    // Incoming DocChunk references
    let mut from_ids: Vec<i64> = Vec::new();
    let mut chunk_to_artifact: HashMap<i64, Vec<String>> = HashMap::new();
    let art_name_by_id: HashMap<i64, &str> = matched
        .iter()
        .map(|(nid, title, _)| (*nid, title.as_str()))
        .collect();

    for r in db.query(
        &format!(
            "SELECT from_node, to_node FROM _hdb_graph_edges \
             WHERE to_node IN ({art_csv}) AND edge_kind = 'REFERENCES_ARTIFACT'"
        ),
        &[],
    )? {
        if let (Some(fid), Some(tid)) = (as_i64(r.values.first()), as_i64(r.values.get(1))) {
            from_ids.push(fid);
            if let Some(name) = art_name_by_id.get(&tid) {
                chunk_to_artifact
                    .entry(fid)
                    .or_default()
                    .push((*name).to_string());
            }
        }
    }
    from_ids.sort_unstable();
    from_ids.dedup();

    // Group referencing chunks by distinct `rel_path` cleanly.
    let mut refs_by_doc: HashMap<String, JsonValue> = HashMap::new();
    let mut doc_order: Vec<String> = Vec::new();
    let mut meta_cache: HashMap<String, Option<JsonValue>> = HashMap::new();

    for batch in from_ids.chunks(200) {
        let fcsv = batch
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        for r in db.query(
            &format!(
                "SELECT node_id, COALESCE(source_ref, ''), COALESCE(title, ''), COALESCE(text, ''), COALESCE(extra, '') \
                 FROM _hdb_graph_nodes WHERE node_id IN ({fcsv}) ORDER BY node_id ASC"
            ),
            &[],
        )? {
            let (Some(nid), Some(sref), Some(title), Some(text), Some(extra_str)) = (
                as_i64(r.values.first()),
                as_str(r.values.get(1)),
                as_str(r.values.get(2)),
                as_str(r.values.get(3)),
                as_str(r.values.get(4)),
            ) else {
                continue;
            };
            let extra_json: Option<JsonValue> = (!extra_str.is_empty())
                .then(|| serde_json::from_str(&extra_str).ok())
                .flatten();
            let rel_path = extra_json
                .as_ref()
                .and_then(|j| j["rel_path"].as_str())
                .map(str::to_string)
                .or_else(|| parse_doc_rel_path_from_source_ref(&sref).map(str::to_string))
                .unwrap_or_else(|| sref.clone());

            if let std::collections::hash_map::Entry::Vacant(vacant) =
                refs_by_doc.entry(rel_path.clone())
            {
                let doc_meta = meta_cache
                    .entry(rel_path.clone())
                    .or_insert_with(|| lookup_doc_meta(db, &rel_path))
                    .clone();
                let mut item = json!({
                    "rel_path": rel_path,
                    "source_ref": sref,
                    "section": title,
                    "snippet": compact_snippet(&text, 320),
                    "artifacts": chunk_to_artifact.get(&nid).cloned().unwrap_or_default(),
                });
                if let Some(line) = extra_json.as_ref().and_then(|j| j["start_line"].as_u64()) {
                    item["start_line"] = json!(line);
                }
                if let Some(dm) = doc_meta {
                    item["doc_meta"] = dm;
                }
                doc_order.push(rel_path);
                vacant.insert(item);
            }
        }
    }

    let references: Vec<JsonValue> = doc_order
        .into_iter()
        .take(limit)
        .filter_map(|p| refs_by_doc.remove(&p))
        .collect();

    // Outgoing RESOLVES_TO targets
    let mut resolved_targets: Vec<JsonValue> = Vec::new();
    let mut resolve_ids: Vec<i64> = Vec::new();
    if let Ok(rows) = db.query(
        &format!(
            "SELECT to_node FROM _hdb_graph_edges WHERE from_node IN ({art_csv}) AND edge_kind = 'RESOLVES_TO'"
        ),
        &[],
    ) {
        for r in rows {
            if let Some(tid) = as_i64(r.values.first()) {
                resolve_ids.push(tid);
            }
        }
    }
    resolve_ids.sort_unstable();
    resolve_ids.dedup();
    if !resolve_ids.is_empty() {
        let rcsv = resolve_ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        if let Ok(rows) = db.query(
            &format!(
                "SELECT node_kind, COALESCE(source_ref, ''), COALESCE(title, ''), COALESCE(text, '') \
                 FROM _hdb_graph_nodes WHERE node_id IN ({rcsv})"
            ),
            &[],
        ) {
            for r in rows {
                if let (Some(kind), Some(sref), Some(title), Some(text)) = (
                    as_str(r.values.first()),
                    as_str(r.values.get(1)),
                    as_str(r.values.get(2)),
                    as_str(r.values.get(3)),
                ) {
                    let target_path = if kind == "CodeFile" && !text.is_empty() {
                        text
                    } else {
                        title
                    };
                    resolved_targets.push(json!({
                        "kind": kind,
                        "source_ref": sref,
                        "target": target_path,
                    }));
                }
            }
        }
    }

    Ok(Some(ArtifactFanoutResult {
        matched_artifacts: matched.into_iter().map(|(_, t, _)| t).collect(),
        references,
        resolved_targets,
    }))
}

fn extract_quoted_or_backtick_tokens(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for delim in ['`', '"', '\''] {
        let mut rest = query;
        while let Some(start) = rest.find(delim) {
            let after = &rest[start + 1..];
            if let Some(end) = after.find(delim) {
                let inner = after[..end].trim();
                if !inner.is_empty() && !inner.contains(char::is_whitespace) {
                    tokens.push(inner.to_string());
                }
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
    }
    tokens
}

fn compact_snippet(raw: &str, max_bytes: usize) -> String {
    let clean = raw.trim();
    let (header, body) = if clean.starts_with('[') {
        if let Some((first, rest)) = clean.split_once('\n') {
            (Some(first.trim()), strip_breadcrumb_header(rest).trim())
        } else {
            (None, clean)
        }
    } else {
        (None, clean)
    };

    let combined = match header {
        Some(h) if !body.is_empty() => format!("{h}\n{body}"),
        _ => clean.to_string(),
    };
    if combined.len() <= max_bytes {
        return combined;
    }
    let mut cut = max_bytes;
    while cut > 0 && !combined.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}...", combined[..cut].trim_end())
}

fn as_str(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn as_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Int8(n)) => Some(*n),
        Some(Value::Int4(n)) => Some(i64::from(*n)),
        Some(Value::Int2(n)) => Some(i64::from(*n)),
        _ => None,
    }
}

fn as_u64(v: Option<&Value>) -> Option<u64> {
    as_i64(v).and_then(|n| u64::try_from(n).ok())
}
