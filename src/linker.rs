//! Plugin-side bulk replacement for `heliosdb_nano::graph_rag::
//! link_exact_qualified`.
//!
//! Why: on the pilot Nano corpus (~700 code files, 18 952 symbols,
//! 2 576 text nodes), the engine's per-row INSERT path took ~89 min
//! to emit 70 582 `MENTIONS` edges — each `INSERT` is its own implicit
//! transaction with FK validation, SMFI delta updates, MV delta
//! tracking, and speculative filter updates. This module does the same
//! computation but:
//!
//! 1. Builds the `(from, to)` pair set entirely in memory.
//! 2. Streams batches of `INSERT … VALUES (…), (…), …` (500 rows
//!    per statement by default) to a tempfile, so very large corpora
//!    don't blow up the heap with SQL text.
//! 3. Wraps the apply pass in `SET bulk_load_mode = true` …
//!    `execute_batch` … `SET bulk_load_mode = false`, which the
//!    engine documents as skipping per-row SMFI / MV / speculative-
//!    filter delta tracking (`heliosdb_nano::storage::engine::
//!    set_bulk_load_mode`).
//!
//! The matching algorithm itself mirrors the engine's
//! `link_exact_qualified`: whole-word match of `_hdb_code_symbols.
//! qualified` inside `_hdb_graph_nodes.{title,text}` for the same
//! text-bearing kinds (`DocChunk`, `DocSection`, `Email`, `Issue`,
//! `Comment`, `InvestorQuestion`, `Answer`). Idempotent: re-running
//! against the same corpus produces no new edges because the
//! pre-existing `MENTIONS` set is loaded first and used to gate the
//! emit step.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, BufWriter, Write};

use anyhow::{Context, Result};
use heliosdb_nano::graph_rag::LinkerStats;
use heliosdb_nano::{EmbeddedDatabase, Value};

/// Text-bearing node kinds the linker scans. Mirrors the engine's
/// `link_exact_qualified` default kind list.
const TEXT_KINDS: &[&str] = &[
    "DocChunk",
    "DocSection",
    "Email",
    "Issue",
    "Comment",
    "InvestorQuestion",
    "Answer",
];

/// Number of `(from, to)` tuples per `INSERT … VALUES (…), (…)`
/// statement. Picked empirically: large enough to amortise the
/// per-statement planner+executor overhead, small enough that one
/// failed row inside a batch doesn't lose a meaningful chunk of work
/// on rollback.
const VALUES_PER_STATEMENT: usize = 500;

/// Number of multi-row statements per `execute_batch` call. The batch
/// runs in one transaction, so this is the granularity at which the
/// engine commits to disk. Keep this × VALUES_PER_STATEMENT × ~80
/// bytes-per-row well under any reasonable WAL flush window.
const STATEMENTS_PER_BATCH: usize = 50;

const MIN_BARE_LOWERCASE_LEN: usize = 3;
const MAX_BARE_LOWERCASE_DEFS: usize = 32;

