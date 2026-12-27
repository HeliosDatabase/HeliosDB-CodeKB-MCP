//! Lossless content chunking, HTML readability conversion, BM25 ranking with
//! identifier/substring fallback, budgeted whole-chunk selection, and JSON
//! shape digests for the per-project Context Mode store.
//!
//! All functions in this module are pure and UTF-8 char-boundary safe.

use std::collections::{HashMap, HashSet};

use heliosdb_nano::search::Bm25Index;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

/// Maximum bytes returned directly by a single MCP context/sandbox tool reply.
pub const OUTPUT_CAP_BYTES: usize = 16_384;

/// Maximum preview bytes returned by `run_sandbox` when raw output exceeds
/// [`OUTPUT_CAP_BYTES`] and gets indexed into the context store.
pub const EXEC_PREVIEW_BYTES: usize = 4_096;

/// Maximum chunk size for stored sources.
pub const MAX_CHUNK_BYTES: usize = 4_096;

/// Threshold above which `PostToolUse` replaces a tool output with an indexed
/// excerpt and search handle.
pub const REPLACE_TRIGGER_BYTES: usize = 4_096;

/// Target chunk size when chunking tool outputs for `PostToolUse` replacement.
pub const REPLACE_CHUNK_BYTES: usize = 256;

/// Target excerpt budget for `PostToolUse` replacement text (before handle line).
pub const REPLACE_EXCERPT_BYTES: usize = 360;

/// Maximum snippet size for a single search hit row.
pub const SNIPPET_MAX_BYTES: usize = 800;

/// Maximum JSON array payload size eligible for structured row search.
pub const JSON_SOURCE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Input content classification for chunking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChunkKind {
    Markdown,
    Html,
    Text,
}

/// One indexed, lossless chunk of a stored source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextChunk {
    pub ord: usize,
    pub text: String,
    pub bytes: usize,
    #[serde(default)]
    pub title: String,
}

/// Detect whether `text` contains Markdown structure (ATX headings or fenced
/// code blocks) so inline content gets heading-aware chunking.
pub fn has_markdown_structure(text: &str) -> bool {
    for line in text.lines() {
        let trimmed_crlf = line.strip_suffix('\r').unwrap_or(line);
        if fence_prefix(trimmed_crlf).is_some() || parse_atx_heading(trimmed_crlf).is_some() {
            return true;
        }
    }
    false
}

/// Chunk `text` according to `kind` and `max_bytes` (clamped to `[64, MAX_CHUNK_BYTES]`).
pub fn chunk_text(text: &str, kind: ChunkKind, max_bytes: usize) -> Vec<ContextChunk> {
    let normalized = normalize_text(text);
    if normalized.is_empty() {
        return Vec::new();
    }
    let cap = max_bytes.clamp(64, MAX_CHUNK_BYTES);
    match kind {
        ChunkKind::Markdown => chunk_markdown(&normalized, cap, cap < MAX_CHUNK_BYTES),
        ChunkKind::Html => {
            let readable = html_to_readable(&normalized);
            if readable.trim().is_empty() {
                chunk_plain_text(&normalized, cap, cap < MAX_CHUNK_BYTES)
            } else {
                chunk_markdown(&readable, cap, cap < MAX_CHUNK_BYTES)
            }
        }
        ChunkKind::Text => chunk_plain_text(&normalized, cap, cap < MAX_CHUNK_BYTES),
    }
}

