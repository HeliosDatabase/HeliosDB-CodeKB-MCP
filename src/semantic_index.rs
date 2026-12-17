//! Persistent PQ-HNSW vector index over `_hdb_code_symbols.body_vec`.
//!
//! Activated when `--features wrappers-semantic` is enabled (on by default
//! since v0.3.0). Stores a durable HNSW graph inside the KB's RocksDB
//! instance under [`SYMBOL_VEC_INDEX_ID`], optionally compressed with
//! Product Quantization (`num_subquantizers = dim / 4` via Nano 5.0's
//! `ProductQuantizerConfig::default_for_dimension`), so `helios_semantic_filter`
//! survives restarts with zero rebuild and pre-filters during graph traversal.

use std::sync::Arc;

use anyhow::{Context, Result};
use heliosdb_nano::vector::{DistanceMetric, PersistentVectorIndex, PqHnswConfig, Vector};
use heliosdb_nano::{EmbeddedDatabase, Value};

use crate::ingest::VectorCompression;

/// High fixed index id in RocksDB's vector-index keyspace, chosen so it
/// never collides with SQL `Catalog`-assigned auto-incrementing index IDs.
pub const SYMBOL_VEC_INDEX_ID: u64 = 0xC0DE_0001;
pub const DOC_CHUNK_VEC_INDEX_ID: u64 = 0xC0DE_0002;

