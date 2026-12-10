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
    let rows = match db.query(
        "SELECT node_id, body_vec FROM _hdb_code_symbols WHERE body_vec IS NOT NULL",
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
        let Some(Value::Vector(vec)) = row.values.get(1) else {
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

    let rocks = db.storage.db();
    let gate = Arc::clone(db.storage.write_gate());
    let _ = PersistentVectorIndex::drop_index(rocks.as_ref(), gate.as_ref(), SYMBOL_VEC_INDEX_ID);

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
        PersistentVectorIndex::create_with_pq(rocks, gate, SYMBOL_VEC_INDEX_ID, cfg, &training)
            .context("create_with_pq for symbol vector index")?
    } else {
        let cfg = PqHnswConfig::new(dim, DistanceMetric::L2);
        PersistentVectorIndex::create(rocks, gate, SYMBOL_VEC_INDEX_ID, cfg)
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
pub fn open_symbol_vector_index(db: &EmbeddedDatabase) -> Result<Option<PersistentVectorIndex>> {
    let rocks = db.storage.db();
    if !PersistentVectorIndex::exists(rocks.as_ref(), SYMBOL_VEC_INDEX_ID)
        .context("check persistent symbol vector index existence")?
    {
        return Ok(None);
    }
    let gate = Arc::clone(db.storage.write_gate());
    let idx = PersistentVectorIndex::open(rocks, gate, SYMBOL_VEC_INDEX_ID)
        .context("open persistent symbol vector index")?;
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
