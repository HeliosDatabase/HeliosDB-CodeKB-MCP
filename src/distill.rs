//! Layer 3 — heuristic pre-distillation at ingest.
//!
//! Populates two plugin-owned tables that back the wrappers in
//! [`crate::wrappers`]:
//!
//! * `_hdb_plugin_symbol_cards` — per-symbol distilled card:
//!   signature + first-line docstring + a content hash for
//!   idempotency. Used by `helios_symbol_card` for the docstring
//!   field (LSP `hover` is the fallback for ad-hoc symbols).
//! * `_hdb_plugin_repomap_cards` — per-file Aider-style RepoMap row:
//!   PageRank score over the symbol call graph, projected to file
//!   level, plus a small JSON array of the file's top public
//!   symbols (name + signature). Used by `helios_repo_summary`.
//!
//! Algorithm summary:
//!
//! 1. **Symbol cards**: stream `_hdb_code_symbols` + the source file
//!    content from the plugin's `src` table, extract one heuristic
//!    "doc1l" line from the comment immediately preceding `line_start`,
//!    UPSERT a row keyed on `qualified`. Skip when the content_hash
//!    matches the existing row (idempotent re-run).
//! 2. **PageRank**: power-method iteration over the CALLS edges in
//!    `_hdb_code_symbol_refs` (kind = 'CALLS'), damping `d=0.85`,
//!    cap 50 iterations or L1-Δ < 1e-6. Symbol scores get projected
//!    to file-level by summing the scores of symbols in each file.
//! 3. **RepoMap cards**: write one row per file with the file-level
//!    PageRank and the top N symbols by signature length (proxy for
//!    public surface area). Layer 4 follow-up could weight by symbol
//!    PageRank instead.
//!
//! Phase 1 is heuristic-only — no LLM, no external service. Phase 2
//! adds an opt-in `--with-llm-distill` flag that calls a local model
//! for a 1-sentence purpose summary; see plan docs.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use heliosdb_nano::{EmbeddedDatabase, Value};

// Bulk-write tuning for parameterized multi-row upserts.
// 200 rows × 4 cols = 800 `$i` placeholders per statement (so full chunks
// share one SQL string and hit Nano's parameterized plan cache cleanly),
// wrapped in explicit BEGIN/COMMIT batches of 2,000 rows.
const UPSERT_ROWS_PER_STMT: usize = 200;
const DELETE_KEYS_PER_STMT: usize = 200;
const TX_ROWS_PER_COMMIT: usize = 2_000;
// Hard cap on per-row text fields. Distill cards are advisory; we'd
// rather trim an oversized signature on a UTF-8 char boundary than
// bloat stored card rows.
const MAX_FIELD_BYTES: usize = 4096;

#[derive(Debug, Default, Clone)]
pub struct DistillStats {
    pub symbols_scanned: usize,
    pub symbols_written: usize,
    pub symbols_unchanged: usize,
    pub files_written: usize,
    pub pagerank_iters: u32,
    pub pagerank_converged: bool,
}

const SYMBOL_CARDS_TABLE: &str = "_hdb_plugin_symbol_cards";
const REPOMAP_CARDS_TABLE: &str = "_hdb_plugin_repomap_cards";

// ---------------------------------------------------------------------------
// DDL — kept idempotent so re-running doesn't break on existing schema.
// ---------------------------------------------------------------------------

pub(crate) fn ensure_tables(db: &EmbeddedDatabase) -> Result<()> {
    db.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {SYMBOL_CARDS_TABLE} (
            qualified    TEXT PRIMARY KEY,
            signature    TEXT,
            doc1l        TEXT,
            content_hash TEXT
         )"
    ))
    .with_context(|| format!("create {SYMBOL_CARDS_TABLE}"))?;
    // Phase 2 column — best-effort add; avoid running ALTER TABLE when the
    // columns are already present (clean no-op on CoW branches too).
    if db
        .query(
            &format!("SELECT llm_summary, llm_model FROM {SYMBOL_CARDS_TABLE} LIMIT 1"),
            &[],
        )
        .is_err()
    {
        let _ = db.execute(&format!(
            "ALTER TABLE {SYMBOL_CARDS_TABLE} ADD COLUMN IF NOT EXISTS llm_summary TEXT"
        ));
        let _ = db.execute(&format!(
            "ALTER TABLE {SYMBOL_CARDS_TABLE} ADD COLUMN IF NOT EXISTS llm_model TEXT"
        ));
    }
    db.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {REPOMAP_CARDS_TABLE} (
            path         TEXT PRIMARY KEY,
            pagerank     DOUBLE PRECISION,
            top_symbols  TEXT
         )"
    ))
    .with_context(|| format!("create {REPOMAP_CARDS_TABLE}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Symbol cards — signature + first-line docstring + content_hash
// ---------------------------------------------------------------------------

/// Walk `_hdb_code_symbols`, derive a `doc1l` heuristic per symbol
/// from the source file's content, UPSERT one row per `qualified`
/// in `_hdb_plugin_symbol_cards`. Idempotent: matching `content_hash`
/// rows are left untouched.
pub fn build_symbol_cards(db: &EmbeddedDatabase) -> Result<DistillStats> {
    ensure_tables(db)?;
    let mut stats = DistillStats::default();

    // Pull existing cards for idempotency comparison. NOTE: the
    // engine's `query` path emits a parser warning + returns Err on
    // tables created mid-session in some scenarios; we tolerate that
    // and fall back to an empty map (a re-run then re-INSERTs every
    // row, hitting the PK guard — which is then handled by always
    // pairing the INSERTs with a DELETE-by-key in the bulk_upsert
    // path below).
    let existing: HashMap<String, String> = match db.query(
        &format!("SELECT qualified, content_hash FROM {SYMBOL_CARDS_TABLE}"),
        &[],
    ) {
        Ok(rows) => rows
            .iter()
            .filter_map(|r| {
                let q = tuple_str(r, 0);
                let h = tuple_str(r, 1);
                if q.is_empty() {
                    None
                } else {
                    Some((q, h))
                }
            })
            .collect(),
        Err(e) => {
            tracing::debug!("symbol_cards existing-load returned err (treating as empty): {e}");
            HashMap::new()
        }
    };
    tracing::debug!("build_symbol_cards: existing.len()={}", existing.len());

    // Load every src file's content once, build a per-file line index
    // keyed by path so the per-symbol comment lookup is O(1).
    let mut file_lines: HashMap<String, Vec<String>> = HashMap::new();
    if let Ok(rows) = db.query("SELECT path, content FROM src", &[]) {
        for row in &rows {
            let path = tuple_str(row, 0);
            let content = tuple_str(row, 1);
            if path.is_empty() {
                continue;
            }
            let lines: Vec<String> = content.lines().map(str::to_string).collect();
            file_lines.insert(path, lines);
        }
    }

    // Engine quirk: on the FIRST ingest pass, a SELECT with a JOIN
    // against `_hdb_code_symbols` returns 0 rows (observed in
    // bench/codekb-smoke runs; the same JOIN in build_repomap_cards
    // works because it runs after this function). Pull the two
    // tables separately and join in Rust — slower in theory but
    // reliable and tolerable at the corpus scales we care about.
    let sym_rows = db
        .query(
            "SELECT node_id, file_id, qualified, signature, line_start FROM _hdb_code_symbols",
            &[],
        )
        .context("fetch _hdb_code_symbols")?;
    let file_rows = db
        .query(
            "SELECT node_id, path, COALESCE(lang, '') FROM _hdb_code_files",
            &[],
        )
        .or_else(|_| db.query("SELECT node_id, path FROM _hdb_code_files", &[]))
        .context("fetch _hdb_code_files")?;
    let file_path: HashMap<i64, String> = file_rows
        .iter()
        .filter_map(|r| {
            let id = tuple_int(r, 0)?;
            let p = tuple_str(r, 1);
            let lang = tuple_str(r, 2);
            let is_md = lang.eq_ignore_ascii_case("markdown")
                || p.to_ascii_lowercase().ends_with(".md")
                || p.to_ascii_lowercase().ends_with(".markdown")
                || p.to_ascii_lowercase().ends_with(".mdx");
            if p.is_empty() || is_md {
                None
            } else {
                Some((id, p))
            }
        })
        .collect();
    stats.symbols_scanned = sym_rows.len();

    // Single-pass bulk write. Hash-gate filters unchanged symbols
    // before we ever touch the disk; the surviving (new + changed)
    // rows are streamed to a tempfile as one-INSERT-per-row batches
    // applied via `execute_batch` under `SET bulk_load_mode = true` —
    // same pattern as `crate::linker::link_mentions_bulk` (the engine
    // supports multi-row VALUES only for engine-managed tables like
    // `_hdb_graph_edges`). For changed rows we DELETE first since
    // `INSERT … ON CONFLICT` isn't on the engine's `execute_batch`
    // path (only `execute_params` supports it).
    //
    // `_hdb_code_symbols.qualified` is NOT unique (a struct + an impl
    // method can share a qualified prefix in some grammars; impls with
    // the same name appear once per inherent block). Dedup last-wins
    // via a HashMap before emitting upserts so multi-row ON CONFLICT
    // never sees duplicate keys within the same VALUES list.
    let mut staged: HashMap<String, (String, String, String)> = HashMap::new();
    let mut live_keys: HashSet<String> = HashSet::with_capacity(sym_rows.len());
    for row in &sym_rows {
        let _node_id = tuple_int(row, 0);
        let file_id = match tuple_int(row, 1) {
            Some(id) => id,
            None => continue,
        };
        let qualified = tuple_str(row, 2);
        let signature = tuple_str(row, 3);
        let line_start = tuple_int(row, 4).unwrap_or(0) as usize;
        if qualified.is_empty() {
            continue;
        }
        let Some(path) = file_path.get(&file_id) else {
            continue;
        };
        live_keys.insert(qualified.clone());
        let doc1l = file_lines
            .get(path)
            .map(|lines| extract_doc1l(lines, line_start))
            .unwrap_or_default();
        let hash = blake_hex(&format!("{signature}\n{doc1l}"));
        if existing.get(&qualified).is_some_and(|h| h == &hash) {
            stats.symbols_unchanged += 1;
            continue;
        }
        staged.insert(qualified, (cap(signature), cap(doc1l), hash));
    }

    // Drop large source/symbol maps before writing distilled cards.
    drop(file_lines);
    drop(file_path);
    drop(file_rows);
    drop(sym_rows);

    let stale_keys: Vec<String> = existing
        .keys()
        .filter(|k| !live_keys.contains(*k))
        .cloned()
        .collect();
    drop(existing);
    drop(live_keys);

    if staged.is_empty() && stale_keys.is_empty() {
        return Ok(stats);
    }

    let rows: Vec<Vec<Value>> = staged
        .into_iter()
        .map(|(q, (s, d, h))| {
            vec![
                Value::String(q),
                Value::String(s),
                Value::String(d),
                Value::String(h),
            ]
        })
        .collect();
    stats.symbols_written = rows.len();

    bulk_upsert(
        db,
        SYMBOL_CARDS_TABLE,
        "qualified",
        &["qualified", "signature", "doc1l", "content_hash"],
        &stale_keys,
        &rows,
    )?;
    Ok(stats)
}

/// RAII guard restoring bulk-load and FK-validation session toggles even
/// on early error returns.
struct BulkLoadGuard<'a> {
    db: &'a EmbeddedDatabase,
    bulk_enabled: bool,
    fk_disabled: bool,
}

impl<'a> BulkLoadGuard<'a> {
    fn enter(db: &'a EmbeddedDatabase) -> Self {
        let bulk_enabled = db.execute("SET bulk_load_mode = true").is_ok();
        let fk_disabled = db.execute("SET helios.fk_validation = 'off'").is_ok();
        Self {
            db,
            bulk_enabled,
            fk_disabled,
        }
    }
}

impl Drop for BulkLoadGuard<'_> {
    fn drop(&mut self) {
        if self.fk_disabled {
            let _ = self.db.execute("RESET helios.fk_validation");
        }
        if self.bulk_enabled {
            let _ = self.db.execute("SET bulk_load_mode = false");
        }
    }
}