/// Strip scripts, styles, comments, and HTML markup into readable Markdown-like text.
pub fn html_to_readable(html: &str) -> String {
    let normalized = normalize_text(html);
    let bytes = normalized.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut out = String::with_capacity(normalized.len() / 2);
    let mut in_pre = false;
    let mut in_code = false;
    let mut skip_tag: Option<&'static str> = None;

    while i < len {
        if bytes[i] == b'<' {
            // HTML comment <!-- ... -->
            if normalized[i..].starts_with("<!--") {
                if let Some(end) = normalized[i + 4..].find("-->") {
                    i += 4 + end + 3;
                } else {
                    break;
                }
                continue;
            }
            if let Some(rel_end) = normalized[i..].find('>') {
                let raw_tag = &normalized[i + 1..i + rel_end];
                i += rel_end + 1;

                let trimmed = raw_tag.trim();
                if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('?') {
                    continue;
                }
                let is_close = trimmed.starts_with('/');
                let name_src = if is_close { &trimmed[1..] } else { trimmed };
                let tag_name: String = name_src
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == ':')
                    .collect::<String>()
                    .to_ascii_lowercase();

                if let Some(active_skip) = skip_tag {
                    if is_close && tag_name == active_skip {
                        skip_tag = None;
                    }
                    continue;
                }

                if !is_close {
                    match tag_name.as_str() {
                        "script" => {
                            if !trimmed.ends_with('/') {
                                skip_tag = Some("script");
                            }
                            continue;
                        }
                        "style" => {
                            if !trimmed.ends_with('/') {
                                skip_tag = Some("style");
                            }
                            continue;
                        }
                        "noscript" => {
                            if !trimmed.ends_with('/') {
                                skip_tag = Some("noscript");
                            }
                            continue;
                        }
                        "svg" => {
                            if !trimmed.ends_with('/') {
                                skip_tag = Some("svg");
                            }
                            continue;
                        }
                        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                            let level = tag_name[1..].parse::<usize>().unwrap_or(2);
                            ensure_blank_line(&mut out);
                            for _ in 0..level {
                                out.push('#');
                            }
                            out.push(' ');
                            continue;
                        }
                        "pre" => {
                            ensure_blank_line(&mut out);
                            out.push_str("```\n");
                            in_pre = true;
                            continue;
                        }
                        "code" => {
                            if !in_pre {
                                out.push('`');
                                in_code = true;
                            }
                            continue;
                        }
                        "li" => {
                            ensure_newline(&mut out);
                            out.push_str("- ");
                            continue;
                        }
                        "br" | "hr" => {
                            ensure_newline(&mut out);
                            continue;
                        }
                        "p" | "div" | "section" | "article" | "main" | "header" | "footer"
                        | "nav" | "tr" | "table" | "ul" | "ol" | "blockquote" | "dd" | "dt" => {
                            ensure_newline(&mut out);
                            continue;
                        }
                        "td" | "th" => {
                            if !out.ends_with('\n') && !out.is_empty() {
                                out.push_str(" | ");
                            }
                            continue;
                        }
                        _ => continue,
                    }
                } else {
                    match tag_name.as_str() {
                        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                            ensure_newline(&mut out);
                            continue;
                        }
                        "pre" => {
                            if in_pre {
                                ensure_newline(&mut out);
                                out.push_str("```\n\n");
                                in_pre = false;
                            }
                            continue;
                        }
                        "code" => {
                            if in_code && !in_pre {
                                out.push('`');
                                in_code = false;
                            }
                            continue;
                        }
                        "p" | "div" | "section" | "article" | "main" | "header" | "footer"
                        | "nav" | "tr" | "table" | "ul" | "ol" | "li" | "blockquote" => {
                            ensure_newline(&mut out);
                            continue;
                        }
                        _ => continue,
                    }
                }
            } else {
                // Unclosed '<', skip character safely.
                i += 1;
                continue;
            }
        }

        if skip_tag.is_some() {
            // Advance to next '<' quickly (UTF-8 safe because '<' is ASCII).
            if let Some(next_lt) = normalized[i..].find('<') {
                i += next_lt;
            } else {
                break;
            }
            continue;
        }

        let next_lt = normalized[i..]
            .find('<')
            .map(|off| i + off)
            .unwrap_or(len);
        let segment = &normalized[i..next_lt];
        i = next_lt;

        let decoded = decode_html_entities(segment);
        if in_pre {
            out.push_str(&decoded);
        } else {
            let mut prev_ws = out.ends_with(' ') || out.ends_with('\n') || out.is_empty();
            for ch in decoded.chars() {
                if ch.is_whitespace() {
                    if !prev_ws {
                        out.push(' ');
                        prev_ws = true;
                    }
                } else {
                    out.push(ch);
                    prev_ws = false;
                }
            }
        }
    }

    if in_pre {
        ensure_newline(&mut out);
        out.push_str("```\n");
    }

    collapse_blank_lines(&out)
}