fn fnv1a64(prefix: &[u8], branch: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in prefix.iter().chain(branch.as_bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Persistent symbol vector index ID scoped to `branch` (`"main"` -> [`SYMBOL_VEC_INDEX_ID`]).
#[must_use]
pub fn symbol_vec_index_id_for_branch(branch: &str) -> u64 {
    let b = branch.trim();
    if b.is_empty() || b == "main" {
        SYMBOL_VEC_INDEX_ID
    } else {
        0xC0DE_1000_0000_0000 | (fnv1a64(b"sym:", b) & 0x0000_0FFF_FFFF_FFFF)
    }
}

/// Persistent doc-chunk vector index ID scoped to `branch` (`"main"` -> [`DOC_CHUNK_VEC_INDEX_ID`]).
#[must_use]
pub fn doc_chunk_vec_index_id_for_branch(branch: &str) -> u64 {
    let b = branch.trim();
    if b.is_empty() || b == "main" {
        DOC_CHUNK_VEC_INDEX_ID
    } else {
        0xC0DE_2000_0000_0000 | (fnv1a64(b"doc:", b) & 0x0000_0FFF_FFFF_FFFF)
    }
}

/// Drop branch-specific persistent vector indexes (no-op for `"main"`).
pub fn drop_branch_vector_indexes(db: &EmbeddedDatabase, branch: &str) {
    let b = branch.trim();
    if b.is_empty() || b == "main" {
        return;
    }
    let rocks = db.storage.db();
    let gate = Arc::clone(db.storage.write_gate());
    let _ = PersistentVectorIndex::drop_index(
        rocks.as_ref(),
        gate.as_ref(),
        symbol_vec_index_id_for_branch(b),
    );
    let _ = PersistentVectorIndex::drop_index(
        rocks.as_ref(),
        gate.as_ref(),
        doc_chunk_vec_index_id_for_branch(b),
    );
}

/// Minimum vector count where `VectorCompression::Auto` enables Product
/// Quantization (`ProductQuantizer::train` requires at least `256` vectors).
const AUTO_PQ_THRESHOLD: usize = 1024;
const PQ_MIN_VECTORS: usize = 256;
const MAX_PQ_TRAINING_SAMPLES: usize = 16_384;

#[derive(Debug, Clone, Default)]
pub struct SemanticIndexStats {
    pub vectors: usize,
    pub dimension: usize,
    pub pq_active: bool,
    pub ram_vector_bytes: usize,
}

/// Build (or replace) the persistent vector index over `_hdb_code_symbols.body_vec`.
/// Returns `Ok(None)` when `body_vec` has not been populated yet.
pub fn build_symbol_vector_index(
    db: &EmbeddedDatabase,
    mode: VectorCompression,
) -> Result<Option<SemanticIndexStats>> {
    // Fetch `_hdb_code_files` separately to exclude Markdown pseudo-symbols
    // cleanly without hitting Nano's first-pass JOIN quirk.
    let mut non_md_file_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();
    if let Ok(file_rows) = db
        .query(
            "SELECT node_id, path, COALESCE(lang, '') FROM _hdb_code_files",
            &[],
        )
        .or_else(|_| db.query("SELECT node_id, path FROM _hdb_code_files", &[]))
    {
        for r in &file_rows {
            let Some(fid) = r.values.first().and_then(value_to_u64).map(|v| v as i64) else {
                continue;
            };
            let path = match r.values.get(1) {
                Some(Value::String(s)) => s.as_str(),
                _ => "",
            };
            let lang = match r.values.get(2) {
                Some(Value::String(s)) => s.as_str(),
                _ => "",
            };
            let is_md = lang.eq_ignore_ascii_case("markdown")
                || path.to_ascii_lowercase().ends_with(".md")
                || path.to_ascii_lowercase().ends_with(".markdown")
                || path.to_ascii_lowercase().ends_with(".mdx");
            if !is_md {
                non_md_file_ids.insert(fid);
            }
        }
    }
    let rows = match db.query(
        "SELECT node_id, file_id, body_vec FROM _hdb_code_symbols WHERE body_vec IS NOT NULL",
        &[],
    ) {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };

    let mut pairs: Vec<(u64, Vector)> = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(sid) = row.values.first().and_then(value_to_u64) else {
            continue;
        };
        let fid = row
            .values
            .get(1)
            .and_then(value_to_u64)
            .map(|v| v as i64)
            .unwrap_or(-1);
        if !non_md_file_ids.is_empty() && !non_md_file_ids.contains(&fid) {
            continue;
        }
        let Some(Value::Vector(vec)) = row.values.get(2) else {
            continue;
        };
        if vec.is_empty() {
            continue;
        }
        pairs.push((sid, vec.clone()));
    }
    if pairs.is_empty() {
        return Ok(None);
    }

    let dim = pairs[0].1.len();
    pairs.retain(|(_, v)| v.len() == dim);

    let branch = db.current_branch();
    let index_id = symbol_vec_index_id_for_branch(&branch);
    let rocks = db.storage.db();
    let gate = Arc::clone(db.storage.write_gate());
    let _ = PersistentVectorIndex::drop_index(rocks.as_ref(), gate.as_ref(), index_id);

    let want_pq = match mode {
        VectorCompression::Pq => true,
        VectorCompression::None => false,
        VectorCompression::Auto => pairs.len() >= AUTO_PQ_THRESHOLD,
    };
    let use_pq = if want_pq && pairs.len() < PQ_MIN_VECTORS {
        eprintln!(
            "ingest: {} symbol vectors < {PQ_MIN_VECTORS} PQ minimum; using exact persistent HNSW index",
            pairs.len()
        );
        false
    } else {
        want_pq
    };

    let idx = if use_pq {
        // Sample evenly up to MAX_PQ_TRAINING_SAMPLES for fast codebook training.
        let step = (pairs.len() / MAX_PQ_TRAINING_SAMPLES).max(1);
        let training: Vec<Vector> = pairs
            .iter()
            .step_by(step)
            .take(MAX_PQ_TRAINING_SAMPLES)
            .map(|(_, v)| v.clone())
            .collect();
        // PQ requires DistanceMetric::L2; equivalent to Cosine for L2-normalised BGE-Small vectors.
        let cfg = PqHnswConfig::new(dim, DistanceMetric::L2);
        PersistentVectorIndex::create_with_pq(rocks, gate, index_id, cfg, &training)
            .context("create_with_pq for symbol vector index")?
    } else {
        let cfg = PqHnswConfig::new(dim, DistanceMetric::L2);
        PersistentVectorIndex::create(rocks, gate, index_id, cfg)
            .context("create exact persistent symbol vector index")?
    };

    for (sid, vec) in &pairs {
        idx.insert(*sid, vec)
            .with_context(|| format!("insert symbol {sid} into persistent vector index"))?;
    }

    Ok(Some(SemanticIndexStats {
        vectors: idx.len(),
        dimension: dim,
        pq_active: idx.pq_active(),
        ram_vector_bytes: idx.ram_vector_bytes(),
    }))
}

/// Open an existing persistent symbol vector index if present on disk.
/// When active on a non-main branch that has not built its own index yet,
/// falls back to `main`'s index so downstream callers intersect with active branch rows.
pub fn open_symbol_vector_index(db: &EmbeddedDatabase) -> Result<Option<PersistentVectorIndex>> {
    let branch = db.current_branch();
    let index_id = symbol_vec_index_id_for_branch(&branch);
    let rocks = db.storage.db();
    let resolved_id = if PersistentVectorIndex::exists(rocks.as_ref(), index_id)
        .context("check persistent symbol vector index existence")?
    {
        index_id
    } else if branch != "main"
        && PersistentVectorIndex::exists(rocks.as_ref(), SYMBOL_VEC_INDEX_ID)
            .context("check main fallback symbol vector index existence")?
    {
        SYMBOL_VEC_INDEX_ID
    } else {
        return Ok(None);
    };
    let gate = Arc::clone(db.storage.write_gate());
    let idx = PersistentVectorIndex::open(rocks, gate, resolved_id)
        .context("open persistent symbol vector index")?;
    Ok(Some(idx))
}

/// Build (or rebuild) the persistent PQ-HNSW vector index (`DOC_CHUNK_VEC_INDEX_ID`)
/// over `_hdb_graph_nodes WHERE node_kind = 'DocChunk'` keyed by `node_id`.
#[cfg(feature = "code-embed")]
pub fn build_doc_chunk_vector_index(
    db: &EmbeddedDatabase,
    mode: VectorCompression,
    embedder: &crate::embedder::CodeKbEmbedder,
) -> Result<Option<SemanticIndexStats>> {
    let rows = match db.query(
        "SELECT node_id, COALESCE(text, '') FROM _hdb_graph_nodes WHERE node_kind = 'DocChunk' ORDER BY node_id ASC",
        &[],
    ) {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };

    let mut entries: Vec<(u64, String)> = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(nid) = row.values.first().and_then(value_to_u64) else {
            continue;
        };
        let text = match row.values.get(1) {
            Some(Value::String(s)) => s.trim(),
            _ => "",
        };
        if !text.is_empty() {
            entries.push((nid, text.to_string()));
        }
    }

    let branch = db.current_branch();
    let doc_index_id = doc_chunk_vec_index_id_for_branch(&branch);
    let rocks = db.storage.db();
    let gate = Arc::clone(db.storage.write_gate());
    let _ = PersistentVectorIndex::drop_index(rocks.as_ref(), gate.as_ref(), doc_index_id);

    if entries.is_empty() {
        return Ok(None);
    }

    let text_refs: Vec<&str> = entries.iter().map(|(_, t)| t.as_str()).collect();
    let vecs = embedder
        .embed_passages(&text_refs)
        .context("embed DocChunk passages for vector index")?;
    if vecs.len() != entries.len() {
        anyhow::bail!(
            "embed_passages count mismatch: expected {}, got {}",
            entries.len(),
            vecs.len()
        );
    }

    let mut pairs: Vec<(u64, Vector)> = entries
        .into_iter()
        .zip(vecs)
        .filter_map(|((nid, _), v)| (!v.is_empty()).then_some((nid, v)))
        .collect();
    if pairs.is_empty() {
        return Ok(None);
    }

    let dim = pairs[0].1.len();
    pairs.retain(|(_, v)| v.len() == dim);

    let want_pq = match mode {
        VectorCompression::Pq => true,
        VectorCompression::None => false,
        VectorCompression::Auto => pairs.len() >= AUTO_PQ_THRESHOLD,
    };
    let use_pq = if want_pq && pairs.len() < PQ_MIN_VECTORS {
        false
    } else {
        want_pq
    };

    let idx = if use_pq {
        let step = (pairs.len() / MAX_PQ_TRAINING_SAMPLES).max(1);
        let training: Vec<Vector> = pairs
            .iter()
            .step_by(step)
            .take(MAX_PQ_TRAINING_SAMPLES)
            .map(|(_, v)| v.clone())
            .collect();
        let cfg = PqHnswConfig::new(dim, DistanceMetric::L2);
        PersistentVectorIndex::create_with_pq(rocks, gate, doc_index_id, cfg, &training)
            .context("create_with_pq for doc chunk vector index")?
    } else {
        let cfg = PqHnswConfig::new(dim, DistanceMetric::L2);
        PersistentVectorIndex::create(rocks, gate, doc_index_id, cfg)
            .context("create exact persistent doc chunk vector index")?
    };

    for (nid, vec) in &pairs {
        idx.insert(*nid, vec)
            .with_context(|| format!("insert doc chunk {nid} into persistent vector index"))?;
    }

    Ok(Some(SemanticIndexStats {
        vectors: idx.len(),
        dimension: dim,
        pq_active: idx.pq_active(),
        ram_vector_bytes: idx.ram_vector_bytes(),
    }))
}