fn build_delete_in_sql(table: &str, key_col: &str, count: usize) -> String {
    let mut sql = format!("DELETE FROM {table} WHERE {key_col} IN (");
    for i in 0..count {
        if i > 0 {
            sql.push(',');
        }
        sql.push('$');
        sql.push_str(&(i + 1).to_string());
    }
    sql.push(')');
    sql
}

fn build_multi_upsert_sql(table: &str, key_col: &str, cols: &[&str], n_rows: usize) -> String {
    let ncols = cols.len();
    let mut sql = format!("INSERT INTO {table} ({}) VALUES ", cols.join(", "));
    let mut idx = 1usize;
    for r in 0..n_rows {
        if r > 0 {
            sql.push_str(", ");
        }
        sql.push('(');
        for c in 0..ncols {
            if c > 0 {
                sql.push_str(", ");
            }
            sql.push('$');
            sql.push_str(&idx.to_string());
            idx += 1;
        }
        sql.push(')');
    }
    let updates: Vec<String> = cols
        .iter()
        .filter(|&&c| c != key_col)
        .map(|&c| format!("{c} = EXCLUDED.{c}"))
        .collect();
    if updates.is_empty() {
        sql.push_str(" ON CONFLICT DO NOTHING");
    } else {
        sql.push_str(" ON CONFLICT DO UPDATE SET ");
        sql.push_str(&updates.join(", "));
    }
    sql
}

/// Prune stale rows by key and upsert surviving rows using parameterized
/// multi-row `INSERT ... ON CONFLICT DO UPDATE` (preserving full UTF-8 and
/// multi-line signatures/docstrings), wrapped in explicit transactions under
/// `SET bulk_load_mode = true` and `SET helios.fk_validation = 'off'`.
fn bulk_upsert(
    db: &EmbeddedDatabase,
    table: &str,
    key_col: &str,
    cols: &[&str],
    delete_keys: &[String],
    rows: &[Vec<Value>],
) -> Result<()> {
    if rows.is_empty() && delete_keys.is_empty() {
        return Ok(());
    }
    let _guard = BulkLoadGuard::enter(db);

    if !delete_keys.is_empty() {
        let mut full_del_sql: Option<String> = None;
        for tx_chunk in delete_keys.chunks(TX_ROWS_PER_COMMIT) {
            let started = db.execute("BEGIN").is_ok();
            let res: Result<()> = (|| {
                for stmt_chunk in tx_chunk.chunks(DELETE_KEYS_PER_STMT) {
                    let tail_sql;
                    let sql = if stmt_chunk.len() == DELETE_KEYS_PER_STMT {
                        full_del_sql.get_or_insert_with(|| {
                            build_delete_in_sql(table, key_col, DELETE_KEYS_PER_STMT)
                        })
                    } else {
                        tail_sql = build_delete_in_sql(table, key_col, stmt_chunk.len());
                        &tail_sql
                    };
                    let params: Vec<Value> =
                        stmt_chunk.iter().cloned().map(Value::String).collect();
                    db.execute_params(sql, &params)
                        .with_context(|| format!("prune stale keys from {table}"))?;
                }
                Ok(())
            })();
            match res {
                Ok(()) => {
                    if started {
                        db.execute("COMMIT")
                            .with_context(|| format!("commit distill prune for {table}"))?;
                    }
                }
                Err(e) => {
                    if started {
                        let _ = db.execute("ROLLBACK");
                    }
                    return Err(e);
                }
            }
        }
    }

    if !rows.is_empty() {
        let ncols = cols.len();
        let mut full_upsert_sql: Option<String> = None;
        for tx_chunk in rows.chunks(TX_ROWS_PER_COMMIT) {
            let started = db.execute("BEGIN").is_ok();
            let res: Result<()> = (|| {
                for stmt_chunk in tx_chunk.chunks(UPSERT_ROWS_PER_STMT) {
                    let tail_sql;
                    let sql = if stmt_chunk.len() == UPSERT_ROWS_PER_STMT {
                        full_upsert_sql.get_or_insert_with(|| {
                            build_multi_upsert_sql(table, key_col, cols, UPSERT_ROWS_PER_STMT)
                        })
                    } else {
                        tail_sql = build_multi_upsert_sql(table, key_col, cols, stmt_chunk.len());
                        &tail_sql
                    };
                    let mut params = Vec::with_capacity(stmt_chunk.len() * ncols);
                    for row in stmt_chunk {
                        params.extend(row.iter().cloned());
                    }
                    db.execute_params(sql, &params).with_context(|| {
                        format!(
                            "parameterized multi-row upsert ({} rows) into {table}",
                            stmt_chunk.len()
                        )
                    })?;
                }
                Ok(())
            })();
            match res {
                Ok(()) => {
                    if started {
                        db.execute("COMMIT")
                            .with_context(|| format!("commit distill batch for {table}"))?;
                    }
                }
                Err(e) => {
                    if started {
                        let _ = db.execute("ROLLBACK");
                    }
                    return Err(e);
                }
            }
        }
    }

    Ok(())
}

