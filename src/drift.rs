//! Automated documentation-drift detector (`helios(action="doc_drift")`
//! and `heliosdb-codekb-mcp drift`).
//!
//! Intersects doc-to-code bindings (`REFERENCES_ARTIFACT -> RESOLVES_TO`,
//! `MENTIONS`, and filename provenance matching) against documentation freshness
//! (`updated_at_epoch` / doc git timestamp) vs code/playbook commit timestamps.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use heliosdb_nano::{EmbeddedDatabase, Value};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::frontmatter::{lookup_doc_meta, parse_doc_rel_path_from_source_ref};

const MIN_DRIFT_SKEW_SECS: i64 = 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocDriftItem {
    pub doc_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_updated_at: Option<String>,
    pub doc_epoch: i64,
    pub code_path: String,
    pub code_epoch: i64,
    pub lag_seconds: i64,
    pub via: String,
    pub evidence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_meta: Option<JsonValue>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocDriftReport {
    pub stale_docs: Vec<DocDriftItem>,
    pub docs_checked: usize,
    pub links_checked: usize,
}

/// Inspect the KB for runbooks/docs referencing scripts, playbooks, or code
/// symbols modified after the doc's own `updated_at` (or git commit time).
pub fn detect_doc_drift(
    db: &EmbeddedDatabase,
    limit: usize,
    path_prefix: Option<&str>,
) -> Result<DocDriftReport> {
    let mut report = DocDriftReport::default();
    if limit == 0 {
        return Ok(report);
    }

    // 1. Gather per-doc and per-code timestamps cleanly without multi-table JOINs.
    let mut doc_epochs: HashMap<String, (i64, Option<String>)> = HashMap::new();
    let mut code_epochs: HashMap<String, i64> = HashMap::new();

    if db
        .query("SELECT 1 FROM _hdb_plugin_file_provenance LIMIT 1", &[])
        .is_ok()
    {
        if let Ok(rows) = db.query(
            "SELECT rel_path, file_kind, last_commit_epoch FROM _hdb_plugin_file_provenance",
            &[],
        ) {
            for r in rows {
                let (Some(rel), Some(kind)) = (as_str(r.values.first()), as_str(r.values.get(1)))
                else {
                    continue;
                };
                let Some(ep) = as_i64(r.values.get(2)) else {
                    continue;
                };
                if kind == "markdown" {
                    doc_epochs
                        .entry(rel)
                        .and_modify(|(prev, _)| *prev = (*prev).max(ep))
                        .or_insert((ep, None));
                } else {
                    code_epochs
                        .entry(rel)
                        .and_modify(|prev| *prev = (*prev).max(ep))
                        .or_insert(ep);
                }
            }
        }
    }

    // YAML frontmatter `updated_at_epoch` overrides filesystem/git fallback on the doc.
    if db
        .query("SELECT 1 FROM _hdb_plugin_doc_meta LIMIT 1", &[])
        .is_ok()
    {
        if let Ok(rows) = db.query(
            "SELECT rel_path, updated_at, updated_at_epoch FROM _hdb_plugin_doc_meta",
            &[],
        ) {
            for r in rows {
                let Some(rel) = as_str(r.values.first()) else {
                    continue;
                };
                let updated_at = as_str(r.values.get(1));
                if let Some(ep) = as_i64(r.values.get(2)) {
                    doc_epochs.insert(rel, (ep, updated_at));
                } else if let Some(u) = updated_at {
                    if let Some(entry) = doc_epochs.get_mut(&rel) {
                        entry.1 = Some(u);
                    }
                }
            }
        }
    }

    report.docs_checked = doc_epochs.len();
    if doc_epochs.is_empty() || code_epochs.is_empty() {
        return Ok(report);
    }

    // Index code paths by lowercase path & basename for fast resolution.
    let mut code_by_lower: HashMap<String, String> = HashMap::new();
    let mut code_by_base: HashMap<String, Vec<String>> = HashMap::new();
    for path in code_epochs.keys() {
        let lower = path.to_ascii_lowercase();
        code_by_lower.insert(lower.clone(), path.clone());
        if let Some(base) = Path::new(&lower).file_name().and_then(|s| s.to_str()) {
            code_by_base
                .entry(base.to_string())
                .or_default()
                .push(path.clone());
        }
    }

    // 2. Map graph nodes (`DocChunk`, `Artifact`, `CodeFile`, `code_symbol:*`).
    if db
        .query("SELECT 1 FROM _hdb_graph_nodes LIMIT 1", &[])
        .is_err()
    {
        return Ok(report);
    }

    let mut chunk_doc: HashMap<i64, String> = HashMap::new();
    let mut artifact_name: HashMap<i64, String> = HashMap::new();
    let mut code_node_path: HashMap<i64, String> = HashMap::new();

    for r in db.query(
        "SELECT node_id, node_kind, COALESCE(source_ref, ''), COALESCE(title, ''), COALESCE(text, '') FROM _hdb_graph_nodes",
        &[],
    )? {
        let (Some(nid), Some(kind), Some(sref), Some(title), Some(text)) = (
            as_i64(r.values.first()),
            as_str(r.values.get(1)),
            as_str(r.values.get(2)),
            as_str(r.values.get(3)),
            as_str(r.values.get(4)),
        ) else {
            continue;
        };
        match kind.as_str() {
            "DocChunk" => {
                if let Some(rel) = parse_doc_rel_path_from_source_ref(&sref) {
                    chunk_doc.insert(nid, rel.to_string());
                }
            }
            "Artifact" => {
                artifact_name.insert(nid, title);
            }
            "CodeFile" => {
                let path = if !text.is_empty() {
                    text
                } else {
                    sref.strip_prefix("code_file:").unwrap_or(&sref).to_string()
                };
                code_node_path.insert(nid, path);
            }
            _ => {}
        }
    }

    // Map `code_symbol:<sid>` -> `_hdb_code_files.path` cleanly via separate queries.
    if db
        .query("SELECT 1 FROM _hdb_code_symbols LIMIT 1", &[])
        .is_ok()
    {
        let mut fid_to_path: HashMap<i64, String> = HashMap::new();
        if let Ok(rows) = db.query("SELECT node_id, path FROM _hdb_code_files", &[]) {
            for r in rows {
                if let (Some(fid), Some(path)) = (as_i64(r.values.first()), as_str(r.values.get(1)))
                {
                    fid_to_path.insert(fid, path);
                }
            }
        }
        let mut sid_to_path: HashMap<String, String> = HashMap::new();
        if let Ok(rows) = db.query("SELECT node_id, file_id FROM _hdb_code_symbols", &[]) {
            for r in rows {
                if let (Some(sid), Some(fid)) = (as_i64(r.values.first()), as_i64(r.values.get(1)))
                {
                    if let Some(path) = fid_to_path.get(&fid) {
                        sid_to_path.insert(format!("code_symbol:{sid}"), path.clone());
                    }
                }
            }
        }
        if !sid_to_path.is_empty() {
            if let Ok(rows) = db.query(
                "SELECT node_id, source_ref FROM _hdb_graph_nodes WHERE source_ref LIKE 'code_symbol:%'",
                &[],
            ) {
                for r in rows {
                    if let (Some(nid), Some(sref)) =
                        (as_i64(r.values.first()), as_str(r.values.get(1)))
                    {
                        if let Some(path) = sid_to_path.get(&sref) {
                            code_node_path.insert(nid, path.clone());
                        }
                    }
                }
            }
        }
    }

    // 3. Walk `REFERENCES_ARTIFACT`, `RESOLVES_TO`, and `MENTIONS` edges.
    let mut doc_refs_artifact: Vec<(String, i64)> = Vec::new();
    let mut artifact_resolves_to: HashMap<i64, Vec<String>> = HashMap::new();
    let mut direct_doc_code_links: Vec<(String, String, &'static str, String)> = Vec::new();

    if let Ok(rows) = db.query(
        "SELECT from_node, to_node, edge_kind FROM _hdb_graph_edges WHERE edge_kind IN ('REFERENCES_ARTIFACT', 'RESOLVES_TO', 'MENTIONS')",
        &[],
    ) {
        for r in rows {
            let (Some(from_id), Some(to_id), Some(kind)) = (
                as_i64(r.values.first()),
                as_i64(r.values.get(1)),
                as_str(r.values.get(2)),
            ) else {
                continue;
            };
            match kind.as_str() {
                "REFERENCES_ARTIFACT" => {
                    if let Some(doc_rel) = chunk_doc.get(&from_id) {
                        doc_refs_artifact.push((doc_rel.clone(), to_id));
                    }
                }
                "RESOLVES_TO" => {
                    if let Some(code_rel) = code_node_path.get(&to_id) {
                        artifact_resolves_to
                            .entry(from_id)
                            .or_default()
                            .push(code_rel.clone());
                    }
                }
                "MENTIONS" => {
                    if let (Some(doc_rel), Some(code_rel)) =
                        (chunk_doc.get(&from_id), code_node_path.get(&to_id))
                    {
                        direct_doc_code_links.push((
                            doc_rel.clone(),
                            code_rel.clone(),
                            "MENTIONS",
                            code_rel.clone(),
                        ));
                    }
                }
                _ => {}
            }
        }
    }

    for (doc_rel, art_id) in doc_refs_artifact {
        let Some(art_label) = artifact_name.get(&art_id) else {
            continue;
        };
        if let Some(targets) = artifact_resolves_to.get(&art_id) {
            for target_code in targets {
                direct_doc_code_links.push((
                    doc_rel.clone(),
                    target_code.clone(),
                    "RESOLVES_TO",
                    art_label.clone(),
                ));
            }
        } else {
            // Fallback provenance name lookup for ops scripts ingested into `docs`
            let lower = art_label.to_ascii_lowercase();
            if let Some(exact) = code_by_lower.get(&lower) {
                direct_doc_code_links.push((
                    doc_rel,
                    exact.clone(),
                    "ARTIFACT_MATCH",
                    art_label.clone(),
                ));
            } else if let Some(base) = Path::new(&lower).file_name().and_then(|s| s.to_str()) {
                if let Some(matches) = code_by_base.get(base) {
                    if matches.len() == 1 {
                        direct_doc_code_links.push((
                            doc_rel,
                            matches[0].clone(),
                            "ARTIFACT_MATCH",
                            art_label.clone(),
                        ));
                    }
                }
            }
        }
    }

    let normalized_prefix = path_prefix
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_start_matches("./").to_ascii_lowercase());

    let mut seen_pairs: HashSet<(String, String)> = HashSet::new();
    let mut meta_cache: HashMap<String, Option<JsonValue>> = HashMap::new();
    let mut stale: Vec<DocDriftItem> = Vec::new();

    for (doc_path, code_path, via, evidence) in direct_doc_code_links {
        if let Some(ref pref) = normalized_prefix {
            let dp = doc_path.to_ascii_lowercase();
            let cp = code_path.to_ascii_lowercase();
            if !dp.starts_with(pref) && !cp.starts_with(pref) {
                continue;
            }
        }
        if !seen_pairs.insert((doc_path.clone(), code_path.clone())) {
            continue;
        }
        report.links_checked += 1;

        let Some(&(doc_epoch, ref doc_updated_at)) = doc_epochs.get(&doc_path) else {
            continue;
        };
        let Some(&code_epoch) = code_epochs.get(&code_path) else {
            continue;
        };
        let lag = code_epoch - doc_epoch;
        if lag > MIN_DRIFT_SKEW_SECS {
            let doc_meta = meta_cache
                .entry(doc_path.clone())
                .or_insert_with(|| lookup_doc_meta(db, &doc_path))
                .clone();
            stale.push(DocDriftItem {
                doc_path,
                doc_updated_at: doc_updated_at.clone(),
                doc_epoch,
                code_path,
                code_epoch,
                lag_seconds: lag,
                via: via.to_string(),
                evidence,
                doc_meta,
            });
        }
    }

    stale.sort_by(|a, b| {
        b.lag_seconds
            .cmp(&a.lag_seconds)
            .then_with(|| a.doc_path.cmp(&b.doc_path))
            .then_with(|| a.code_path.cmp(&b.code_path))
    });
    stale.truncate(limit);
    report.stale_docs = stale;

    Ok(report)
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