/// Augment raw text with split snake_case, kebab-case, camelCase, and path
/// sub-tokens so BM25 indexes both exact identifiers and constituent words.
pub fn tokenize_for_bm25(text: &str) -> String {
    let mut extras: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for raw in text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.')) {
        if raw.len() < 3 {
            continue;
        }
        let parts = split_identifier_parts(raw);
        if parts.len() > 1 {
            for p in parts {
                if p.len() >= 2 && seen.insert(p.clone()) {
                    extras.push(p);
                }
            }
        }
    }

    if extras.is_empty() {
        text.to_string()
    } else {
        format!("{text} {}", extras.join(" "))
    }
}

/// Rank `texts` against `query` using HeliosDB-Nano's `Bm25Index` with
/// identifier-aware tokenization, plus IDF-weighted term / substring fallback
/// when BM25 scores all zero (e.g. non-tokenized punctuation or multi-word miss).
pub fn rank_texts_bm25(texts: &[String], query: &str, any_word_fallback: bool) -> Vec<f64> {
    let n = texts.len();
    if n == 0 || query.trim().is_empty() {
        return vec![0.0; n];
    }

    let index = Bm25Index::new();
    let aug_query = tokenize_for_bm25(query);
    for (idx, text) in texts.iter().enumerate() {
        let aug = tokenize_for_bm25(text);
        index.add_document(idx as u64, &aug);
    }

    let mut scores = vec![0.0_f64; n];
    for hit in index.score(&aug_query, Some(n)) {
        if let Some(slot) = scores.get_mut(hit.doc_id as usize) {
            *slot = hit.score;
        }
    }

    // Check if any query term matched strictly; if all zero and fallback is
    // enabled, run IDF-weighted per-term + substring overlap scoring.
    if any_word_fallback && scores.iter().all(|&s| s <= 0.0) {
        let q_lower = query.to_ascii_lowercase();
        let terms = extract_query_terms(query);
        let lower_texts: Vec<String> = texts.iter().map(|t| t.to_ascii_lowercase()).collect();

        // Compute document frequency per term for IDF weighting.
        let mut idf: HashMap<&str, f64> = HashMap::new();
        for term in &terms {
            let df = lower_texts
                .iter()
                .filter(|t| t.contains(term.as_str()))
                .count();
            let weight = ((n as f64 + 1.0) / (df as f64 + 1.0)).ln() + 1.0;
            idf.insert(term.as_str(), weight);
        }

        for (i, low) in lower_texts.iter().enumerate() {
            let mut score = 0.0;
            if !q_lower.trim().is_empty() && low.contains(q_lower.trim()) {
                score += 10.0;
            }
            for term in &terms {
                if low.contains(term.as_str()) {
                    let count = low.matches(term.as_str()).count() as f64;
                    let w = idf.get(term.as_str()).copied().unwrap_or(1.0);
                    score += w * (1.0 + count.ln());
                }
            }
            // Trigram overlap fallback for partial identifiers/typos.
            if score == 0.0 && q_lower.len() >= 3 {
                let tri_hits = trigram_overlap_score(&q_lower, low);
                if tri_hits >= 0.45 {
                    score = tri_hits;
                }
            }
            scores[i] = score;
        }
    }

    scores
}

/// Returns `true` when `text` contains every extracted term of `query`.
pub fn matches_all_query_terms(text: &str, query: &str) -> bool {
    let terms = extract_query_terms(query);
    if terms.is_empty() {
        return false;
    }
    let low = text.to_ascii_lowercase();
    terms.iter().all(|t| low.contains(t.as_str()))
}