pub fn link_mentions_bulk(db: &EmbeddedDatabase) -> Result<LinkerStats> {
    let mut stats = LinkerStats::default();

    // 0. Identify Markdown files so documentation heading titles aren't
    //    mistaken for code symbols in prose. Query separately from
    //    `_hdb_code_symbols` to stay immune to mid-session JOIN glitches.
    let mut excluded_files: HashSet<i64> = HashSet::new();
    if let Ok(file_rows) = db.query("SELECT node_id, lang FROM _hdb_code_files", &[]) {
        for row in file_rows {
            let Some(fid) = to_int(row.values.first()) else {
                continue;
            };
            if let Some(lang) = as_string(row.values.get(1)) {
                if lang.eq_ignore_ascii_case("markdown") || lang.eq_ignore_ascii_case("md") {
                    excluded_files.insert(fid);
                }
            }
        }
    }

    // 1. qualified → Vec<symbol_id>. Case-sensitive: `Foo`/`foo`
    //    shouldn't collide. Exclude symbols belonging to Markdown files.
    let mut by_name: HashMap<String, Vec<i64>> = HashMap::new();
    for row in db
        .query(
            "SELECT qualified, node_id, file_id FROM _hdb_code_symbols \
             WHERE qualified IS NOT NULL AND qualified <> ''",
            &[],
        )
        .context("load _hdb_code_symbols for linker")?
    {
        let Some(Value::String(name)) = row.values.first().cloned() else {
            continue;
        };
        let Some(sid) = to_int(row.values.get(1)) else {
            continue;
        };
        if let Some(fid) = to_int(row.values.get(2)) {
            if excluded_files.contains(&fid) {
                continue;
            }
        }
        by_name.entry(name).or_default().push(sid);
    }
    drop(excluded_files);
    if by_name.is_empty() {
        return Ok(stats);
    }

    // Partition symbols after filtering high-ambiguity names:
    // - skip `<= 2`-char symbol names (almost always local variables/prose words)
    // - skip bare lowercase identifiers with `> 32` definitions (e.g. `new`, `get`, `run`)
    // Fast path: needles made solely of `is_ident_char` bytes go into
    // `ident_needles` and are matched in one linear O(|haystack|) token scan;
    // any remaining non-ident needles fall back to `contains_whole_word`.
    let mut ident_needles: HashMap<String, Vec<i64>> = HashMap::new();
    let mut complex_needles: Vec<(String, Vec<i64>)> = Vec::new();
    for (name, sym_ids) in by_name {
        if !should_link_symbol(&name, sym_ids.len()) {
            continue;
        }
        if name.bytes().all(is_ident_char) {
            ident_needles.insert(name, sym_ids);
        } else {
            complex_needles.push((name, sym_ids));
        }
    }
    if ident_needles.is_empty() && complex_needles.is_empty() {
        return Ok(stats);
    }

    // 2. code_symbol_id → graph_node_id, via the `code_symbol:<id>`
    //    source_ref convention used by `graph_rag::project_code_symbols`.
    let mut code_to_graph: HashMap<i64, i64> = HashMap::new();
    for row in db
        .query("SELECT source_ref, node_id FROM _hdb_graph_nodes", &[])
        .context("load _hdb_graph_nodes for linker")?
    {
        let Some(Value::String(sref)) = row.values.first() else {
            continue;
        };
        let Some(gid) = to_int(row.values.get(1)) else {
            continue;
        };
        if let Some(id_str) = sref.strip_prefix("code_symbol:") {
            if let Ok(code_id) = id_str.parse::<i64>() {
                code_to_graph.insert(code_id, gid);
            }
        }
    }

    // 3. Existing MENTIONS — never re-emit a duplicate (idempotency).
    let mut seen: HashSet<(i64, i64)> = HashSet::new();
    for row in db
        .query(
            "SELECT from_node, to_node FROM _hdb_graph_edges WHERE edge_kind = 'MENTIONS'",
            &[],
        )
        .context("load existing MENTIONS edges for dedupe")?
    {
        if let (Some(f), Some(t)) = (to_int(row.values.first()), to_int(row.values.get(1))) {
            seen.insert((f, t));
        }
    }

    // 4. Text-bearing nodes. Single-pass O(|haystack|) token scan for
    //    `ident_needles`, plus `contains_whole_word` for any rare
    //    non-identifier needles. Streams `(from, to)` pairs to a tempfile.
    let kind_list = TEXT_KINDS
        .iter()
        .map(|k| format!("'{k}'"))
        .collect::<Vec<_>>()
        .join(",");

    let tmp = tempfile::Builder::new()
        .prefix("helios-linker-")
        .suffix(".sql")
        .tempfile()
        .context("create tempfile for linker batch SQL")?;
    let mut writer = BufWriter::new(
        tmp.as_file()
            .try_clone()
            .context("clone tempfile handle for writer")?,
    );

    let mut row_buf: Vec<(i64, i64)> = Vec::with_capacity(VALUES_PER_STATEMENT);
    let mut matched_tokens: HashSet<&str> = HashSet::new();

    for row in db
        .query(
            &format!(
                "SELECT node_id, title, text FROM _hdb_graph_nodes \
                 WHERE node_kind IN ({kind_list})"
            ),
            &[],
        )
        .context("load text-bearing nodes for linker")?
    {
        stats.nodes_scanned += 1;
        let Some(node_id) = to_int(row.values.first()) else {
            continue;
        };
        let title = as_string(row.values.get(1)).unwrap_or_default();
        let text = as_string(row.values.get(2)).unwrap_or_default();
        if title.is_empty() && text.is_empty() {
            continue;
        }
        let haystack = format!("{title}\n{text}");
        matched_tokens.clear();

        if !ident_needles.is_empty() {
            let bytes = haystack.as_bytes();
            let mut i = 0usize;
            while i < bytes.len() {
                if !is_ident_char(bytes[i]) {
                    i += 1;
                    continue;
                }
                let start = i;
                while i < bytes.len() && is_ident_char(bytes[i]) {
                    i += 1;
                }
                // Safe UTF-8 slice: every byte in `start..i` is ASCII `is_ident_char`.
                let tok = &haystack[start..i];
                if let Some((needle_key, sym_ids)) = ident_needles.get_key_value(tok) {
                    if matched_tokens.insert(needle_key.as_str()) {
                        stats.candidates_seen += 1;
                        emit_mentions(
                            node_id,
                            sym_ids,
                            &code_to_graph,
                            &mut seen,
                            &mut row_buf,
                            &mut stats,
                            &mut writer,
                        )?;
                    }
                }
            }
        }

        for (needle, sym_ids) in &complex_needles {
            if !contains_whole_word(&haystack, needle) {
                continue;
            }
            stats.candidates_seen += 1;
            emit_mentions(
                node_id,
                sym_ids,
                &code_to_graph,
                &mut seen,
                &mut row_buf,
                &mut stats,
                &mut writer,
            )?;
        }
    }
    flush_statement(&mut row_buf, &mut writer)?;
    writer.flush().context("flush linker tempfile")?;
    drop(writer);

    if stats.mentions_added == 0 {
        return Ok(stats);
    }

    // 5. Apply pass: SET bulk_load_mode + helios.fk_validation = 'off',
    //    read+execute in batches, then restore both settings cleanly.
    let bulk_enabled = db.execute("SET bulk_load_mode = true").is_ok();
    let fk_disabled = db.execute("SET helios.fk_validation = 'off'").is_ok();
    let apply_result = apply_from_tempfile(db, tmp.path());
    if fk_disabled {
        let _ = db.execute("RESET helios.fk_validation");
    }
    if bulk_enabled {
        let _ = db.execute("SET bulk_load_mode = false");
    }
    apply_result?;

    Ok(stats)
}