/// Cap a text field at MAX_FIELD_BYTES on a UTF-8 char boundary without
/// mangling multibyte characters.
fn cap(s: String) -> String {
    if s.len() <= MAX_FIELD_BYTES {
        return s;
    }
    let mut end = MAX_FIELD_BYTES;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Pull up to 120 chars of the leading comment line(s) directly above
/// `line_start`. Recognises `///`, `//`, `#`, and `"""` prefixes —
/// covers Rust, Go, TypeScript, Python, shell, and most config syntax,
/// skipping blank lines and attribute/decorator lines (`#[`, `#![`, `@`).
///
/// `line_start` is 1-indexed (matches `_hdb_code_symbols.line_start`).
fn extract_doc1l(lines: &[String], line_start: usize) -> String {
    if line_start <= 1 || line_start > lines.len() {
        return String::new();
    }
    let mut idx = line_start - 2;
    loop {
        let trimmed = lines[idx].trim();
        if trimmed.is_empty()
            || trimmed.starts_with("#[")
            || trimmed.starts_with("#![")
            || trimmed.starts_with('@')
        {
            if idx == 0 {
                return String::new();
            }
            idx -= 1;
            continue;
        }
        break;
    }
    let candidate = lines[idx].trim();
    let body = if let Some(rest) = candidate.strip_prefix("///") {
        rest.trim()
    } else if let Some(rest) = candidate.strip_prefix("//") {
        rest.trim()
    } else if let Some(rest) = candidate.strip_prefix('#') {
        rest.trim()
    } else if let Some(rest) = candidate.strip_prefix("\"\"\"") {
        rest.trim_end_matches("\"\"\"").trim()
    } else {
        return String::new();
    };
    body.chars().take(120).collect()
}

// ---------------------------------------------------------------------------
// RepoMap cards — PageRank over CALLS edges projected to files
// ---------------------------------------------------------------------------

/// Compute PageRank over the symbol-level call graph, project to
/// file-level, and UPSERT one row per file with the rank + a small
/// JSON array of top symbols. Returns stats including convergence.
pub fn build_repomap_cards(db: &EmbeddedDatabase) -> Result<DistillStats> {
    ensure_tables(db)?;
    let mut stats = DistillStats::default();

    // Build the symbol → file map and a flat list of all symbol ids.
    let sym_rows = db
        .query(
            "SELECT s.node_id, f.path FROM _hdb_code_symbols s \
             JOIN _hdb_code_files f ON f.node_id = s.file_id",
            &[],
        )
        .context("fetch symbol → file map")?;

    let mut sym_to_file: HashMap<i64, String> = HashMap::with_capacity(sym_rows.len());
    let mut all_syms: Vec<i64> = Vec::with_capacity(sym_rows.len());
    for row in &sym_rows {
        let sid = tuple_int(row, 0);
        let path = tuple_str(row, 1);
        if let Some(sid) = sid {
            sym_to_file.insert(sid, path);
            all_syms.push(sid);
        }
    }
    let existing_paths: Vec<String> = db
        .query(&format!("SELECT path FROM {REPOMAP_CARDS_TABLE}"), &[])
        .ok()
        .map(|rows| {
            rows.iter()
                .map(|r| tuple_str(r, 0))
                .filter(|p| !p.is_empty())
                .collect()
        })
        .unwrap_or_default();

    if all_syms.is_empty() {
        if !existing_paths.is_empty() {
            bulk_upsert(
                db,
                REPOMAP_CARDS_TABLE,
                "path",
                &["path", "pagerank", "top_symbols"],
                &existing_paths,
                &[],
            )?;
        }
        return Ok(stats);
    }

    // Adjacency list: from_symbol → Vec<to_symbol>. Filter to
    // resolved CALLS edges only (unresolved have NULL to_symbol).
    let edge_rows = db
        .query(
            "SELECT from_symbol, to_symbol FROM _hdb_code_symbol_refs \
             WHERE kind = 'CALLS' AND to_symbol IS NOT NULL",
            &[],
        )
        .context("fetch CALLS edges")?;
    let mut out_edges: HashMap<i64, Vec<i64>> = HashMap::new();
    for row in &edge_rows {
        let from = match tuple_int(row, 0) {
            Some(v) => v,
            None => continue,
        };
        let to = match tuple_int(row, 1) {
            Some(v) => v,
            None => continue,
        };
        out_edges.entry(from).or_default().push(to);
    }

    let (ranks, iters, converged) = pagerank(&all_syms, &out_edges, 50, 0.85, 1e-6);
    stats.pagerank_iters = iters;
    stats.pagerank_converged = converged;

    // Project symbol scores onto files.
    let mut file_score: HashMap<String, f64> = HashMap::new();
    let mut file_syms: HashMap<String, Vec<i64>> = HashMap::new();
    for sid in &all_syms {
        let path = match sym_to_file.get(sid) {
            Some(p) => p.clone(),
            None => continue,
        };
        let score = ranks.get(sid).copied().unwrap_or(0.0);
        *file_score.entry(path.clone()).or_default() += score;
        file_syms.entry(path).or_default().push(*sid);
    }

    // Pull (name, signature) for every symbol once so we can build
    // per-file top-symbol arrays without N round-trips.
    let mut sym_card: HashMap<i64, (String, String, String)> = HashMap::new();
    if let Ok(rows) = db.query(
        "SELECT node_id, name, qualified, signature FROM _hdb_code_symbols",
        &[],
    ) {
        for row in &rows {
            if let Some(sid) = tuple_int(row, 0) {
                let name = tuple_str(row, 1);
                let qualified = tuple_str(row, 2);
                let sig = tuple_str(row, 3);
                sym_card.insert(sid, (name, qualified, sig));
            }
        }
    }

    // Pull doc1l from symbol_cards (already built by build_symbol_cards
    // if it ran earlier this pass) so the symbol_index detail mode has
    // a sentence per symbol.
    let mut sym_doc: HashMap<String, String> = HashMap::new();
    if let Ok(rows) = db.query(
        &format!("SELECT qualified, doc1l FROM {SYMBOL_CARDS_TABLE}"),
        &[],
    ) {
        for row in &rows {
            let q = tuple_str(row, 0);
            let d = tuple_str(row, 1);
            if !q.is_empty() {
                sym_doc.insert(q, d);
            }
        }
    }

    // Build structured Value rows for parameterized multi-row upsert
    // (preserves full UTF-8 and writes numeric pagerank directly).
    let live_paths: HashSet<String> = file_score.keys().cloned().collect();
    let stale_paths: Vec<String> = existing_paths
        .into_iter()
        .filter(|p| !live_paths.contains(p))
        .collect();
    drop(live_paths);

    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(file_score.len());
    for (path, score) in &file_score {
        let mut syms = file_syms.remove(path).unwrap_or_default();
        syms.sort_by(|a, b| {
            ranks
                .get(b)
                .copied()
                .unwrap_or(0.0)
                .partial_cmp(&ranks.get(a).copied().unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let top_n = syms.into_iter().take(10).collect::<Vec<_>>();
        let top_json = serde_json::Value::Array(
            top_n
                .iter()
                .map(|sid| {
                    let (name, qualified, signature) = sym_card.get(sid).cloned().unwrap_or((
                        String::new(),
                        String::new(),
                        String::new(),
                    ));
                    let doc1l = sym_doc.get(&qualified).cloned().unwrap_or_default();
                    serde_json::json!({
                        "name": name,
                        "qualified": qualified,
                        "signature": signature,
                        "doc1l": doc1l,
                    })
                })
                .collect(),
        );
        rows.push(vec![
            Value::String(path.clone()),
            Value::Float8(*score),
            Value::String(top_json.to_string()),
        ]);
    }

    drop(sym_card);
    drop(sym_doc);
    drop(file_syms);
    drop(file_score);
    drop(ranks);

    if !rows.is_empty() || !stale_paths.is_empty() {
        stats.files_written = rows.len();
        bulk_upsert(
            db,
            REPOMAP_CARDS_TABLE,
            "path",
            &["path", "pagerank", "top_symbols"],
            &stale_paths,
            &rows,
        )?;
    }

    Ok(stats)
}

// ---------------------------------------------------------------------------
// PageRank — power method
// ---------------------------------------------------------------------------

/// Iterative PageRank. Returns `(scores, iterations_used, converged)`.
///
/// `nodes`: list of every node id in the graph (used to seed the
/// uniform initial distribution AND to apply the teleport term to
/// sinks). `out_edges`: from-node → list of to-nodes for one edge type
/// (CALLS in this module's call site, but reusable). `max_iters`:
/// hard cap. `damping`: standard 0.85. `tol`: L1 convergence
/// threshold.
fn pagerank(
    nodes: &[i64],
    out_edges: &HashMap<i64, Vec<i64>>,
    max_iters: u32,
    damping: f64,
    tol: f64,
) -> (HashMap<i64, f64>, u32, bool) {
    let n = nodes.len() as f64;
    if n == 0.0 {
        return (HashMap::new(), 0, true);
    }
    let init = 1.0 / n;
    let mut rank: HashMap<i64, f64> = nodes.iter().map(|&v| (v, init)).collect();
    let mut next: HashMap<i64, f64> = HashMap::with_capacity(nodes.len());

    for iter in 1..=max_iters {
        next.clear();
        // Teleport baseline: every node gets (1-d)/N.
        let teleport = (1.0 - damping) / n;
        for &v in nodes {
            next.insert(v, teleport);
        }
        // Distribute current rank along out-edges; sinks contribute
        // their whole share via the teleport mass (added in bulk).
        let mut sink_mass = 0.0;
        for &v in nodes {
            let r = rank.get(&v).copied().unwrap_or(init);
            match out_edges.get(&v) {
                Some(targets) if !targets.is_empty() => {
                    let share = damping * r / targets.len() as f64;
                    for &t in targets {
                        *next.entry(t).or_default() += share;
                    }
                }
                _ => {
                    sink_mass += damping * r;
                }
            }
        }
        let sink_per = sink_mass / n;
        for v in next.values_mut() {
            *v += sink_per;
        }
        // L1 delta.
        let mut delta = 0.0;
        for &v in nodes {
            let a = rank.get(&v).copied().unwrap_or(init);
            let b = next.get(&v).copied().unwrap_or(init);
            delta += (a - b).abs();
        }
        std::mem::swap(&mut rank, &mut next);
        if delta < tol {
            return (rank, iter, true);
        }
    }
    (rank, max_iters, false)
}

// ---------------------------------------------------------------------------
// Helpers — Tuple field extraction + tiny hashing
// ---------------------------------------------------------------------------

fn tuple_str(row: &heliosdb_nano::Tuple, idx: usize) -> String {
    match row.get(idx) {
        Some(heliosdb_nano::Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn tuple_int(row: &heliosdb_nano::Tuple, idx: usize) -> Option<i64> {
    match row.get(idx) {
        Some(heliosdb_nano::Value::Int8(i)) => Some(*i),
        Some(heliosdb_nano::Value::Int4(i)) => Some(*i as i64),
        Some(heliosdb_nano::Value::Int2(i)) => Some(*i as i64),
        _ => None,
    }
}

/// Hex-encoded short stable hash of the input. Uses a tiny FNV-1a
/// implementation — we don't ship blake3 as a direct dep, and the
/// hash is for idempotency comparison only (not cryptographic).
pub(crate) fn blake_hex(input: &str) -> String {
    // FNV-1a 64-bit, then hex.
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in input.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

// ---------------------------------------------------------------------------
// Phase 2 — LLM-distilled symbol summaries (opt-in)
// ---------------------------------------------------------------------------

/// Configuration for the LLM-distill pass. Hosted by an OpenAI-compatible
/// `/v1/chat/completions` endpoint — typically a self-hosted Ollama
/// instance reachable over Tailscale (the original deployment target).
#[derive(Debug, Clone)]
pub struct LlmDistillOptions {
    /// Base URL with no trailing slash, e.g. `http://ollama:11434`.
    pub endpoint: String,
    /// Model tag, e.g. `qwen3-coder:30b`.
    pub model: String,
    /// Hard cap on summary tokens — applies PER SYMBOL inside a batch
    /// (the per-batch budget is `max_tokens * batch_size`). Most
    /// symbols summarise in ≤40 tokens; 80 leaves slack.
    pub max_tokens: u32,
    /// Optional per-call wall-time budget (seconds). 0 disables.
    pub timeout_secs: u64,
    /// Number of in-flight requests. 1 = serial; 4-8 typical for a
    /// 30B model behind a single GPU. Above 8 starts queuing.
    pub concurrency: usize,
    /// Hard cap on symbols to distill in one pass. 0 = no cap.
    /// Useful for incremental rollout on a large corpus where you
    /// want to ship the first 5k summaries today and the rest later.
    pub max_symbols: usize,
    /// Symbols per chat call. 1 = one prompt per symbol (slow). 8-10
    /// is the sweet spot on Qwen3-coder:30b — amortises the model-load
    /// overhead without bloating the prompt past ~2k tokens.
    pub batch_size: usize,
}

impl Default for LlmDistillOptions {
    fn default() -> Self {
        Self {
            endpoint: "http://ollama:11434".to_string(),
            model: "qwen3-coder:30b".to_string(),
            max_tokens: 80,
            timeout_secs: 120,
            concurrency: 4,
            max_symbols: 0,
            batch_size: 8,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct LlmDistillStats {
    pub candidates: usize,
    pub written: usize,
    pub unchanged: usize,
    pub failed: usize,
    pub total_prompt_tokens: u64,
    pub total_completion_tokens: u64,
}

/// Walk `_hdb_plugin_symbol_cards` rows that don't yet have an
/// `llm_summary` matching the current `(model, content_hash)` pair,
/// POST each one to the configured Ollama endpoint, store the
/// 1-sentence response back into the row. Skips rows whose existing
/// summary was generated by the SAME model + still-valid content_hash.
pub fn build_llm_summaries(
    db: &EmbeddedDatabase,
    opts: &LlmDistillOptions,
) -> Result<LlmDistillStats> {
    use std::sync::{Arc, Mutex};
    use std::thread;

    let mut stats = LlmDistillStats::default();

    // Snapshot every symbol card. We pull from THREE tables
    // separately and join in Rust — the engine's planner intermittently
    // returns 0 rows on multi-way JOINs against fresh-txn snapshots
    // (see the note in build_symbol_cards), and ordering by a JOIN
    // column makes the issue worse.
    //
    // Symbols are sorted by their containing file's PageRank
    // (descending) so `--llm-distill-max-symbols N` covers the most
    // important code first — a 2k-cap on a 178k-symbol corpus then
    // distills the API surface, not random utility functions.
    let card_rows = db
        .query(
            "SELECT qualified, signature, doc1l, content_hash, llm_summary, llm_model \
             FROM _hdb_plugin_symbol_cards",
            &[],
        )
        .context("fetch _hdb_plugin_symbol_cards")?;
    let sym_rows = db
        .query(
            "SELECT qualified, file_id, line_start, line_end FROM _hdb_code_symbols",
            &[],
        )
        .context("fetch _hdb_code_symbols")?;
    let file_rows = db
        .query("SELECT node_id, path FROM _hdb_code_files", &[])
        .context("fetch _hdb_code_files")?;
    let repomap_rows = db
        .query("SELECT path, pagerank FROM _hdb_plugin_repomap_cards", &[])
        .unwrap_or_default();

    // qualified → (file_id, line_start, line_end). Last-wins on
    // duplicate qualifieds (matches build_symbol_cards's HashMap
    // dedup behaviour).
    let mut sym_meta: HashMap<String, (i64, i64, i64)> = HashMap::with_capacity(sym_rows.len());
    for r in &sym_rows {
        let q = tuple_str(r, 0);
        if q.is_empty() {
            continue;
        }
        let fid = tuple_int(r, 1).unwrap_or(0);
        let ls = tuple_int(r, 2).unwrap_or(0);
        let le = tuple_int(r, 3).unwrap_or(0);
        sym_meta.insert(q, (fid, ls, le));
    }
    let file_path: HashMap<i64, String> = file_rows
        .iter()
        .filter_map(|r| {
            let id = tuple_int(r, 0)?;
            let p = tuple_str(r, 1);
            if p.is_empty() {
                None
            } else {
                Some((id, p))
            }
        })
        .collect();
    let file_pr: HashMap<String, f64> = repomap_rows
        .iter()
        .filter_map(|r| {
            let p = tuple_str(r, 0);
            if p.is_empty() {
                return None;
            }
            let pr = match r.get(1) {
                Some(heliosdb_nano::Value::Float8(f)) => *f,
                Some(heliosdb_nano::Value::Float4(f)) => *f as f64,
                _ => 0.0,
            };
            Some((p, pr))
        })
        .collect();

    // Build the snapshot list, attaching path + pagerank so we can
    // sort by it. Returned as Tuple-shape items so the rest of the
    // function flows like the old SELECT JOIN result.
    #[derive(Clone)]
    struct CardSnap {
        qualified: String,
        signature: String,
        doc1l: String,
        content_hash: String,
        llm_summary: String,
        llm_model: String,
        path: String,
        line_start: i64,
        line_end: i64,
        pagerank: f64,
    }
    let mut rows: Vec<CardSnap> = Vec::with_capacity(card_rows.len());
    for r in &card_rows {
        let qualified = tuple_str(r, 0);
        if qualified.is_empty() {
            continue;
        }
        let (file_id, line_start, line_end) = match sym_meta.get(&qualified) {
            Some(m) => *m,
            None => continue,
        };
        let path = match file_path.get(&file_id) {
            Some(p) => p.clone(),
            None => continue,
        };
        let pagerank = file_pr.get(&path).copied().unwrap_or(0.0);
        rows.push(CardSnap {
            qualified,
            signature: tuple_str(r, 1),
            doc1l: tuple_str(r, 2),
            content_hash: tuple_str(r, 3),
            llm_summary: tuple_str(r, 4),
            llm_model: tuple_str(r, 5),
            path,
            line_start,
            line_end,
            pagerank,
        });
    }
    // PageRank-descending. Stable sort on `qualified` as tiebreaker
    // for deterministic --max-symbols caps across runs.
    rows.sort_by(|a, b| {
        b.pagerank
            .partial_cmp(&a.pagerank)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.qualified.cmp(&b.qualified))
    });
    stats.candidates = rows.len();

    // Pre-load src.content so workers don't all hit the DB
    // concurrently for the same file.
    let mut file_lines: HashMap<String, Vec<String>> = HashMap::new();
    if let Ok(src_rows) = db.query("SELECT path, content FROM src", &[]) {
        for row in &src_rows {
            let path = tuple_str(row, 0);
            let content = tuple_str(row, 1);
            if !path.is_empty() {
                file_lines.insert(path, content.lines().map(str::to_string).collect());
            }
        }
    }

    // Build the work queue. Each item carries everything the worker
    // needs (no DB access from workers — engine isn't yet
    // concurrent-write-friendly anyway).
    #[derive(Clone)]
    #[allow(dead_code)] // content_hash is re-fetched single-threaded by the writer.
    struct Job {
        qualified: String,
        signature: String,
        doc1l: String,
        content_hash: String,
        body_excerpt: String,
    }
    impl SymbolPromptInput for Job {
        fn qualified(&self) -> &str {
            &self.qualified
        }
        fn signature(&self) -> &str {
            &self.signature
        }
        fn doc1l(&self) -> &str {
            &self.doc1l
        }
        fn body_excerpt(&self) -> &str {
            &self.body_excerpt
        }
    }

    let mut jobs: Vec<Job> = Vec::with_capacity(rows.len());
    for snap in &rows {
        // Idempotency: skip when the existing summary was generated
        // by THIS model from THIS content_hash (encoded into the
        // model-tagged hash we store).
        let model_hash = format!("{}|{}", opts.model, snap.content_hash);
        if !snap.llm_summary.is_empty() && snap.llm_model == model_hash {
            stats.unchanged += 1;
            continue;
        }

        let line_start = snap.line_start as usize;
        let line_end = snap.line_end as usize;
        // Body excerpt: up to 60 lines from the symbol's source range.
        // Keeps Ollama prompt small; Qwen3-coder 30B is fast on short
        // contexts but slows linearly past ~2k tokens.
        let body_excerpt = if line_start > 0 && line_end >= line_start {
            file_lines
                .get(&snap.path)
                .map(|lines| {
                    let from = line_start.saturating_sub(1);
                    let to = (line_end).min(lines.len()).min(from + 60);
                    lines
                        .get(from..to)
                        .map(|s| s.join("\n"))
                        .unwrap_or_default()
                })
                .unwrap_or_default()
        } else {
            String::new()
        };

        jobs.push(Job {
            qualified: snap.qualified.clone(),
            signature: snap.signature.clone(),
            doc1l: snap.doc1l.clone(),
            content_hash: snap.content_hash.clone(),
            body_excerpt,
        });
        if opts.max_symbols > 0 && jobs.len() >= opts.max_symbols {
            break;
        }
    }

    if jobs.is_empty() {
        return Ok(stats);
    }

    // Worker pool with batching: each thread pulls up to `batch_size`
    // jobs at a time, sends them as one numbered chat prompt, parses
    // the numbered output back to individual summaries. Cuts per-call
    // model-load overhead by ~batch_size×.
    let batch_size = opts.batch_size.max(1);
    let queue = Arc::new(Mutex::new(jobs.into_iter()));
    type WorkerResult = Option<(String, String, u64, u64)>;
    let mut handles = Vec::new();
    let opts_arc = Arc::new(opts.clone());
    for _ in 0..opts.concurrency.max(1) {
        let queue = Arc::clone(&queue);
        let opts = Arc::clone(&opts_arc);
        handles.push(thread::spawn(move || -> Vec<WorkerResult> {
            let mut out: Vec<WorkerResult> = Vec::new();
            loop {
                let batch: Vec<Job> = {
                    let mut q = match queue.lock() {
                        Ok(g) => g,
                        Err(_) => return out,
                    };
                    let mut b = Vec::with_capacity(batch_size);
                    for _ in 0..batch_size {
                        match q.next() {
                            Some(j) => b.push(j),
                            None => break,
                        }
                    }
                    b
                };
                if batch.is_empty() {
                    return out;
                }
                // Single-symbol fast path keeps the old prompt shape
                // (helps when batch_size = 1 for debugging).
                if batch.len() == 1 {
                    let j = &batch[0];
                    let prompt =
                        build_prompt(&j.qualified, &j.signature, &j.doc1l, &j.body_excerpt);
                    match call_ollama(
                        &opts.endpoint,
                        &opts.model,
                        &prompt,
                        opts.max_tokens,
                        opts.timeout_secs,
                    ) {
                        Ok((s, pt, ct)) => out.push(Some((j.qualified.clone(), s, pt, ct))),
                        Err(_) => out.push(None),
                    }
                    continue;
                }
                let prompt = build_batch_prompt(&batch);
                // Per-batch token budget: per-symbol cap × batch size,
                // plus 20 tokens of slack for numbering / newlines.
                let budget = opts.max_tokens * batch.len() as u32 + 20;
                match call_ollama(
                    &opts.endpoint,
                    &opts.model,
                    &prompt,
                    budget,
                    opts.timeout_secs,
                ) {
                    Ok((raw, pt, ct)) => {
                        let summaries = parse_batch_output(&raw, batch.len());
                        // Token accounting: split prompt + completion
                        // tokens proportionally so the per-symbol stats
                        // stay roughly comparable across batch sizes.
                        let per_pt = pt / batch.len() as u64;
                        let per_ct = ct / batch.len() as u64;
                        for (i, j) in batch.into_iter().enumerate() {
                            match summaries.get(i) {
                                Some(s) if !s.trim().is_empty() => {
                                    out.push(Some((j.qualified, s.clone(), per_pt, per_ct)))
                                }
                                _ => out.push(None),
                            }
                        }
                    }
                    Err(_) => {
                        for _ in 0..batch.len() {
                            out.push(None);
                        }
                    }
                }
            }
        }));
    }

    let mut all: Vec<WorkerResult> = Vec::new();
    for h in handles {
        if let Ok(mut v) = h.join() {
            all.append(&mut v);
        }
    }

    // Write back single-threaded (engine is single-writer).
    for r in all {
        match r {
            Some((qualified, summary, pt, ct)) => {
                let summary_trim = summary.trim().to_string();
                if summary_trim.is_empty() {
                    stats.failed += 1;
                    continue;
                }
                // Look up the content_hash so the persisted llm_model
                // tag matches what build_symbol_cards wrote. Use
                // parameterized query — the engine's plain `query`
                // path mangles SQL bytes when the literal contains
                // multibyte UTF-8 (e.g. em-dash in a doc heading).
                let row = db.query_params(
                    &format!("SELECT content_hash FROM {SYMBOL_CARDS_TABLE} WHERE qualified = $1"),
                    &[Value::String(qualified.clone())],
                );
                let content_hash = row
                    .ok()
                    .and_then(|rs| rs.first().map(|r| tuple_str(r, 0)))
                    .unwrap_or_default();
                let model_tag = format!("{}|{}", opts.model, content_hash);
                let update = format!(
                    "UPDATE {SYMBOL_CARDS_TABLE} SET llm_summary = $1, llm_model = $2 WHERE qualified = $3"
                );
                match db.execute_params(
                    &update,
                    &[
                        Value::String(summary_trim.clone()),
                        Value::String(model_tag.clone()),
                        Value::String(qualified.clone()),
                    ],
                ) {
                    Ok(_) => {
                        stats.written += 1;
                        stats.total_prompt_tokens += pt;
                        stats.total_completion_tokens += ct;
                    }
                    Err(_) => stats.failed += 1,
                }
            }
            None => stats.failed += 1,
        }
    }

    Ok(stats)
}

fn build_prompt(qualified: &str, signature: &str, doc1l: &str, body: &str) -> String {
    let mut p = String::new();
    p.push_str(
        "Summarise the following code symbol in EXACTLY ONE sentence. \
         Describe what it does at a high level — no parameter lists, no implementation notes, no preamble. \
         Reply with only the sentence and nothing else.\n\n",
    );
    p.push_str(&format!("Symbol: {qualified}\nSignature: {signature}\n"));
    if !doc1l.is_empty() {
        p.push_str(&format!("Existing one-line doc: {doc1l}\n"));
    }
    if !body.is_empty() {
        // Cap body at a hard ~3000 chars to keep prompts small.
        let cap: String = body.chars().take(3000).collect();
        p.push_str("Body:\n");
        p.push_str(&cap);
    }
    p
}

/// Multi-symbol prompt — asks for N numbered single-sentence summaries
/// in one round-trip. Body excerpts trimmed harder than single-symbol
/// prompts so the total prompt stays under ~3-4k tokens per batch.
fn build_batch_prompt(batch: &[impl SymbolPromptInput]) -> String {
    let n = batch.len();
    let mut p = format!(
        "Summarise EACH of the following {n} code symbols in EXACTLY ONE sentence. \
         Describe what each does at a high level — no parameter lists, no implementation notes. \
         Reply with EXACTLY {n} numbered lines, each `N. <one sentence>` and nothing else.\n\n"
    );
    let per_body_cap = (3000 / n.max(1)).max(200);
    for (i, sym) in batch.iter().enumerate() {
        let _ = std::fmt::Write::write_fmt(
            &mut p,
            format_args!(
                "{}. Symbol: {}\n   Signature: {}\n",
                i + 1,
                sym.qualified(),
                sym.signature()
            ),
        );
        let doc = sym.doc1l();
        if !doc.is_empty() {
            let _ = std::fmt::Write::write_fmt(
                &mut p,
                format_args!("   Existing one-line doc: {doc}\n"),
            );
        }
        let body = sym.body_excerpt();
        if !body.is_empty() {
            let cap: String = body.chars().take(per_body_cap).collect();
            let _ = std::fmt::Write::write_fmt(&mut p, format_args!("   Body:\n{}\n", cap));
        }
    }
    p
}

/// Parse the model's `N. <sentence>` numbered output back into a
/// Vec aligned with the input batch. Missing or malformed lines
/// become empty strings (caller treats those as failures).
fn parse_batch_output(raw: &str, expected: usize) -> Vec<String> {
    let mut out = vec![String::new(); expected];
    for line in raw.lines() {
        let line = line.trim_start();
        // Strip leading `N.` or `N)` numbering. Tolerate `**N.`,
        // `[N]`, etc. by walking until we find a digit run.
        let mut idx = 0usize;
        let bytes = line.as_bytes();
        while idx < bytes.len() && !bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx >= bytes.len() {
            continue;
        }
        let num_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        let n: usize = match line[num_start..idx].parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        // Skip the punctuation after the digits.
        while idx < bytes.len() && matches!(bytes[idx], b'.' | b')' | b':' | b' ' | b'\t') {
            idx += 1;
        }
        let rest = line[idx..].trim().trim_start_matches('*').trim();
        if n == 0 || n > expected {
            continue;
        }
        if out[n - 1].is_empty() {
            out[n - 1] = rest.to_string();
        }
    }
    out
}

/// Trait the batch prompt uses to read fields from each job entry.
/// Implemented for `Job` below.
trait SymbolPromptInput {
    fn qualified(&self) -> &str;
    fn signature(&self) -> &str;
    fn doc1l(&self) -> &str;
    fn body_excerpt(&self) -> &str;
}

fn call_ollama(
    endpoint: &str,
    model: &str,
    prompt: &str,
    max_tokens: u32,
    timeout_secs: u64,
) -> Result<(String, u64, u64)> {
    let url = format!("{}/v1/chat/completions", endpoint.trim_end_matches('/'));
    let body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "stream": false,
        "temperature": 0.0,
        "max_tokens": max_tokens,
        "options": { "temperature": 0.0, "num_predict": max_tokens },
    });
    let agent = if timeout_secs > 0 {
        ureq::AgentBuilder::new()
            .timeout(std::time::Duration::from_secs(timeout_secs))
            .build()
    } else {
        ureq::AgentBuilder::new().build()
    };
    let resp = agent
        .post(&url)
        .set("Content-Type", "application/json")
        .send_json(body)
        .map_err(|e| anyhow::anyhow!("ollama POST failed: {e}"))?;
    let v: serde_json::Value = resp
        .into_json()
        .map_err(|e| anyhow::anyhow!("ollama response parse failed: {e}"))?;
    let summary = v["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let prompt_tokens = v["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
    let completion_tokens = v["usage"]["completion_tokens"].as_u64().unwrap_or(0);
    Ok((summary, prompt_tokens, completion_tokens))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

pub(crate) fn ensure_atlas_table(db: &EmbeddedDatabase) -> anyhow::Result<()> {
    db.execute(
        "CREATE TABLE IF NOT EXISTS _hdb_plugin_atlas (\
            id           INT PRIMARY KEY, \
            generated_at BIGINT NOT NULL, \
            atlas_json   TEXT NOT NULL\
        )",
    )?;
    Ok(())
}

pub fn build_kb_atlas(db: &EmbeddedDatabase) -> anyhow::Result<serde_json::Value> {
    use std::collections::{BTreeMap, HashMap, HashSet};

    ensure_atlas_table(db)?;
    let _ = heliosdb_nano::graph_rag::schema::ensure_tables(db);

    let v_str = |v: Option<&Value>| match v {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    let v_i64 = |v: Option<&Value>| match v {
        Some(Value::Int8(n)) => Some(*n),
        Some(Value::Int4(n)) => Some(i64::from(*n)),
        _ => None,
    };

    #[derive(Clone)]
    struct GNode {
        id: i64,
        kind: String,
        source_ref: String,
        title: String,
        text: String,
    }

    let mut nodes: Vec<GNode> = Vec::new();
    let mut node_by_id: HashMap<i64, usize> = HashMap::new();
    if let Ok(rows) = db.query(
        "SELECT node_id, node_kind, COALESCE(source_ref, ''), COALESCE(title, ''), COALESCE(text, '') FROM _hdb_graph_nodes",
        &[],
    ) {
        for r in rows {
            if let (Some(id), Some(kind), Some(src), Some(title), Some(text)) = (
                v_i64(r.values.first()),
                v_str(r.values.get(1)),
                v_str(r.values.get(2)),
                v_str(r.values.get(3)),
                v_str(r.values.get(4)),
            ) {
                let idx = nodes.len();
                node_by_id.insert(id, idx);
                nodes.push(GNode {
                    id,
                    kind,
                    source_ref: src,
                    title,
                    text,
                });
            }
        }
    }

    let mut edge_list: Vec<(i64, i64, String)> = Vec::new();
    if let Ok(rows) = db.query(
        "SELECT from_node, to_node, edge_kind FROM _hdb_graph_edges",
        &[],
    ) {
        for r in rows {
            if let (Some(f), Some(t), Some(k)) = (
                v_i64(r.values.first()),
                v_i64(r.values.get(1)),
                v_str(r.values.get(2)),
            ) {
                edge_list.push((f, t, k));
            }
        }
    }

    let mut node_ids: Vec<i64> = nodes.iter().map(|n| n.id).collect();
    node_ids.sort_unstable();
    let mut out_edges_for_pr: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut in_deg: HashMap<i64, usize> = HashMap::new();
    let mut out_deg: HashMap<i64, usize> = HashMap::new();
    let mut artifact_ref_sources: HashMap<i64, HashSet<String>> = HashMap::new();
    let mut resolves_to_map: HashMap<i64, Vec<String>> = HashMap::new();

    for (f, t, kind) in &edge_list {
        out_edges_for_pr.entry(*f).or_default().push(*t);
        *out_deg.entry(*f).or_insert(0) += 1;
        *in_deg.entry(*t).or_insert(0) += 1;
        if kind == "REFERENCES_ARTIFACT" {
            if let Some(&fidx) = node_by_id.get(f) {
                if let Some(rel) =
                    crate::frontmatter::parse_doc_rel_path_from_source_ref(&nodes[fidx].source_ref)
                {
                    artifact_ref_sources
                        .entry(*t)
                        .or_default()
                        .insert(rel.to_string());
                }
            }
        } else if kind == "RESOLVES_TO" {
            if let Some(&tidx) = node_by_id.get(t) {
                let label = if !nodes[tidx].text.is_empty() && nodes[tidx].kind == "CodeFile" {
                    nodes[tidx].text.clone()
                } else if !nodes[tidx].title.is_empty() {
                    nodes[tidx].title.clone()
                } else {
                    nodes[tidx].source_ref.clone()
                };
                resolves_to_map.entry(*f).or_default().push(label);
            }
        }
    }

    let (pr_scores, _, _) = pagerank(&node_ids, &out_edges_for_pr, 20, 0.85, 1e-6);

    // Optional frontmatter metadata per doc file
    type DocMetaSummary = (Option<String>, Option<String>, Option<String>);
    let mut doc_meta_map: HashMap<String, DocMetaSummary> = HashMap::new();
    if db
        .query("SELECT 1 FROM _hdb_plugin_doc_meta LIMIT 1", &[])
        .is_ok()
    {
        if let Ok(rows) = db.query(
            "SELECT rel_path, title, source_url, updated_at FROM _hdb_plugin_doc_meta",
            &[],
        ) {
            for r in rows {
                if let Some(rel) = v_str(r.values.first()) {
                    doc_meta_map.insert(
                        rel,
                        (
                            v_str(r.values.get(1)),
                            v_str(r.values.get(2)),
                            v_str(r.values.get(3)),
                        ),
                    );
                }
            }
        }
    }

    // Aggregate per-doc scores and degrees
    #[derive(Default)]
    struct DocAgg {
        score: f64,
        chunks: usize,
        in_degree: usize,
        out_degree: usize,
        fallback_title: Option<String>,
    }
    let mut doc_aggs: BTreeMap<String, DocAgg> = BTreeMap::new();
    let mut doc_sections = 0u64;
    let mut doc_chunks = 0u64;
    let mut artifact_count = 0u64;
    let mut code_symbol_nodes = 0u64;
    let mut doc_link_count = 0u64;
    let mut artifact_ref_count = 0u64;
    let mut resolved_artifact_count = 0u64;

    for (_, _, k) in &edge_list {
        match k.as_str() {
            "DOC_LINKS_TO" => doc_link_count += 1,
            "REFERENCES_ARTIFACT" => artifact_ref_count += 1,
            "RESOLVES_TO" => resolved_artifact_count += 1,
            _ => {}
        }
    }

    for n in &nodes {
        match n.kind.as_str() {
            "DocSection" => doc_sections += 1,
            "DocChunk" => {
                doc_chunks += 1;
                if let Some(rel) =
                    crate::frontmatter::parse_doc_rel_path_from_source_ref(&n.source_ref)
                {
                    let e = doc_aggs.entry(rel.to_string()).or_default();
                    e.score += pr_scores.get(&n.id).copied().unwrap_or(0.0);
                    e.chunks += 1;
                    e.in_degree += in_deg.get(&n.id).copied().unwrap_or(0);
                    e.out_degree += out_deg.get(&n.id).copied().unwrap_or(0);
                    if e.fallback_title.is_none() && !n.title.is_empty() {
                        e.fallback_title = Some(n.title.clone());
                    }
                }
            }
            "Artifact" => artifact_count += 1,
            _ if n.source_ref.starts_with("code_symbol:") => code_symbol_nodes += 1,
            _ => {}
        }
        if n.kind == "DocSection" {
            if let Some(rel) = crate::frontmatter::parse_doc_rel_path_from_source_ref(&n.source_ref)
            {
                let e = doc_aggs.entry(rel.to_string()).or_default();
                e.score += pr_scores.get(&n.id).copied().unwrap_or(0.0);
                e.in_degree += in_deg.get(&n.id).copied().unwrap_or(0);
                e.out_degree += out_deg.get(&n.id).copied().unwrap_or(0);
            }
        }
    }

    // Ensure doc files present only in `_hdb_plugin_doc_meta` also show up cleanly.
    for rel in doc_meta_map.keys() {
        doc_aggs.entry(rel.clone()).or_default();
    }

    let mut top_doc_hubs: Vec<serde_json::Value> = doc_aggs
        .iter()
        .map(|(rel, agg)| {
            let (m_title, m_url, m_upd) = doc_meta_map
                .get(rel)
                .cloned()
                .unwrap_or((None, None, None));
            let mut item = serde_json::json!({
                "rel_path": rel,
                "title": m_title.or_else(|| agg.fallback_title.clone()).unwrap_or_else(|| rel.clone()),
                "score": ((agg.score * 10000.0).round()) / 10000.0,
                "chunks": agg.chunks,
                "in_degree": agg.in_degree,
                "out_degree": agg.out_degree,
            });
            if let Some(u) = m_url {
                item["source_url"] = serde_json::json!(u);
            }
            if let Some(upd) = m_upd {
                item["updated_at"] = serde_json::json!(upd);
            }
            item
        })
        .collect();
    top_doc_hubs.sort_by(|a, b| {
        let sa = a["score"].as_f64().unwrap_or(0.0);
        let sb = b["score"].as_f64().unwrap_or(0.0);
        sb.partial_cmp(&sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b["in_degree"]
                    .as_u64()
                    .unwrap_or(0)
                    .cmp(&a["in_degree"].as_u64().unwrap_or(0))
            })
            .then_with(|| {
                a["rel_path"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["rel_path"].as_str().unwrap_or(""))
            })
    });
    top_doc_hubs.truncate(12);

    let mut top_artifacts: Vec<serde_json::Value> = nodes
        .iter()
        .filter(|n| n.kind == "Artifact")
        .map(|n| {
            let docs: usize = artifact_ref_sources.get(&n.id).map_or(0, HashSet::len);
            let mut resolved = resolves_to_map.get(&n.id).cloned().unwrap_or_default();
            resolved.sort();
            resolved.dedup();
            serde_json::json!({
                "name": n.title,
                "kind": n.text,
                "doc_count": docs,
                "ref_count": in_deg.get(&n.id).copied().unwrap_or(0),
                "resolved_to": resolved,
            })
        })
        .collect();
    top_artifacts.sort_by(|a, b| {
        b["doc_count"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["doc_count"].as_u64().unwrap_or(0))
            .then_with(|| {
                b["ref_count"]
                    .as_u64()
                    .unwrap_or(0)
                    .cmp(&a["ref_count"].as_u64().unwrap_or(0))
            })
            .then_with(|| {
                a["name"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["name"].as_str().unwrap_or(""))
            })
    });
    top_artifacts.truncate(15);

    let mut top_code_hubs: Vec<serde_json::Value> = Vec::new();
    if db
        .query("SELECT 1 FROM _hdb_plugin_symbol_cards LIMIT 1", &[])
        .is_ok()
    {
        if let Ok(rows) = db.query(
            "SELECT symbol_id, card FROM _hdb_plugin_symbol_cards ORDER BY pagerank DESC, caller_count DESC LIMIT 10",
            &[],
        ) {
            for r in rows {
                if let (Some(sid), Some(card_str)) =
                    (v_i64(r.values.first()), v_str(r.values.get(1)))
                {
                    if let Ok(mut card) = serde_json::from_str::<serde_json::Value>(&card_str) {
                        card["symbol_id"] = serde_json::json!(sid);
                        top_code_hubs.push(card);
                    }
                }
            }
        }
    }

    // Directory topic clusters combining docs and non-Markdown code files
    let mut dir_counts: HashMap<String, (usize, usize)> = HashMap::new(); // dir -> (docs, code_files)
    for rel in doc_aggs.keys() {
        let dir = std::path::Path::new(rel)
            .parent()
            .and_then(|p| p.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(".");
        dir_counts.entry(dir.to_string()).or_default().0 += 1;
    }
    if db
        .query("SELECT 1 FROM _hdb_code_files LIMIT 1", &[])
        .is_ok()
    {
        if let Ok(rows) = db
            .query("SELECT path, COALESCE(lang, '') FROM _hdb_code_files", &[])
            .or_else(|_| db.query("SELECT path FROM _hdb_code_files", &[]))
        {
            for r in rows {
                if let Some(p) = v_str(r.values.first()) {
                    let lang = v_str(r.values.get(1)).unwrap_or_default();
                    let is_md = lang.eq_ignore_ascii_case("markdown")
                        || p.to_ascii_lowercase().ends_with(".md")
                        || p.to_ascii_lowercase().ends_with(".markdown")
                        || p.to_ascii_lowercase().ends_with(".mdx");
                    if is_md {
                        continue;
                    }
                    let dir = std::path::Path::new(&p)
                        .parent()
                        .and_then(|d| d.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(".");
                    dir_counts.entry(dir.to_string()).or_default().1 += 1;
                }
            }
        }
    }
    let mut directory_clusters: Vec<serde_json::Value> = dir_counts
        .into_iter()
        .map(|(dir, (docs, code))| {
            serde_json::json!({
                "dir": dir,
                "docs": docs,
                "code_files": code,
                "total": docs + code,
            })
        })
        .collect();
    directory_clusters.sort_by(|a, b| {
        b["total"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["total"].as_u64().unwrap_or(0))
            .then_with(|| {
                a["dir"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["dir"].as_str().unwrap_or(""))
            })
    });
    directory_clusters.truncate(12);

    let now_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0i64, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));

    let atlas = serde_json::json!({
        "generated_at": now_epoch,
        "counts": {
            "doc_files": doc_aggs.len(),
            "doc_sections": doc_sections,
            "doc_chunks": doc_chunks,
            "artifacts": artifact_count,
            "doc_links": doc_link_count,
            "artifact_refs": artifact_ref_count,
            "resolved_artifacts": resolved_artifact_count,
            "code_symbols": code_symbol_nodes,
        },
        "top_doc_hubs": top_doc_hubs,
        "top_artifacts": top_artifacts,
        "top_code_hubs": top_code_hubs,
        "directory_clusters": directory_clusters,
    });

    db.execute_params(
        "INSERT INTO _hdb_plugin_atlas (id, generated_at, atlas_json) VALUES (1, $1, $2) \
         ON CONFLICT (id) DO UPDATE SET generated_at = EXCLUDED.generated_at, atlas_json = EXCLUDED.atlas_json",
        &[Value::Int8(now_epoch), Value::String(atlas.to_string())],
    )?;

    Ok(atlas)
}

/// Read persisted `_hdb_plugin_atlas` JSON (or `None` on legacy pre-0.4.0 KBs).
pub fn read_kb_atlas(db: &EmbeddedDatabase) -> anyhow::Result<Option<serde_json::Value>> {
    if db
        .query("SELECT 1 FROM _hdb_plugin_atlas LIMIT 1", &[])
        .is_err()
    {
        return Ok(None);
    }
    let rows = db.query(
        "SELECT atlas_json FROM _hdb_plugin_atlas WHERE id = 1 LIMIT 1",
        &[],
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let Some(Value::String(raw)) = row.values.first() else {
        return Ok(None);
    };
    Ok(serde_json::from_str(raw).ok())
}

/// Render a compact `AGENTS.md` / `CLAUDE.md` navigation block from a computed atlas.
#[must_use]
pub fn render_agents_md_block(atlas: &serde_json::Value, kb_label: &str) -> String {
    let counts = &atlas["counts"];
    let mut out = String::new();
    out.push_str("<!-- HELIOS-CODEKB-ATLAS:START -->\n");
    out.push_str(&format!("## Knowledge Base Atlas ({kb_label})\n\n"));
    out.push_str(&format!(
        "- Coverage: {} docs ({} sections, {} chunks), {} operational artifacts ({} cross-doc links, {} resolved), {} code symbols\n",
        counts["doc_files"].as_u64().unwrap_or(0),
        counts["doc_sections"].as_u64().unwrap_or(0),
        counts["doc_chunks"].as_u64().unwrap_or(0),
        counts["artifacts"].as_u64().unwrap_or(0),
        counts["doc_links"].as_u64().unwrap_or(0),
        counts["resolved_artifacts"].as_u64().unwrap_or(0),
        counts["code_symbols"].as_u64().unwrap_or(0),
    ));
    out.push_str("- Default 10 discrete MCP tools: `lookup_file_or_doc` (`content_mode=\"frontmatter\"|\"excerpt\"|\"metadata_only\"|\"full\"`, `line_range`), `search_graph_context` (`max_chunks_per_doc`, `edge_kinds`: `MENTIONS`, `REFERENCES_ARTIFACT`, `DOC_LINKS_TO`, `CALLS`, `PART_OF`), `search_code_hybrid`, `diff_ast` (`branch_a`/`branch_b`), `get_kb_status`\n");
    out.push_str("- Legacy compact / standard wrapper tools: `helios(action=\"ask\", args={\"question\":\"...\"})`, `helios(action=\"atlas\")`, `helios(action=\"doc_lookup\", args={\"path\":\"...\",\"content_mode\":\"frontmatter\"|\"excerpt\"})`, `helios(action=\"doc_drift\")`\n");
    out.push_str("- CLI maintenance: `ingest --branch auto --git-changed`, `drift --fail-on-drift`, `doctor --hygiene`\n\n");

    if let Some(docs) = atlas["top_doc_hubs"].as_array() {
        if !docs.is_empty() {
            out.push_str("### Hub Documents\n");
            for d in docs.iter().take(8) {
                let path = d["rel_path"].as_str().unwrap_or("");
                let title = d["title"].as_str().unwrap_or(path);
                let chunks = d["chunks"].as_u64().unwrap_or(0);
                out.push_str(&format!("- `{path}` — {title} ({chunks} chunks)\n"));
            }
            out.push('\n');
        }
    }

    if let Some(arts) = atlas["top_artifacts"].as_array() {
        if !arts.is_empty() {
            out.push_str("### Shared Operational Artifacts\n");
            for a in arts.iter().take(8) {
                let name = a["name"].as_str().unwrap_or("");
                let kind = a["kind"].as_str().unwrap_or("");
                let docs = a["doc_count"].as_u64().unwrap_or(0);
                let resolved = a["resolved_to"]
                    .as_array()
                    .and_then(|arr| arr.first())
                    .and_then(|v| v.as_str())
                    .map(|s| format!(" -> `{s}`"))
                    .unwrap_or_default();
                out.push_str(&format!("- `{name}` ({kind}, {docs} docs){resolved}\n"));
            }
            out.push('\n');
        }
    }

    if let Some(dirs) = atlas["directory_clusters"].as_array() {
        if !dirs.is_empty() {
            out.push_str("### Domain Clusters\n");
            for d in dirs.iter().take(6) {
                let dir = d["dir"].as_str().unwrap_or(".");
                let docs = d["docs"].as_u64().unwrap_or(0);
                let code = d["code_files"].as_u64().unwrap_or(0);
                out.push_str(&format!("- `{dir}` ({docs} docs, {code} code files)\n"));
            }
            out.push('\n');
        }
    }

    out.push_str("<!-- HELIOS-CODEKB-ATLAS:END -->\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagerank_converges_on_small_cyclic_graph() {
        // 3-node cycle: 0 → 1 → 2 → 0. Symmetric topology, every
        // node should converge to 1/3.
        let nodes = vec![0i64, 1, 2];
        let mut edges = HashMap::new();
        edges.insert(0, vec![1]);
        edges.insert(1, vec![2]);
        edges.insert(2, vec![0]);
        let (ranks, iters, converged) = pagerank(&nodes, &edges, 50, 0.85, 1e-9);
        assert!(converged, "should converge in {iters} iterations");
        let total: f64 = ranks.values().sum();
        assert!(
            (total - 1.0).abs() < 1e-3,
            "ranks must sum to ~1.0, got {total}"
        );
        for v in [0i64, 1, 2] {
            let r = ranks[&v];
            assert!(
                (r - 1.0 / 3.0).abs() < 1e-3,
                "node {v} rank {r} should be ~0.333"
            );
        }
    }

    #[test]
    fn pagerank_terminates_with_isolated_node() {
        // Node 99 has no in/out edges — should still get the
        // teleport mass.
        let nodes = vec![0i64, 1, 99];
        let mut edges = HashMap::new();
        edges.insert(0, vec![1]);
        edges.insert(1, vec![0]);
        let (ranks, _iters, converged) = pagerank(&nodes, &edges, 50, 0.85, 1e-6);
        assert!(converged);
        // The cycle 0↔1 should have higher rank than the isolated 99.
        assert!(ranks[&0] > ranks[&99]);
        assert!(ranks[&1] > ranks[&99]);
        // Isolated node should still be > 0 (teleport guarantees this).
        assert!(ranks[&99] > 0.0);
    }

    #[test]
    fn pagerank_caps_at_max_iters_when_not_converging() {
        // Hard-to-converge: many sinks. With a strict tolerance and
        // a low cap, we should hit the cap and report converged=false.
        let mut nodes: Vec<i64> = (0..100).collect();
        nodes.extend(200..210); // sinks
        let mut edges = HashMap::new();
        for i in 0..99 {
            edges.insert(i as i64, vec![(i + 1) as i64]);
        }
        let (_ranks, iters, converged) = pagerank(&nodes, &edges, 3, 0.85, 1e-12);
        assert_eq!(iters, 3);
        assert!(!converged, "should report not-converged when cap reached");
    }

    #[test]
    fn extract_doc1l_rust_triple_slash() {
        let lines = vec![
            "// header".to_string(),
            "".to_string(),
            "/// Encodes a frame to wire form.".to_string(),
            "pub fn encode() {}".to_string(),
        ];
        // pub fn at line 4 (1-indexed). Comment immediately above.
        let s = extract_doc1l(&lines, 4);
        assert_eq!(s, "Encodes a frame to wire form.");
    }

    #[test]
    fn extract_doc1l_python_hash_and_blank() {
        let lines = vec![
            "import os".to_string(),
            "".to_string(),
            "# Top-level helper.".to_string(),
            "def go():".to_string(),
        ];
        let s = extract_doc1l(&lines, 4);
        assert_eq!(s, "Top-level helper.");
    }

    #[test]
    fn extract_doc1l_caps_120_chars() {
        let long = "A".repeat(500);
        let lines = vec![format!("// {long}"), "fn f() {}".to_string()];
        let s = extract_doc1l(&lines, 2);
        assert_eq!(s.len(), 120);
        assert!(s.chars().all(|c| c == 'A'));
    }

    #[test]
    fn extract_doc1l_no_comment_returns_empty() {
        let lines = vec!["use std::io;".to_string(), "fn f() {}".to_string()];
        let s = extract_doc1l(&lines, 2);
        assert!(s.is_empty());
    }

    #[test]
    fn extract_doc1l_out_of_bounds_returns_empty() {
        let lines = vec!["/// not above line 1".to_string(), "fn f() {}".to_string()];
        assert!(extract_doc1l(&lines, 0).is_empty());
        assert!(extract_doc1l(&lines, 1).is_empty());
        assert!(extract_doc1l(&lines, 999).is_empty());
    }

    #[test]
    fn extract_doc1l_skips_attributes_and_decorators() {
        let lines = vec![
            "/// Explains the helper.".to_string(),
            "#[inline]".to_string(),
            "#![allow(dead_code)]".to_string(),
            "@decorator".to_string(),
            "pub fn f() {}".to_string(),
        ];
        assert_eq!(extract_doc1l(&lines, 5), "Explains the helper.");
    }

    #[test]
    fn cap_preserves_multibyte_on_char_boundary() {
        let utf8 = format!("{}—ok", "é".repeat(3000));
        let capped = cap(utf8);
        assert!(capped.len() <= MAX_FIELD_BYTES);
        assert!(capped.starts_with("é"));
    }

    #[test]
    fn build_symbol_cards_preserves_multiline_and_utf8_signatures() {
        let db = EmbeddedDatabase::new_in_memory().expect("in-memory db");
        db.execute("CREATE TABLE src (path TEXT PRIMARY KEY, lang TEXT, content TEXT)")
            .unwrap();
        db.execute("CREATE TABLE _hdb_code_files (node_id BIGINT PRIMARY KEY, path TEXT)")
            .unwrap();
        db.execute(
            "CREATE TABLE _hdb_code_symbols (\
             node_id BIGINT PRIMARY KEY, \
             file_id BIGINT, \
             qualified TEXT, \
             signature TEXT, \
             line_start INT4)",
        )
        .unwrap();

        let src_content =
            "/// Stores values — supports 存储 🚀 & 'quotes'.\npub fn demo(\n    x: i32,\n) -> i32 {\n    x\n}\n";
        let sig = "pub fn demo(\n    x: i32,\n) -> i32 /* — 存储 'quotes' 🚀 */";
        db.execute_params(
            "INSERT INTO src VALUES ($1, $2, $3)",
            &[
                Value::String("src/demo.rs".to_string()),
                Value::String("rust".to_string()),
                Value::String(src_content.to_string()),
            ],
        )
        .unwrap();
        db.execute("INSERT INTO _hdb_code_files VALUES (1, 'src/demo.rs')")
            .unwrap();
        db.execute_params(
            "INSERT INTO _hdb_code_symbols VALUES ($1, $2, $3, $4, $5)",
            &[
                Value::Int8(10),
                Value::Int8(1),
                Value::String("demo".to_string()),
                Value::String(sig.to_string()),
                Value::Int4(2),
            ],
        )
        .unwrap();

        let stats = build_symbol_cards(&db).expect("build_symbol_cards");
        assert_eq!(stats.symbols_written, 1);

        let rows = db
            .query_params(
                "SELECT signature, doc1l FROM _hdb_plugin_symbol_cards WHERE qualified = $1",
                &[Value::String("demo".to_string())],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(tuple_str(&rows[0], 0), sig);
        assert_eq!(
            tuple_str(&rows[0], 1),
            "Stores values — supports 存储 🚀 & 'quotes'."
        );
    }

    #[test]
    fn blake_hex_is_stable_and_collision_avoiding() {
        let a = blake_hex("hello");
        let b = blake_hex("hello");
        assert_eq!(a, b);
        let c = blake_hex("world");
        assert_ne!(a, c);
        assert_eq!(a.len(), 16);
    }

    // Note: build_symbol_cards / build_repomap_cards integration is
    // covered by tests/cards_built_after_ingest.rs which spins a real
    // tempdir KB through `init --ingest` and asserts on row counts +
    // wrapper response shapes.
}