/// Open an existing persistent DocChunk vector index if present on disk.
/// Falls back to `main`'s index when reading a CoW branch without rebuilt vectors.
pub fn open_doc_chunk_vector_index(db: &EmbeddedDatabase) -> Result<Option<PersistentVectorIndex>> {
    let branch = db.current_branch();
    let doc_index_id = doc_chunk_vec_index_id_for_branch(&branch);
    let rocks = db.storage.db();
    let resolved_id = if PersistentVectorIndex::exists(rocks.as_ref(), doc_index_id)
        .context("check persistent doc chunk vector index existence")?
    {
        doc_index_id
    } else if branch != "main"
        && PersistentVectorIndex::exists(rocks.as_ref(), DOC_CHUNK_VEC_INDEX_ID)
            .context("check main fallback doc chunk vector index existence")?
    {
        DOC_CHUNK_VEC_INDEX_ID
    } else {
        return Ok(None);
    };
    let gate = Arc::clone(db.storage.write_gate());
    let idx = PersistentVectorIndex::open(rocks, gate, resolved_id)
        .context("open persistent doc chunk vector index")?;
    Ok(Some(idx))
}

fn value_to_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Int8(n) if *n >= 0 => Some(*n as u64),
        Value::Int4(n) if *n >= 0 => Some(*n as u64),
        Value::Int2(n) if *n >= 0 => Some(*n as u64),
        _ => None,
    }
}