fn should_link_symbol(name: &str, def_count: usize) -> bool {
    if name.len() < MIN_BARE_LOWERCASE_LEN {
        return false;
    }
    let is_bare_lowercase = !name.contains("::")
        && !name.contains('.')
        && !name.bytes().any(|b| b.is_ascii_uppercase());
    !(is_bare_lowercase && def_count > MAX_BARE_LOWERCASE_DEFS)
}

fn emit_mentions(
    node_id: i64,
    sym_ids: &[i64],
    code_to_graph: &HashMap<i64, i64>,
    seen: &mut HashSet<(i64, i64)>,
    row_buf: &mut Vec<(i64, i64)>,
    stats: &mut LinkerStats,
    writer: &mut BufWriter<std::fs::File>,
) -> Result<()> {
    for sid in sym_ids {
        let Some(gid) = code_to_graph.get(sid) else {
            continue;
        };
        if !seen.insert((node_id, *gid)) {
            continue;
        }
        row_buf.push((node_id, *gid));
        stats.mentions_added += 1;
        if row_buf.len() >= VALUES_PER_STATEMENT {
            flush_statement(row_buf, writer)?;
        }
    }
    Ok(())
}

fn flush_statement(buf: &mut Vec<(i64, i64)>, w: &mut BufWriter<std::fs::File>) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    write!(
        w,
        "INSERT INTO _hdb_graph_edges (from_node, to_node, edge_kind, weight) VALUES "
    )?;
    for (i, (from, to)) in buf.iter().enumerate() {
        if i > 0 {
            w.write_all(b", ")?;
        }
        write!(w, "({from}, {to}, 'MENTIONS', 1.0)")?;
    }
    w.write_all(b";\n")?;
    buf.clear();
    Ok(())
}

fn apply_from_tempfile(db: &EmbeddedDatabase, path: &std::path::Path) -> Result<()> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("re-open linker tempfile {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut batch: Vec<String> = Vec::with_capacity(STATEMENTS_PER_BATCH);
    for line in reader.lines() {
        let stmt = line.context("read linker tempfile line")?;
        if stmt.is_empty() {
            continue;
        }
        batch.push(stmt);
        if batch.len() >= STATEMENTS_PER_BATCH {
            flush_batch(db, &batch)?;
            batch.clear();
        }
    }
    flush_batch(db, &batch)?;
    Ok(())
}