/// Greedily select whole chunks inside `budget_bytes`, ranked by BM25 relevance
/// with equal scores broken newest-first (`b.ord.cmp(&a.ord)`). Returned chunks
/// are re-ordered into ascending reading order.
///
/// When `top_budget` is provided, the single highest-scoring chunk may exceed
/// `budget_bytes` up to `top_budget` so a relevant 4 KiB chunk isn't dropped
/// completely in favor of a smaller irrelevant chunk.
pub fn select_chunks_budgeted(
    chunks: &[ContextChunk],
    query: &str,
    budget_bytes: usize,
    top_budget: Option<usize>,
) -> (String, bool) {
    if chunks.is_empty() {
        return (String::new(), false);
    }

    let texts: Vec<String> = chunks
        .iter()
        .map(|c| {
            if c.title.is_empty() {
                c.text.clone()
            } else {
                format!("{}\n{}", c.title, c.text)
            }
        })
        .collect();

    let scores = rank_texts_bm25(&texts, query, true);
    let mut order: Vec<usize> = (0..chunks.len()).collect();
    order.sort_by(|&a, &b| {
        scores[b]
            .total_cmp(&scores[a])
            .then_with(|| chunks[b].ord.cmp(&chunks[a].ord))
    });

    let mut picked: Vec<usize> = Vec::new();
    let mut used = 0usize;
    let mut skipped = false;

    for (rank, &idx) in order.iter().enumerate() {
        let sep = if picked.is_empty() { 0 } else { 1 };
        let cost = chunks[idx].bytes + sep;

        if rank == 0
            && picked.is_empty()
            && scores[idx] > 0.0
            && cost > budget_bytes
            && top_budget.is_some_and(|tb| cost <= tb)
        {
            picked.push(idx);
            used += cost;
            continue;
        }

        if used + cost > budget_bytes {
            skipped = true;
            continue;
        }

        picked.push(idx);
        used += cost;
    }

    // If nothing fit at all (e.g. every chunk > budget_bytes and no top_budget),
    // return a safe char-boundary prefix of the top-ranked chunk and mark skipped.
    if picked.is_empty() {
        if let Some(&first) = order.first() {
            let preview = cap_utf8_bytes(&chunks[first].text, budget_bytes);
            return (preview, true);
        }
        return (String::new(), false);
    }

    picked.sort_by_key(|&i| chunks[i].ord);
    let joined = picked
        .into_iter()
        .map(|i| chunks[i].text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (joined, skipped)
}

/// If `text` is a JSON array of objects (at most [`JSON_SOURCE_MAX_BYTES`]),
/// return the parsed objects and up to 20 discovered top-level key names.
pub fn extract_json_array_rows(text: &str) -> Option<(Vec<JsonValue>, Vec<String>)> {
    if text.len() > JSON_SOURCE_MAX_BYTES {
        return None;
    }
    let trimmed = text.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return None;
    }
    let parsed: JsonValue = serde_json::from_str(trimmed).ok()?;
    let arr = parsed.as_array()?;
    if arr.is_empty() || !arr.iter().all(|item| item.is_object()) {
        return None;
    }
    let mut keys: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in arr.iter().take(64) {
        if let Some(obj) = item.as_object() {
            for k in obj.keys() {
                if seen.insert(k.clone()) {
                    keys.push(k.clone());
                    if keys.len() >= 20 {
                        return Some((arr.clone(), keys));
                    }
                }
            }
        }
    }
    Some((arr.clone(), keys))
}

/// Produce a compact schema-and-rows digest for structured JSON array payloads
/// fitting within `max_bytes`, ranked by `query`.
pub fn shape_digest(text: &str, query: &str, max_bytes: usize) -> Option<String> {
    let (objs, keys) = extract_json_array_rows(text)?;
    let header = format!("{} objects {{{}}}", objs.len(), keys.join(","));
    if header.len() >= max_bytes {
        return Some(cap_utf8_bytes(&header, max_bytes));
    }

    let serialized: Vec<String> = objs
        .iter()
        .map(|o| serde_json::to_string(o).unwrap_or_default())
        .collect();
    let scores = rank_texts_bm25(&serialized, query, true);
    let mut order: Vec<usize> = (0..objs.len()).collect();
    order.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then_with(|| a.cmp(&b)));

    let mut out = header;
    let mut included = 0usize;
    for idx in order {
        let row_line = format!("\n[{idx}] {}", compact_json_row(&objs[idx], &keys, 220));
        if out.len() + row_line.len() > max_bytes {
            break;
        }
        out.push_str(&row_line);
        included += 1;
        if included >= 4 {
            break;
        }
    }
    Some(out)
}