fn flush_batch(db: &EmbeddedDatabase, batch: &[String]) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let refs: Vec<&str> = batch.iter().map(String::as_str).collect();
    db.execute_batch(&refs).with_context(|| {
        format!(
            "execute_batch({} statements) for MENTIONS bulk load",
            refs.len()
        )
    })?;
    Ok(())
}

fn to_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Int4(n)) => Some(*n as i64),
        Some(Value::Int8(n)) => Some(*n),
        _ => None,
    }
}

fn as_string(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// Whole-word match: `needle` must not be flanked by identifier chars
/// on either side. Mirrors `heliosdb_nano::graph_rag::linker::
/// contains_whole_word`, with one bug fix: advance `start` past the
/// matched needle rather than by one byte, since `+1` can land
/// inside a multi-byte UTF-8 sequence and panic the next slice
/// (real-world repro: doc text containing an emoji adjacent to text
/// scanned for symbol matches).
fn contains_whole_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let before_ok =
            abs == 0 || !is_ident_char(haystack.as_bytes().get(abs - 1).copied().unwrap_or(b' '));
        let after_idx = abs + needle.len();
        let after_ok = after_idx == haystack.len()
            || !is_ident_char(haystack.as_bytes().get(after_idx).copied().unwrap_or(b' '));
        if before_ok && after_ok {
            return true;
        }
        // Skip past the matched needle. `abs + needle.len()` is
        // guaranteed to be a char boundary because `abs..abs+len`
        // covered a complete UTF-8 substring (the matched needle).
        // `abs + 1` would NOT be safe — it could land inside a
        // multi-byte char and panic the next `haystack[start..]`.
        start = abs + needle.len();
        if start >= haystack.len() {
            break;
        }
    }
    false
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b':' || b == b'.'
}

/// Counts returned by [`link_artifacts_and_docs_bulk`].
#[derive(Debug, Clone, Default)]
pub struct ArtifactLinkStats {
    pub artifact_nodes: u64,
    pub references_artifact_edges: u64,
    pub doc_links_edges: u64,
    pub resolves_to_edges: u64,
}

/// Extract virtual operational `Artifact` nodes (`*.yml`, `*.bash`, `--flags`,
/// `schema.table`, host FQDNs / GitLab URLs) and Markdown/wiki doc links across
/// indexed `DocChunk` rows, persisting `REFERENCES_ARTIFACT`, `DOC_LINKS_TO`,
/// and cross-file / cross-repo `RESOLVES_TO` edges in bulk.
pub fn link_artifacts_and_docs_bulk(db: &EmbeddedDatabase) -> Result<ArtifactLinkStats> {
    use crate::artifacts::{extract_markdown_signals_for_doc, ArtifactKind};
    use crate::frontmatter::{parse_doc_rel_path_from_source_ref, strip_breadcrumb_header};
    use heliosdb_nano::{graph_rag::schema::ensure_tables, Value};
    use std::collections::{BTreeMap, HashMap, HashSet};

    ensure_tables(db)?;

    let v_str = |v: Option<&Value>| match v {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    let v_i64 = |v: Option<&Value>| match v {
        Some(Value::Int8(n)) => Some(*n),
        Some(Value::Int4(n)) => Some(i64::from(*n)),
        _ => None,
    };

    // 1. Load DocChunk & DocSection nodes to scan signals & resolve internal doc links.
    struct ChunkRow {
        node_id: i64,
        rel_path: String,
        body: String,
    }
    let mut chunks: Vec<ChunkRow> = Vec::new();
    // Preferred landing node per normalized doc rel_path (`DocSection` :sec:0 -> earliest chunk).
    let mut doc_targets: HashMap<String, i64> = HashMap::new();
    let mut doc_stem_targets: HashMap<String, Vec<i64>> = HashMap::new();

    for row in db.query(
        "SELECT node_id, node_kind, source_ref, text FROM _hdb_graph_nodes WHERE source_ref LIKE 'doc:%' ORDER BY node_id ASC",
        &[],
    )? {
        let (Some(node_id), Some(kind), Some(src_ref)) = (
            v_i64(row.values.first()),
            v_str(row.values.get(1)),
            v_str(row.values.get(2)),
        ) else {
            continue;
        };
        let Some(rel_path) = parse_doc_rel_path_from_source_ref(&src_ref).map(str::to_string) else {
            continue;
        };
        let rel_lower = rel_path.to_ascii_lowercase();
        if kind == "DocSection" || !doc_targets.contains_key(&rel_lower) {
            doc_targets.insert(rel_lower.clone(), node_id);
        }
        if let Some(stem) = std::path::Path::new(&rel_lower)
            .file_stem()
            .and_then(|s| s.to_str())
        {
            doc_stem_targets
                .entry(stem.to_string())
                .or_default()
                .push(node_id);
        }
        if kind == "DocChunk" {
            let text = v_str(row.values.get(3)).unwrap_or_default();
            let body = strip_breadcrumb_header(&text).to_string();
            chunks.push(ChunkRow {
                node_id,
                rel_path,
                body,
            });
        }
    }

    // 2. Existing Artifact & CodeFile / CodeSymbol nodes for idempotent upsert & RESOLVES_TO binding.
    let mut existing_nodes_by_ref: HashMap<String, i64> = HashMap::new();
    let mut existing_artifact_ids: Vec<(String, i64)> = Vec::new();
    for row in db.query(
        "SELECT node_id, source_ref, node_kind FROM _hdb_graph_nodes WHERE source_ref LIKE 'artifact:%' OR source_ref LIKE 'code_file:%' OR source_ref LIKE 'code_symbol:%'",
        &[],
    )? {
        if let (Some(nid), Some(src_ref), Some(kind)) = (
            v_i64(row.values.first()),
            v_str(row.values.get(1)),
            v_str(row.values.get(2)),
        ) {
            if kind == "Artifact" {
                existing_artifact_ids.push((src_ref.clone(), nid));
            }
            existing_nodes_by_ref.insert(src_ref, nid);
        }
    }

    // Optional code files + symbols for cross-repo artifact resolution.
    // Note: query `_hdb_code_files` and `_hdb_code_symbols` separately (no JOIN)
    // because Nano's first-pass planner can return 0 rows on a freshly created JOIN.
    let mut code_file_paths: Vec<String> = Vec::new();
    let mut code_symbol_by_file: HashMap<String, i64> = HashMap::new();
    let mut code_symbol_by_name: HashMap<String, i64> = HashMap::new();
    if db
        .query("SELECT 1 FROM _hdb_code_files LIMIT 1", &[])
        .is_ok()
    {
        let mut non_md_file_path: HashMap<i64, String> = HashMap::new();
        for row in db
            .query(
                "SELECT node_id, path, COALESCE(lang, '') FROM _hdb_code_files",
                &[],
            )
            .or_else(|_| db.query("SELECT node_id, path FROM _hdb_code_files", &[]))?
        {
            if let (Some(fid), Some(p)) = (v_i64(row.values.first()), v_str(row.values.get(1))) {
                let lang = v_str(row.values.get(2)).unwrap_or_default();
                let is_md = lang.eq_ignore_ascii_case("markdown")
                    || p.to_ascii_lowercase().ends_with(".md")
                    || p.to_ascii_lowercase().ends_with(".markdown")
                    || p.to_ascii_lowercase().ends_with(".mdx");
                if !is_md {
                    code_file_paths.push(p.clone());
                    non_md_file_path.insert(fid, p);
                }
            }
        }
        if let Ok(sym_rows) = db.query("SELECT node_id, file_id, name FROM _hdb_code_symbols", &[])
        {
            for row in sym_rows {
                if let (Some(sid), Some(fid), Some(sname)) = (
                    v_i64(row.values.first()),
                    v_i64(row.values.get(1)),
                    v_str(row.values.get(2)),
                ) {
                    let Some(fpath) = non_md_file_path.get(&fid) else {
                        continue;
                    };
                    if let Some(&gnid) = existing_nodes_by_ref.get(&format!("code_symbol:{sid}")) {
                        code_symbol_by_file
                            .entry(fpath.to_ascii_lowercase())
                            .or_insert(gnid);
                        code_symbol_by_name
                            .entry(sname.to_ascii_lowercase())
                            .or_insert(gnid);
                    }
                }
            }
        }
    }
    if db
        .query("SELECT 1 FROM _hdb_plugin_file_provenance LIMIT 1", &[])
        .is_ok()
    {
        if let Ok(rows) = db.query(
            "SELECT rel_path FROM _hdb_plugin_file_provenance WHERE file_kind != 'markdown'",
            &[],
        ) {
            for r in rows {
                if let Some(p) = v_str(r.values.first()) {
                    code_file_paths.push(p);
                }
            }
        }
    }
    code_file_paths.sort();
    code_file_paths.dedup();

    // Index non-doc code files by lowercase exact path and unique basename so `db_mem_opt.bash`
    // matches `scripts/db_mem_opt.bash` cleanly.
    let mut code_file_by_suffix: HashMap<String, String> = HashMap::new();
    let mut code_file_basenames: HashMap<String, Vec<String>> = HashMap::new();
    for p in &code_file_paths {
        let lower = p.to_ascii_lowercase();
        code_file_by_suffix.insert(lower.clone(), p.clone());
        if let Some(base) = std::path::Path::new(&lower)
            .file_name()
            .and_then(|s| s.to_str())
        {
            code_file_basenames
                .entry(base.to_string())
                .or_default()
                .push(p.clone());
        }
    }

    // 3. Scan chunks for Artifact mentions & DOC_LINKS_TO edges.
    let mut wanted_artifacts: BTreeMap<String, (ArtifactKind, String)> = BTreeMap::new();
    let mut ref_artifact_edges: HashSet<(i64, String)> = HashSet::new();
    let mut doc_link_edges: HashSet<(i64, i64)> = HashSet::new();

    for ch in &chunks {
        let sig = extract_markdown_signals_for_doc(&ch.rel_path, &ch.body);
        for m in sig.artifacts {
            let src_ref = m.kind.source_ref(&m.canonical);
            wanted_artifacts
                .entry(src_ref.clone())
                .or_insert_with(|| (m.kind, m.display.clone()));
            ref_artifact_edges.insert((ch.node_id, src_ref));
        }
        for link in sig.doc_links {
            let target_lower = link.resolved_target.to_ascii_lowercase();
            let resolved = doc_targets.get(&target_lower).copied().or_else(|| {
                if !link.is_wikilink {
                    return None;
                }
                let stem = std::path::Path::new(&link.raw_target.to_ascii_lowercase())
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&target_lower)
                    .to_string();
                let candidates = doc_stem_targets.get(&stem)?;
                let uniq: HashSet<i64> = candidates.iter().copied().collect();
                (uniq.len() == 1).then(|| candidates[0])
            });
            if let Some(target_nid) = resolved {
                if target_nid != ch.node_id {
                    doc_link_edges.insert((ch.node_id, target_nid));
                }
            }
        }
    }

    // 4. Plan RESOLVES_TO targets (may introduce lightweight `CodeFile` nodes on demand).
    let mut needed_code_files: BTreeMap<String, String> = BTreeMap::new(); // code_file:<path> -> rel_path
    let mut resolves_to_refs: HashSet<(String, String)> = HashSet::new(); // (artifact_ref, target_ref)
    let mut resolves_to_nids: HashSet<(String, i64)> = HashSet::new(); // (artifact_ref, target_node_id)

    for (art_ref, (kind, display)) in &wanted_artifacts {
        if *kind != ArtifactKind::ScriptOrFile {
            continue;
        }
        let canon = display.to_ascii_lowercase();
        let matched_code_path = code_file_by_suffix.get(&canon).cloned().or_else(|| {
            let base = std::path::Path::new(&canon)
                .file_name()
                .and_then(|s| s.to_str())?;
            let list = code_file_basenames.get(base)?;
            if list.len() == 1 {
                Some(list[0].clone())
            } else {
                list.iter()
                    .find(|p| p.to_ascii_lowercase().ends_with(&format!("/{canon}")))
                    .cloned()
            }
        });
        if let Some(code_path) = matched_code_path {
            let lower = code_path.to_ascii_lowercase();
            if let Some(&sym_nid) = code_symbol_by_file.get(&lower) {
                resolves_to_nids.insert((art_ref.clone(), sym_nid));
            } else {
                let cf_ref = format!("code_file:{code_path}");
                if let Some(&existing_nid) = existing_nodes_by_ref.get(&cf_ref) {
                    resolves_to_nids.insert((art_ref.clone(), existing_nid));
                } else {
                    needed_code_files.insert(cf_ref.clone(), code_path);
                    resolves_to_refs.insert((art_ref.clone(), cf_ref));
                }
            }
        } else if let Some(&doc_nid) = doc_targets.get(&canon) {
            resolves_to_nids.insert((art_ref.clone(), doc_nid));
        } else {
            let stem = canon.split('.').next().unwrap_or(&canon);
            if let Some(&sym_nid) = code_symbol_by_name.get(stem) {
                resolves_to_nids.insert((art_ref.clone(), sym_nid));
            }
        }
    }

    // 5. Commit transactional diff in bulk SQL batches.
    let mut stats = ArtifactLinkStats::default();
    let owned = !db.in_transaction();
    if owned {
        db.begin()?;
    }

    let res = (|| -> Result<()> {
        db.execute(
            "DELETE FROM _hdb_graph_edges WHERE edge_kind IN ('REFERENCES_ARTIFACT', 'DOC_LINKS_TO', 'RESOLVES_TO')",
        )?;

        // Drop stale Artifact nodes no longer referenced.
        let mut stale_artifacts: Vec<i64> = existing_artifact_ids
            .iter()
            .filter(|(src, _)| !wanted_artifacts.contains_key(src))
            .map(|(_, nid)| *nid)
            .collect();
        stale_artifacts.sort_unstable();
        stale_artifacts.dedup();
        if !stale_artifacts.is_empty() {
            for batch in stale_artifacts.chunks(200) {
                let csv = batch
                    .iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                db.execute(&format!(
                    "DELETE FROM _hdb_graph_edges WHERE from_node IN ({csv}) OR to_node IN ({csv})"
                ))?;
                db.execute(&format!(
                    "DELETE FROM _hdb_graph_nodes WHERE node_id IN ({csv})"
                ))?;
            }
        }

        // Map existing retained Artifact nodes.
        let mut artifact_nid_map: HashMap<String, i64> = existing_artifact_ids
            .into_iter()
            .filter(|(src, _)| wanted_artifacts.contains_key(src))
            .collect();

        // Bulk-insert missing Artifact nodes.
        let missing_artifacts: Vec<(&String, &(ArtifactKind, String))> = wanted_artifacts
            .iter()
            .filter(|(src, _)| !artifact_nid_map.contains_key(*src))
            .collect();
        for batch in missing_artifacts.chunks(200) {
            let mut sql = String::from(
                "INSERT INTO _hdb_graph_nodes (node_kind, source_ref, title, text) VALUES ",
            );
            let mut params: Vec<Value> = Vec::with_capacity(batch.len() * 4);
            for (i, (src_ref, (kind, display))) in batch.iter().enumerate() {
                if i != 0 {
                    sql.push_str(", ");
                }
                let b = params.len();
                sql.push_str(&format!("('Artifact', ${}, ${}, ${})", b + 1, b + 2, b + 3));
                params.push(Value::String((*src_ref).clone()));
                params.push(Value::String(display.clone()));
                params.push(Value::String(kind.as_str().to_string()));
            }
            sql.push_str(" RETURNING node_id");
            let (_, returned) = db.execute_params_returning(&sql, &params)?;
            for ((src_ref, _), row) in batch.iter().zip(returned) {
                if let Some(nid) = v_i64(row.values.first()) {
                    artifact_nid_map.insert((*src_ref).clone(), nid);
                }
            }
        }
        stats.artifact_nodes = artifact_nid_map.len() as u64;

        // Bulk-insert any newly bound CodeFile target nodes.
        let mut code_file_nid_map: HashMap<String, i64> = HashMap::new();
        let cf_items: Vec<(&String, &String)> = needed_code_files.iter().collect();
        for batch in cf_items.chunks(200) {
            let mut sql = String::from(
                "INSERT INTO _hdb_graph_nodes (node_kind, source_ref, title, text) VALUES ",
            );
            let mut params: Vec<Value> = Vec::with_capacity(batch.len() * 3);
            for (i, (cf_ref, code_path)) in batch.iter().enumerate() {
                if i != 0 {
                    sql.push_str(", ");
                }
                let b = params.len();
                let title = std::path::Path::new(code_path.as_str())
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(code_path.as_str())
                    .to_string();
                sql.push_str(&format!("('CodeFile', ${}, ${}, ${})", b + 1, b + 2, b + 3));
                params.push(Value::String((*cf_ref).clone()));
                params.push(Value::String(title));
                params.push(Value::String((*code_path).clone()));
            }
            sql.push_str(" RETURNING node_id");
            let (_, returned) = db.execute_params_returning(&sql, &params)?;
            for ((cf_ref, _), row) in batch.iter().zip(returned) {
                if let Some(nid) = v_i64(row.values.first()) {
                    code_file_nid_map.insert((*cf_ref).clone(), nid);
                }
            }
        }

        // Batch-insert REFERENCES_ARTIFACT, DOC_LINKS_TO, and RESOLVES_TO edges.
        let mut edge_rows: Vec<(i64, i64, &'static str)> = Vec::new();
        for (chunk_nid, art_ref) in ref_artifact_edges {
            if let Some(&art_nid) = artifact_nid_map.get(&art_ref) {
                edge_rows.push((chunk_nid, art_nid, "REFERENCES_ARTIFACT"));
                stats.references_artifact_edges += 1;
            }
        }
        for (from_nid, to_nid) in doc_link_edges {
            edge_rows.push((from_nid, to_nid, "DOC_LINKS_TO"));
            stats.doc_links_edges += 1;
        }
        for (art_ref, target_nid) in resolves_to_nids {
            if let Some(&art_nid) = artifact_nid_map.get(&art_ref) {
                edge_rows.push((art_nid, target_nid, "RESOLVES_TO"));
                stats.resolves_to_edges += 1;
            }
        }
        for (art_ref, cf_ref) in resolves_to_refs {
            if let (Some(&art_nid), Some(&cf_nid)) = (
                artifact_nid_map.get(&art_ref),
                code_file_nid_map.get(&cf_ref),
            ) {
                edge_rows.push((art_nid, cf_nid, "RESOLVES_TO"));
                stats.resolves_to_edges += 1;
            }
        }

        for batch in edge_rows.chunks(250) {
            let mut sql = String::from(
                "INSERT INTO _hdb_graph_edges (from_node, to_node, edge_kind, weight) VALUES ",
            );
            let mut params: Vec<Value> = Vec::with_capacity(batch.len() * 3);
            for (i, (from_id, to_id, kind)) in batch.iter().enumerate() {
                if i != 0 {
                    sql.push_str(", ");
                }
                let b = params.len();
                sql.push_str(&format!("(${}, ${}, ${}, 1.0)", b + 1, b + 2, b + 3));
                params.push(Value::Int8(*from_id));
                params.push(Value::Int8(*to_id));
                params.push(Value::String((*kind).to_string()));
            }
            db.execute_params(&sql, &params)?;
        }

        Ok(())
    })();

    if owned {
        match res {
            Ok(()) => db.commit()?,
            Err(e) => {
                let _ = db.rollback();
                return Err(e);
            }
        }
    } else {
        res?;
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_word_basic() {
        assert!(contains_whole_word("call add(1, 2)", "add"));
        assert!(!contains_whole_word("address book", "add"));
        assert!(!contains_whole_word("padded", "add"));
        assert!(contains_whole_word("see Foo::bar", "Foo::bar"));
    }

    #[test]
    fn whole_word_survives_multibyte_chars_after_failed_match() {
        // Repro of the crash that took down the bench setup on the
        // Full corpus: a partial-but-rejected match (the needle is
        // inside another identifier) immediately followed by an
        // emoji would cause `start = abs + 1` to land mid-emoji and
        // panic the next slice. With the fix (advance by
        // needle.len()), the search just keeps going.
        let h = "padded💰 then add() really";
        assert!(contains_whole_word(h, "add"));
    }

    #[test]
    fn whole_word_no_panic_when_only_match_is_inside_emoji_neighbour() {
        // No real match — function must return false without
        // panicking even when the haystack contains many emojis
        // around the would-be match positions.
        let h = "💰💰💰address💰💰💰";
        assert!(!contains_whole_word(h, "add"));
    }

    #[test]
    fn high_ambiguity_filter_drops_tiny_and_common_lowercase_only() {
        assert!(!should_link_symbol("id", 1));
        assert!(!should_link_symbol("x", 1));
        assert!(!should_link_symbol("new", 40));
        assert!(should_link_symbol("new", 10));
        assert!(should_link_symbol("Foo::new", 100));
        assert!(should_link_symbol("MyType", 100));
    }
}