/// Truncate `s` cleanly to at most `max_bytes` UTF-8 bytes without splitting a
/// multi-byte character.
pub fn cap_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Extract normalized search terms from a query string.
pub fn extract_query_terms(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in query.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-')) {
        let low = raw.to_ascii_lowercase();
        if low.len() >= 2 && seen.insert(low.clone()) {
            out.push(low);
        }
        for part in split_identifier_parts(raw) {
            if part.len() >= 2 && seen.insert(part.clone()) {
                out.push(part);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Internals
// ---------------------------------------------------------------------------

fn normalize_text(text: &str) -> String {
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    if stripped.contains("\r\n") {
        stripped.replace("\r\n", "\n")
    } else {
        stripped.to_string()
    }
}

fn ensure_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn ensure_blank_line(out: &mut String) {
    if out.is_empty() {
        return;
    }
    if out.ends_with("\n\n") {
        return;
    }
    if out.ends_with('\n') {
        out.push('\n');
    } else {
        out.push_str("\n\n");
    }
}

fn decode_html_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(semi) = after.find(';').filter(|&p| p <= 10) {
            let entity = &after[1..semi];
            let replacement = match entity {
                "amp" => Some("&"),
                "lt" => Some("<"),
                "gt" => Some(">"),
                "quot" => Some("\""),
                "apos" | "#39" | "#x27" => Some("'"),
                "nbsp" | "#160" => Some(" "),
                _ => None,
            };
            if let Some(rep) = replacement {
                out.push_str(rep);
                rest = &after[semi + 1..];
                continue;
            }
            if let Some(num) = entity.strip_prefix("#x") {
                if let Ok(code) = u32::from_str_radix(num, 16) {
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                        rest = &after[semi + 1..];
                        continue;
                    }
                }
            } else if let Some(num) = entity.strip_prefix('#') {
                if let Ok(code) = num.parse::<u32>() {
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                        rest = &after[semi + 1..];
                        continue;
                    }
                }
            }
        }
        out.push('&');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

fn collapse_blank_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blanks = 0usize;
    for line in s.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            blanks += 1;
            if blanks <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blanks = 0;
            out.push_str(trimmed);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

fn split_identifier_parts(raw: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;

    for ch in raw.chars() {
        if matches!(ch, '_' | '-' | '.' | '/' | '\\' | ':') {
            if !cur.is_empty() {
                parts.push(cur.to_ascii_lowercase());
                cur.clear();
            }
            prev_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
            parts.push(cur.to_ascii_lowercase());
            cur.clear();
        }
        prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        cur.push(ch);
    }
    if !cur.is_empty() {
        parts.push(cur.to_ascii_lowercase());
    }
    parts
}

fn trigram_overlap_score(query: &str, text: &str) -> f64 {
    let q_chars: Vec<char> = query.chars().collect();
    if q_chars.len() < 3 {
        return 0.0;
    }
    let mut total = 0usize;
    let mut hits = 0usize;
    let mut seen: HashSet<String> = HashSet::new();
    for win in q_chars.windows(3) {
        let tri: String = win.iter().collect();
        if !seen.insert(tri.clone()) {
            continue;
        }
        total += 1;
        if text.contains(&tri) {
            hits += 1;
        }
    }
    if total == 0 {
        0.0
    } else {
        hits as f64 / total as f64
    }
}

fn compact_json_row(val: &JsonValue, keys: &[String], max_bytes: usize) -> String {
    let Some(obj) = val.as_object() else {
        return cap_utf8_bytes(&val.to_string(), max_bytes);
    };
    let mut out = String::from("{");
    let mut first = true;
    for k in keys {
        let Some(v) = obj.get(k) else {
            continue;
        };
        let v_str = match v {
            JsonValue::String(s) if s.len() > 80 => {
                format!("\"{}…\"", cap_utf8_bytes(s, 77))
            }
            _ => v.to_string(),
        };
        let piece = if first {
            format!("\"{k}\":{v_str}")
        } else {
            format!(",\"{k}\":{v_str}")
        };
        if out.len() + piece.len() + 1 > max_bytes && !first {
            out.push_str(",…");
            break;
        }
        out.push_str(&piece);
        first = false;
    }
    out.push('}');
    out
}

#[derive(Clone)]
struct Block {
    text: String,
    heading: Option<(usize, String)>,
    is_fence: bool,
    fence_marker: String,
}

fn parse_atx_heading(line: &str) -> Option<(usize, String)> {
    let trimmed = line.trim_start_matches(' ');
    let leading_spaces = line.len() - trimmed.len();
    if leading_spaces > 3 {
        return None;
    }
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim();
    Some((hashes, text.to_string()))
}

fn fence_prefix(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    if count >= 3 {
        Some(ch.to_string().repeat(count))
    } else {
        None
    }
}

fn closes_fence(line: &str, marker: &str) -> bool {
    let trimmed = line.trim();
    let ch = marker.chars().next().unwrap_or('`');
    trimmed.len() >= marker.len() && trimmed.chars().all(|c| c == ch)
}

fn split_md_blocks(src: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut cur_lines: Vec<&str> = Vec::new();
    let mut in_table = false;
    let mut fence_marker: Option<String> = None;

    let flush_plain = |cur: &mut Vec<&str>, blocks: &mut Vec<Block>| {
        if !cur.is_empty() {
            blocks.push(Block {
                text: cur.join("\n"),
                heading: None,
                is_fence: false,
                fence_marker: String::new(),
            });
            cur.clear();
        }
    };

    for line in src.split('\n') {
        if let Some(ref marker) = fence_marker {
            cur_lines.push(line);
            if closes_fence(line, marker) {
                blocks.push(Block {
                    text: cur_lines.join("\n"),
                    heading: None,
                    is_fence: true,
                    fence_marker: marker.clone(),
                });
                cur_lines.clear();
                fence_marker = None;
                in_table = false;
            }
            continue;
        }

        if line.is_empty() {
            flush_plain(&mut cur_lines, &mut blocks);
            in_table = false;
            continue;
        }

        if let Some(marker) = fence_prefix(line) {
            flush_plain(&mut cur_lines, &mut blocks);
            cur_lines.push(line);
            fence_marker = Some(marker);
            in_table = false;
            continue;
        }

        if let Some(heading) = parse_atx_heading(line) {
            flush_plain(&mut cur_lines, &mut blocks);
            blocks.push(Block {
                text: line.to_string(),
                heading: Some(heading),
                is_fence: false,
                fence_marker: String::new(),
            });
            in_table = false;
            continue;
        }

        let is_table_line = line.contains('|');
        if !cur_lines.is_empty() && is_table_line != in_table {
            flush_plain(&mut cur_lines, &mut blocks);
        }
        in_table = is_table_line;
        cur_lines.push(line);
    }

    if let Some(marker) = fence_marker {
        blocks.push(Block {
            text: cur_lines.join("\n"),
            heading: None,
            is_fence: true,
            fence_marker: marker,
        });
    } else {
        flush_plain(&mut cur_lines, &mut blocks);
    }

    blocks
}

fn chunk_markdown(src: &str, cap: usize, line_cut: bool) -> Vec<ContextChunk> {
    let blocks = split_md_blocks(src);
    let mut out: Vec<ContextChunk> = Vec::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut title = String::new();
    let mut run: Vec<String> = Vec::new();

    let flush_run = |run: &mut Vec<String>, title: &str, out: &mut Vec<ContextChunk>| {
        if run.is_empty() {
            return;
        }
        let joined = run.join("\n\n");
        for piece in split_block_to_chunks(&joined, cap, line_cut) {
            let extra_title = if piece.1.is_empty() {
                title.to_string()
            } else if title.is_empty() {
                piece.1
            } else {
                format!("{title} {}", piece.1)
            };
            out.push(ContextChunk {
                ord: out.len(),
                bytes: piece.0.len(),
                text: piece.0,
                title: extra_title,
            });
        }
        run.clear();
    };

    for block in blocks {
        if let Some((level, text)) = block.heading {
            flush_run(&mut run, &title, &mut out);
            while stack.last().is_some_and(|(lvl, _)| *lvl >= level) {
                stack.pop();
            }
            stack.push((level, text));
            title = stack
                .iter()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join(" > ");
            run.push(block.text);
            continue;
        }

        if block.is_fence && block.text.len() > cap {
            flush_run(&mut run, &title, &mut out);
            for fenced_piece in split_oversized_fence(&block.text, &block.fence_marker, cap) {
                out.push(ContextChunk {
                    ord: out.len(),
                    bytes: fenced_piece.len(),
                    text: fenced_piece,
                    title: title.clone(),
                });
            }
            continue;
        }

        let current_len: usize = run.iter().map(|s| s.len() + 2).sum();
        if !run.is_empty() && current_len + block.text.len() > cap {
            flush_run(&mut run, &title, &mut out);
        }
        run.push(block.text);
    }

    flush_run(&mut run, &title, &mut out);
    out
}

fn split_oversized_fence(text: &str, marker: &str, cap: usize) -> Vec<String> {
    let mut lines = text.split('\n').collect::<Vec<_>>();
    if lines.len() < 2 {
        return split_block_to_chunks(text, cap, true)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
    }
    let opener = lines.remove(0);
    let closer = if lines.last().is_some_and(|l| closes_fence(l, marker)) {
        lines.pop().unwrap_or(marker)
    } else {
        marker
    };
    let overhead = opener.len() + closer.len() + 2;
    let body_cap = cap.saturating_sub(overhead).max(64);
    let body = lines.join("\n");
    let mut out = Vec::new();
    for (piece, _) in split_block_to_chunks(&body, body_cap, true) {
        out.push(format!("{opener}\n{piece}\n{closer}"));
    }
    if out.is_empty() {
        out.push(text.to_string());
    }
    out
}

fn chunk_plain_text(src: &str, cap: usize, line_cut: bool) -> Vec<ContextChunk> {
    let mut out = Vec::new();
    if line_cut {
        // Line-aligned small chunks (used by PostToolUse replace).
        let mut buf = String::new();
        for line in src.split_inclusive('\n') {
            if line.len() > cap {
                if !buf.is_empty() {
                    let trimmed = buf.trim_end_matches('\n').to_string();
                    out.push(ContextChunk {
                        ord: out.len(),
                        bytes: trimmed.len(),
                        text: trimmed,
                        title: String::new(),
                    });
                    buf.clear();
                }
                for (piece, boundary_tok) in split_block_to_chunks(line, MAX_CHUNK_BYTES, false) {
                    out.push(ContextChunk {
                        ord: out.len(),
                        bytes: piece.len(),
                        text: piece,
                        title: boundary_tok,
                    });
                }
                continue;
            }
            if !buf.is_empty() && buf.len() + line.len() > cap {
                let trimmed = buf.trim_end_matches('\n').to_string();
                out.push(ContextChunk {
                    ord: out.len(),
                    bytes: trimmed.len(),
                    text: trimmed,
                    title: String::new(),
                });
                buf.clear();
            }
            buf.push_str(line);
        }
        if !buf.is_empty() {
            let trimmed = buf.trim_end_matches('\n').to_string();
            if !trimmed.is_empty() {
                out.push(ContextChunk {
                    ord: out.len(),
                    bytes: trimmed.len(),
                    text: trimmed,
                    title: String::new(),
                });
            }
        }
        return out;
    }

    // Blank-line-separated blocks.
    let mut cur = String::new();
    for para in src.split("\n\n") {
        let p = para.trim_matches('\n');
        if p.is_empty() {
            continue;
        }
        if p.len() > cap {
            if !cur.is_empty() {
                out.push(ContextChunk {
                    ord: out.len(),
                    bytes: cur.len(),
                    text: std::mem::take(&mut cur),
                    title: String::new(),
                });
            }
            for (piece, boundary_tok) in split_block_to_chunks(p, cap, false) {
                out.push(ContextChunk {
                    ord: out.len(),
                    bytes: piece.len(),
                    text: piece,
                    title: boundary_tok,
                });
            }
            continue;
        }
        if !cur.is_empty() && cur.len() + 2 + p.len() > cap {
            out.push(ContextChunk {
                ord: out.len(),
                bytes: cur.len(),
                text: std::mem::take(&mut cur),
                title: String::new(),
            });
        }
        if !cur.is_empty() {
            cur.push_str("\n\n");
        }
        cur.push_str(p);
    }
    if !cur.is_empty() {
        out.push(ContextChunk {
            ord: out.len(),
            bytes: cur.len(),
            text: cur,
            title: String::new(),
        });
    }
    out
}

/// Split an oversized block into `(chunk_text, boundary_spanning_token)` pieces.
fn split_block_to_chunks(block: &str, cap: usize, prefer_lines: bool) -> Vec<(String, String)> {
    if block.len() <= cap {
        return vec![(block.to_string(), String::new())];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let total = block.len();

    while start < total {
        let remaining = total - start;
        if remaining <= cap {
            let tail = block[start..].trim_end_matches('\n').to_string();
            if !tail.is_empty() {
                out.push((tail, String::new()));
            }
            break;
        }
        let mut cut = start + cap;
        while cut > start && !block.is_char_boundary(cut) {
            cut -= 1;
        }
        if prefer_lines {
            if let Some(rel_nl) = block[start..cut].rfind('\n') {
                if rel_nl > 0 {
                    let piece = block[start..start + rel_nl].to_string();
                    out.push((piece, String::new()));
                    start = start + rel_nl + 1;
                    continue;
                }
            }
        } else if let Some(rel_nl) = block[start..cut].rfind('\n') {
            if rel_nl >= cap / 2 {
                let piece = block[start..start + rel_nl].to_string();
                out.push((piece, String::new()));
                start = start + rel_nl + 1;
                continue;
            }
        }
        let tok = token_across_boundary(block, cut).unwrap_or_default();
        let piece = block[start..cut].to_string();
        out.push((piece, tok));
        start = cut;
    }

    out
}

fn token_across_boundary(s: &str, cut: usize) -> Option<String> {
    if cut == 0 || cut >= s.len() {
        return None;
    }
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let before = s[..cut].chars().next_back()?;
    let after = s[cut..].chars().next()?;
    if !is_word(before) || !is_word(after) {
        return None;
    }
    let mut lo = cut;
    let mut steps = 0usize;
    while lo > 0 && steps < 64 {
        let ch = s[..lo].chars().next_back()?;
        if !is_word(ch) {
            break;
        }
        lo -= ch.len_utf8();
        steps += 1;
    }
    let mut hi = cut;
    steps = 0;
    while hi < s.len() && steps < 64 {
        let ch = s[hi..].chars().next()?;
        if !is_word(ch) {
            break;
        }
        hi += ch.len_utf8();
        steps += 1;
    }
    Some(s[lo..hi].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_keeps_heading_hierarchy_and_fences() {
        let md = "# Top\n\nIntro line.\n\n## Sub\n\n```rust\nfn alpha() {}\n```\n";
        assert!(has_markdown_structure(md));
        let chunks = chunk_text(md, ChunkKind::Markdown, MAX_CHUNK_BYTES);
        assert!(chunks.len() >= 2);
        assert_eq!(chunks[0].title, "Top");
        assert!(chunks.iter().any(|c| c.title == "Top > Sub" && c.text.contains("fn alpha()")));
    }

    #[test]
    fn html_to_readable_strips_scripts_and_decodes_entities() {
        let html = "<html><head><style>.x{color:red}</style><script>alert(1)</script></head>\
                    <body><h1>Guide</h1><p>Use &lt;foo&gt; &amp; bar.</p>\
                    <pre><code>let x = 1;</code></pre></body></html>";
        let readable = html_to_readable(html);
        assert!(readable.contains("# Guide"));
        assert!(readable.contains("<foo> & bar."));
        assert!(readable.contains("let x = 1;"));
        assert!(!readable.contains("alert(1)"));
        assert!(!readable.contains("color:red"));
    }

    #[test]
    fn select_chunks_prefers_matching_needle_and_preserves_order() {
        let chunks = vec![
            ContextChunk {
                ord: 0,
                text: "intro section about startup".to_string(),
                bytes: 27,
                title: String::new(),
            },
            ContextChunk {
                ord: 1,
                text: "noise line repeated many times".to_string(),
                bytes: 30,
                title: String::new(),
            },
            ContextChunk {
                ord: 2,
                text: "critical NEEDLE_TOKEN_942 error here".to_string(),
                bytes: 36,
                title: String::new(),
            },
        ];
        let (out, skipped) = select_chunks_budgeted(&chunks, "NEEDLE_TOKEN_942", 45, None);
        assert!(out.contains("NEEDLE_TOKEN_942"));
        assert!(skipped);
    }

    #[test]
    fn shape_digest_summarizes_json_array() {
        let json = r#"[{"id":1,"status":"ok","msg":"boot"},{"id":2,"status":"err","msg":"timeout_db_pool"}]"#;
        let digest = shape_digest(json, "timeout_db_pool", 240).expect("digest");
        assert!(digest.starts_with("2 objects {id,status,msg}"));
        assert!(digest.contains("timeout_db_pool"));
    }
}
