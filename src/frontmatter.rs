//! YAML frontmatter extraction, fence-aware contextual Markdown chunking
//! with ancestor heading breadcrumbs, and `_hdb_plugin_doc_meta` + bulk
//! `_hdb_graph_*` projection.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use heliosdb_nano::{EmbeddedDatabase, Value};
use serde_json::{json, Value as JsonValue};

use crate::artifacts::{extract_markdown_signals_for_doc, top_breadcrumb_artifacts};

/// Metadata table holding parsed YAML frontmatter + content hash per Markdown file.
pub const DOC_META_TABLE: &str = "_hdb_plugin_doc_meta";

const MAX_CHUNK_BODY_BYTES: usize = 2_400;
const IN_BATCH: usize = 200;

/// Extracted YAML frontmatter fields plus line-offset accounting for the body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocFrontmatter {
    pub id: Option<String>,
    pub page_id: Option<String>,
    pub title: Option<String>,
    pub updated_at: Option<String>,
    pub updated_at_epoch: Option<i64>,
    pub version: Option<String>,
    pub source_url: Option<String>,
    pub tags: Vec<String>,
    pub status: Option<String>,
    pub body_start_line: usize,
    pub line_count: usize,
}

impl DocFrontmatter {
    #[must_use]
    pub fn to_compact_json(&self) -> Option<JsonValue> {
        let mut obj = serde_json::Map::new();
        if let Some(id) = &self.id {
            obj.insert("id".into(), json!(id));
        }
        if let Some(page_id) = &self.page_id {
            obj.insert("page_id".into(), json!(page_id));
        }
        if let Some(title) = &self.title {
            obj.insert("title".into(), json!(title));
        }
        if let Some(updated_at) = &self.updated_at {
            obj.insert("updated_at".into(), json!(updated_at));
        }
        if let Some(epoch) = self.updated_at_epoch {
            obj.insert("updated_at_epoch".into(), json!(epoch));
        }
        if let Some(version) = &self.version {
            obj.insert("version".into(), json!(version));
        }
        if let Some(source_url) = &self.source_url {
            obj.insert("source_url".into(), json!(source_url));
        }
        if !self.tags.is_empty() {
            obj.insert("tags".into(), json!(self.tags));
        }
        if let Some(status) = &self.status {
            obj.insert("status".into(), json!(status));
        }
        if obj.is_empty() {
            None
        } else {
            Some(JsonValue::Object(obj))
        }
    }
}

/// Frontmatter-stripped Markdown body paired with parsed metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMarkdown<'a> {
    pub frontmatter: DocFrontmatter,
    pub body: &'a str,
}

/// One breadcrumb-prefixed Markdown chunk ready for `_hdb_graph_nodes` projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreadcrumbChunk {
    pub section_heading: String,
    pub heading_level: u32,
    pub breadcrumb: String,
    pub text: String,
    pub raw_body: String,
    pub start_line: usize,
    pub end_line: usize,
}

/// Full split result for one Markdown document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitMarkdownDoc {
    pub doc_title: String,
    pub frontmatter: DocFrontmatter,
    pub chunks: Vec<BreadcrumbChunk>,
}

/// Statistics returned by [`project_markdown_docs_bulk`].
#[derive(Debug, Clone, Default)]
pub struct MarkdownProjectStats {
    pub docs_seen: u64,
    pub docs_updated: u64,
    pub docs_skipped_unchanged: u64,
    pub sections_inserted: u64,
    pub chunks_inserted: u64,
    pub stale_nodes_deleted: u64,
}

/// Parse leading `--- ... ---` YAML frontmatter cleanly without consuming a `DocChunk`.
#[must_use]
pub fn parse_frontmatter(raw: &str) -> ParsedMarkdown<'_> {
    let trimmed_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let total_lines = trimmed_bom.lines().count().max(1);

    let mut offsets: Vec<(usize, usize, &str)> = Vec::new();
    let mut pos = 0usize;
    for segment in trimmed_bom.split_inclusive('\n') {
        let end = pos + segment.len();
        let line = segment.trim_end_matches(['\r', '\n']);
        offsets.push((pos, end, line));
        pos = end;
    }
    if pos < trimmed_bom.len() {
        offsets.push((pos, trimmed_bom.len(), &trimmed_bom[pos..]));
    }

    if let Some((_, _, first_line)) = offsets.first() {
        if first_line.trim() == "---" {
            if let Some(close_idx) = offsets
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, (_, _, line))| {
                    let t = line.trim();
                    t == "---" || t == "..."
                })
                .map(|(idx, _)| idx)
            {
                // Require at least one `key:` line so a leading horizontal rule
                // in pure prose is not mistaken for YAML frontmatter.
                let yaml_lines: Vec<&str> = offsets[1..close_idx]
                    .iter()
                    .map(|(_, _, line)| *line)
                    .collect();
                let looks_like_yaml = yaml_lines.iter().any(|l| {
                    let t = l.trim();
                    !t.is_empty() && !t.starts_with('#') && t.contains(':')
                });
                if looks_like_yaml {
                    let mut fm = parse_yaml_subset(&yaml_lines);
                    fm.body_start_line = (close_idx + 2).min(total_lines + 1);
                    fm.line_count = total_lines;
                    let body_start = offsets
                        .get(close_idx + 1)
                        .map_or(trimmed_bom.len(), |(s, _, _)| *s);
                    return ParsedMarkdown {
                        frontmatter: fm,
                        body: &trimmed_bom[body_start..],
                    };
                }
            }
        }
    }

    ParsedMarkdown {
        frontmatter: DocFrontmatter {
            body_start_line: 1,
            line_count: total_lines,
            ..Default::default()
        },
        body: trimmed_bom,
    }
}

fn parse_yaml_subset(lines: &[&str]) -> DocFrontmatter {
    let mut fm = DocFrontmatter::default();
    let mut current_list_key: Option<String> = None;

    for raw in lines {
        let stripped_comment = strip_inline_yaml_comment(raw);
        let trimmed = stripped_comment.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if let Some(item) = trimmed.strip_prefix("- ") {
            if let Some(ref k) = current_list_key {
                if matches!(k.as_str(), "tags" | "labels" | "keywords") {
                    let cleaned = unquote_yaml_scalar(item.trim());
                    if !cleaned.is_empty() && !fm.tags.contains(&cleaned) {
                        fm.tags.push(cleaned);
                    }
                }
            }
            continue;
        }

        if let Some((raw_key, raw_val)) = trimmed.split_once(':') {
            let key = raw_key
                .trim()
                .trim_matches(['"', '\''])
                .to_ascii_lowercase();
            let val_trimmed = raw_val.trim();
            if val_trimmed.is_empty() {
                current_list_key = Some(key);
                continue;
            }
            current_list_key = None;

            match key.as_str() {
                "id" | "doc_id" => {
                    let v = unquote_yaml_scalar(val_trimmed);
                    if !v.is_empty() && fm.id.is_none() {
                        fm.id = Some(v);
                    }
                }
                "page_id" | "confluence_id" => {
                    let v = unquote_yaml_scalar(val_trimmed);
                    if !v.is_empty() {
                        fm.page_id = Some(v.clone());
                        if fm.id.is_none() {
                            fm.id = Some(v);
                        }
                    }
                }
                "title" | "name" => {
                    let v = unquote_yaml_scalar(val_trimmed);
                    if !v.is_empty() && fm.title.is_none() {
                        fm.title = Some(v);
                    }
                }
                "updated_at" | "updated" | "last_modified" | "modified" | "date" => {
                    let v = unquote_yaml_scalar(val_trimmed);
                    if !v.is_empty() && fm.updated_at.is_none() {
                        fm.updated_at_epoch = parse_date_to_epoch_secs(&v);
                        fm.updated_at = Some(v);
                    }
                }
                "version" | "revision" => {
                    let v = unquote_yaml_scalar(val_trimmed);
                    if !v.is_empty() {
                        fm.version = Some(v);
                    }
                }
                "source_url" | "url" | "confluence_url" | "web_url" | "canonical_url" | "link" => {
                    let v = unquote_yaml_scalar(val_trimmed);
                    if !v.is_empty() && fm.source_url.is_none() {
                        fm.source_url = Some(v);
                    }
                }
                "status" | "state" => {
                    let v = unquote_yaml_scalar(val_trimmed);
                    if !v.is_empty() {
                        fm.status = Some(v);
                    }
                }
                "tags" | "labels" | "keywords" => {
                    for tag in parse_yaml_tag_list(val_trimmed) {
                        if !fm.tags.contains(&tag) {
                            fm.tags.push(tag);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fm
}

fn strip_inline_yaml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = line.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single
                && !in_double
                && (idx == 0 || bytes[idx - 1].is_ascii_whitespace()) =>
            {
                return &line[..idx];
            }
            _ => {}
        }
    }
    line
}

fn unquote_yaml_scalar(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1]
            .replace("\\\"", "\"")
            .replace("''", "'")
            .trim()
            .to_string()
    } else {
        t.to_string()
    }
}

fn parse_yaml_tag_list(raw: &str) -> Vec<String> {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw.trim());
    inner
        .split(',')
        .map(unquote_yaml_scalar)
        .filter(|s| !s.is_empty())
        .collect()
}

/// Parse ISO-8601 dates (`YYYY-MM-DD`, `YYYY-MM-DDTHH:MM:SS[Z|+HH:MM|-HH:MM]`)
/// or integer Unix timestamps into UTC epoch seconds cleanly in pure Rust.
#[must_use]
pub fn parse_date_to_epoch_secs(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        let num = s.parse::<i64>().ok()?;
        // Treat millisecond epochs (> ~2001 in ms) as milliseconds.
        return Some(if num > 10_000_000_000 {
            num / 1000
        } else {
            num
        });
    }

    let (date_part, rest_part) = match s.find(['T', 't', ' ']) {
        Some(idx) => (&s[..idx], Some(&s[idx + 1..])),
        None => (s, None),
    };
    let mut d = date_part.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let mut secs = days * 86_400;

    if let Some(time_and_tz) = rest_part {
        let time_str = time_and_tz.trim();
        let (hms, tz_offset_secs) = split_time_and_tz(time_str);
        let hms_no_frac = hms.split('.').next().unwrap_or(hms);
        let parts: Vec<&str> = hms_no_frac.split(':').collect();
        if parts.len() >= 2 {
            let hour: i64 = parts[0].parse().ok()?;
            let min: i64 = parts[1].parse().ok()?;
            let sec: i64 = parts.get(2).and_then(|v| v.parse().ok()).unwrap_or(0);
            if (0..24).contains(&hour) && (0..60).contains(&min) && (0..=60).contains(&sec) {
                secs += hour * 3_600 + min * 60 + sec - tz_offset_secs;
            }
        }
    }

    Some(secs)
}

fn split_time_and_tz(s: &str) -> (&str, i64) {
    if let Some(stripped) = s.strip_suffix(['Z', 'z']) {
        return (stripped, 0);
    }
    for sign in ['+', '-'] {
        if let Some(idx) = s.rfind(sign) {
            if idx >= 5 {
                let tz = &s[idx + 1..];
                if let Some((hh, mm)) = tz
                    .split_once(':')
                    .or_else(|| (tz.len() == 4).then(|| tz.split_at(2)))
                {
                    if let (Ok(h), Ok(m)) = (hh.parse::<i64>(), mm.parse::<i64>()) {
                        let mult = if sign == '+' { 1 } else { -1 };
                        return (&s[..idx], mult * (h * 3_600 + m * 60));
                    }
                }
            }
        }
    }
    (s, 0)
}

/// Howard Hinnant's civil-to-days algorithm (UTC epoch 1970-01-01 = 0).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let m = i64::from(month);
    let d = i64::from(day);
    let y = year - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Split Markdown outside fenced code blocks by ATX headings, maintain an
/// ancestor breadcrumb path, attach artifact hints, and wrap each chunk with
/// `[Doc Title | H1 | H2 | artifacts: ...]`.
#[must_use]
pub fn split_markdown_with_breadcrumbs(rel_path: &str, raw: &str) -> SplitMarkdownDoc {
    let parsed = parse_frontmatter(raw);
    let fm = parsed.frontmatter.clone();
    let base_line = fm.body_start_line.max(1);

    let file_stem = Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(rel_path)
        .to_string();

    let first_h1 = find_first_h1(parsed.body);
    let doc_title = fm
        .title
        .clone()
        .or(first_h1)
        .unwrap_or_else(|| file_stem.clone());

    struct RawSection {
        heading: String,
        level: u32,
        breadcrumb_parts: Vec<String>,
        lines: Vec<(usize, String)>,
    }

    let mut sections: Vec<RawSection> = Vec::new();
    let mut heading_stack: Vec<(u32, String)> = Vec::new();
    let mut cur_heading = doc_title.clone();
    let mut cur_level: u32 = 0;
    let mut cur_lines: Vec<(usize, String)> = Vec::new();

    let mut fence: Option<(char, usize)> = None;
    for (idx, line) in parsed.body.lines().enumerate() {
        let line_no = base_line + idx;
        let trimmed = line.trim_start();
        if let Some((ch, len)) = parse_fence_marker(trimmed) {
            match fence {
                None => fence = Some((ch, len)),
                Some((open_ch, open_len))
                    if ch == open_ch && len >= open_len && trimmed[len..].trim().is_empty() =>
                {
                    fence = None;
                }
                _ => {}
            }
            cur_lines.push((line_no, line.to_string()));
            continue;
        }

        if fence.is_none() {
            if let Some((level, heading_text)) = parse_atx_heading(trimmed) {
                if cur_lines.iter().any(|(_, l)| !l.trim().is_empty()) {
                    sections.push(RawSection {
                        heading: cur_heading.clone(),
                        level: cur_level,
                        breadcrumb_parts: build_breadcrumb_parts(&doc_title, &heading_stack),
                        lines: std::mem::take(&mut cur_lines),
                    });
                } else {
                    cur_lines.clear();
                }

                while heading_stack.last().is_some_and(|(lvl, _)| *lvl >= level) {
                    heading_stack.pop();
                }
                heading_stack.push((level, heading_text.clone()));
                cur_heading = heading_text;
                cur_level = level;
                cur_lines.push((line_no, line.to_string()));
                continue;
            }
        }

        cur_lines.push((line_no, line.to_string()));
    }

    if cur_lines.iter().any(|(_, l)| !l.trim().is_empty()) {
        sections.push(RawSection {
            heading: cur_heading,
            level: cur_level,
            breadcrumb_parts: build_breadcrumb_parts(&doc_title, &heading_stack),
            lines: cur_lines,
        });
    }

    let mut chunks = Vec::new();
    for sec in sections {
        for (sub_lines, start_line, end_line) in split_oversized_section(&sec.lines) {
            let raw_body = sub_lines.join("\n").trim().to_string();
            if raw_body.is_empty() {
                continue;
            }
            let sig = extract_markdown_signals_for_doc(rel_path, &raw_body);
            let top_artifacts = top_breadcrumb_artifacts(&sig.artifacts, 5);
            let breadcrumb_label = sec.breadcrumb_parts.join(" | ");
            let header = if top_artifacts.is_empty() {
                format!("[{breadcrumb_label}]")
            } else {
                format!(
                    "[{breadcrumb_label} | artifacts: {}]",
                    top_artifacts.join(", ")
                )
            };
            let text = format!("{header}\n{raw_body}");
            chunks.push(BreadcrumbChunk {
                section_heading: sec.heading.clone(),
                heading_level: sec.level,
                breadcrumb: breadcrumb_label,
                text,
                raw_body,
                start_line,
                end_line,
            });
        }
    }

    SplitMarkdownDoc {
        doc_title,
        frontmatter: fm,
        chunks,
    }
}

fn find_first_h1(body: &str) -> Option<String> {
    let mut fence: Option<(char, usize)> = None;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if let Some((ch, len)) = parse_fence_marker(trimmed) {
            match fence {
                None => fence = Some((ch, len)),
                Some((open_ch, open_len))
                    if ch == open_ch && len >= open_len && trimmed[len..].trim().is_empty() =>
                {
                    fence = None;
                }
                _ => {}
            }
            continue;
        }
        if fence.is_none() {
            if let Some((1, heading)) = parse_atx_heading(trimmed) {
                return Some(heading);
            }
        }
    }
    None
}

fn parse_fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    (count >= 3).then_some((first, count))
}

fn parse_atx_heading(trimmed: &str) -> Option<(u32, String)> {
    let hashes = trimmed.chars().take_while(|&c| c == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &trimmed[hashes..];
    if !after.starts_with([' ', '\t']) {
        return None;
    }
    let text = after
        .trim()
        .trim_end_matches(|c: char| c == '#' || c.is_whitespace())
        .to_string();
    (!text.is_empty()).then_some((hashes as u32, text))
}

fn build_breadcrumb_parts(doc_title: &str, stack: &[(u32, String)]) -> Vec<String> {
    let mut parts = vec![doc_title.to_string()];
    for (_, heading) in stack {
        if !heading.eq_ignore_ascii_case(doc_title) && parts.last() != Some(heading) {
            parts.push(heading.clone());
        }
    }
    parts
}

fn split_oversized_section(lines: &[(usize, String)]) -> Vec<(Vec<String>, usize, usize)> {
    if lines.is_empty() {
        return Vec::new();
    }
    let total_bytes: usize = lines.iter().map(|(_, l)| l.len() + 1).sum();
    if total_bytes <= MAX_CHUNK_BODY_BYTES {
        let start = lines.first().map_or(1, |(ln, _)| *ln);
        let end = lines.last().map_or(start, |(ln, _)| *ln);
        return vec![(lines.iter().map(|(_, l)| l.clone()).collect(), start, end)];
    }

    let mut out = Vec::new();
    let mut buf: Vec<(usize, String)> = Vec::new();
    let mut buf_bytes = 0usize;
    let mut fence: Option<(char, usize)> = None;

    for (ln, line) in lines {
        let trimmed = line.trim_start();
        if let Some((ch, len)) = parse_fence_marker(trimmed) {
            match fence {
                None => fence = Some((ch, len)),
                Some((open_ch, open_len))
                    if ch == open_ch && len >= open_len && trimmed[len..].trim().is_empty() =>
                {
                    fence = None;
                }
                _ => {}
            }
        }

        let is_blank = fence.is_none() && trimmed.is_empty();
        if is_blank && buf_bytes >= MAX_CHUNK_BODY_BYTES && !buf.is_empty() {
            let start = buf.first().map_or(1, |(n, _)| *n);
            let end = buf.last().map_or(start, |(n, _)| *n);
            out.push((buf.iter().map(|(_, s)| s.clone()).collect(), start, end));
            buf.clear();
            buf_bytes = 0;
        }
        buf_bytes += line.len() + 1;
        buf.push((*ln, line.clone()));
    }

    if !buf.is_empty() {
        let start = buf.first().map_or(1, |(n, _)| *n);
        let end = buf.last().map_or(start, |(n, _)| *n);
        out.push((buf.iter().map(|(_, s)| s.clone()).collect(), start, end));
    }
    out
}

/// Strip leading `[breadcrumb]\n` line when scanning raw chunk text or rendering previews.
#[must_use]
pub fn strip_breadcrumb_header(text: &str) -> &str {
    if let Some((first, rest)) = text.split_once('\n') {
        if first.starts_with('[') && first.ends_with(']') {
            return rest;
        }
    }
    text
}

/// Ensure `_hdb_plugin_doc_meta` exists. Safe to run repeatedly.
pub fn ensure_doc_meta_table(db: &EmbeddedDatabase) -> Result<()> {
    db.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {DOC_META_TABLE} (\
            rel_path         TEXT PRIMARY KEY, \
            repo_root        TEXT, \
            doc_id           TEXT, \
            page_id          TEXT, \
            title            TEXT, \
            updated_at       TEXT, \
            updated_at_epoch BIGINT, \
            version          TEXT, \
            source_url       TEXT, \
            tags_json        TEXT, \
            status           TEXT, \
            content_hash     TEXT NOT NULL, \
            body_start_line  INT NOT NULL, \
            line_count       INT NOT NULL\
        )"
    ))
    .map_err(|e| anyhow::anyhow!("create {DOC_META_TABLE}: {e}"))?;
    Ok(())
}

/// Parse `"doc:<rel_path>:chunk:<n>"`, `"doc:<rel_path>:sec:<n>"`, or `"doc:<rel_path>"`.
#[must_use]
pub fn parse_doc_rel_path_from_source_ref(source_ref: &str) -> Option<&str> {
    let body = source_ref.strip_prefix("doc:")?;
    if let Some((head, tail)) = body.rsplit_once(":chunk:") {
        if tail.chars().all(|c| c.is_ascii_digit()) && !tail.is_empty() {
            return Some(head);
        }
    }
    if let Some((head, tail)) = body.rsplit_once(":sec:") {
        if tail.chars().all(|c| c.is_ascii_digit()) && !tail.is_empty() {
            return Some(head);
        }
    }
    (!body.is_empty()).then_some(body)
}

/// Look up inherited document frontmatter JSON by relative path.
#[must_use]
pub fn lookup_doc_meta(db: &EmbeddedDatabase, rel_path: &str) -> Option<JsonValue> {
    let probe = db.query(&format!("SELECT 1 FROM {DOC_META_TABLE} LIMIT 1"), &[]);
    if probe.is_err() {
        return None;
    }
    let rows = db
        .query_params(
            &format!(
                "SELECT doc_id, page_id, title, updated_at, updated_at_epoch, version, source_url, tags_json, status, body_start_line \
                 FROM {DOC_META_TABLE} WHERE rel_path = $1 LIMIT 1"
            ),
            &[Value::String(rel_path.to_string())],
        )
        .ok()?;
    let row = rows.first()?;
    let mut obj = serde_json::Map::new();
    if let Some(s) = as_str(row.get(0)) {
        obj.insert("id".into(), json!(s));
    }
    if let Some(s) = as_str(row.get(1)) {
        obj.insert("page_id".into(), json!(s));
    }
    if let Some(s) = as_str(row.get(2)) {
        obj.insert("title".into(), json!(s));
    }
    if let Some(s) = as_str(row.get(3)) {
        obj.insert("updated_at".into(), json!(s));
    }
    if let Some(n) = as_i64(row.get(4)) {
        obj.insert("updated_at_epoch".into(), json!(n));
    }
    if let Some(s) = as_str(row.get(5)) {
        obj.insert("version".into(), json!(s));
    }
    if let Some(s) = as_str(row.get(6)) {
        obj.insert("source_url".into(), json!(s));
    }
    if let Some(tags_raw) = as_str(row.get(7)) {
        if let Ok(tags) = serde_json::from_str::<Vec<String>>(&tags_raw) {
            if !tags.is_empty() {
                obj.insert("tags".into(), json!(tags));
            }
        }
    }
    if let Some(s) = as_str(row.get(8)) {
        obj.insert("status".into(), json!(s));
    }
    if let Some(n) = as_i64(row.get(9)) {
        if n > 1 {
            obj.insert("body_start_line".into(), json!(n));
        }
    }
    (!obj.is_empty()).then_some(JsonValue::Object(obj))
}

/// Convenience helper returning inherited `doc_meta` for any `doc:<path>...` `source_ref`.
#[must_use]
pub fn lookup_doc_meta_for_source_ref(
    db: &EmbeddedDatabase,
    source_ref: &str,
) -> Option<JsonValue> {
    let rel_path = parse_doc_rel_path_from_source_ref(source_ref)?;
    lookup_doc_meta(db, rel_path)
}

/// Batch-project Markdown documents into `_hdb_plugin_doc_meta` and `_hdb_graph_nodes`
/// (`DocSection` + `DocChunk` with `PART_OF` edges), skipping unchanged files by
/// `(embed_preset + raw_content)` blake3 digest.
pub fn project_markdown_docs_bulk(
    db: &EmbeddedDatabase,
    repo_root: &str,
    embed_preset: &str,
    docs: &[(String, String)],
) -> Result<MarkdownProjectStats> {
    heliosdb_nano::graph_rag::schema::ensure_tables(db)?;
    ensure_doc_meta_table(db)?;

    let mut stats = MarkdownProjectStats {
        docs_seen: docs.len() as u64,
        ..Default::default()
    };
    if docs.is_empty() {
        return Ok(stats);
    }

    let mut existing_hashes: HashMap<String, String> = HashMap::new();
    for row in db.query(
        &format!("SELECT rel_path, content_hash FROM {DOC_META_TABLE}"),
        &[],
    )? {
        if let (Some(p), Some(h)) = (as_str(row.get(0)), as_str(row.get(1))) {
            existing_hashes.insert(p, h);
        }
    }

    struct PreparedDoc {
        rel_path: String,
        content_hash: String,
        split: SplitMarkdownDoc,
    }

    let mut changed: Vec<PreparedDoc> = Vec::new();
    for (rel_path, raw) in docs {
        let content_hash = hash_with_preset(embed_preset, raw);
        if existing_hashes
            .get(rel_path)
            .is_some_and(|h| h == &content_hash)
        {
            stats.docs_skipped_unchanged += 1;
            continue;
        }
        let mut split = split_markdown_with_breadcrumbs(rel_path, raw);
        if split.frontmatter.title.is_none() {
            split.frontmatter.title = Some(split.doc_title.clone());
        }
        changed.push(PreparedDoc {
            rel_path: rel_path.clone(),
            content_hash,
            split,
        });
    }

    if changed.is_empty() {
        return Ok(stats);
    }

    let changed_set: HashSet<&str> = changed.iter().map(|d| d.rel_path.as_str()).collect();
    let mut stale_node_ids: Vec<i64> = Vec::new();
    for row in db.query(
        "SELECT node_id, source_ref FROM _hdb_graph_nodes WHERE source_ref LIKE 'doc:%'",
        &[],
    )? {
        let Some(node_id) = as_i64(row.get(0)) else {
            continue;
        };
        let Some(src_ref) = as_str(row.get(1)) else {
            continue;
        };
        if let Some(rel) = parse_doc_rel_path_from_source_ref(&src_ref) {
            if changed_set.contains(rel) {
                stale_node_ids.push(node_id);
            }
        }
    }
    stale_node_ids.sort_unstable();
    stale_node_ids.dedup();

    let mut stale_edge_ids: Vec<i64> = Vec::new();
    for batch in stale_node_ids.chunks(IN_BATCH) {
        let csv = join_ids(batch);
        for col in ["from_node", "to_node"] {
            for row in db.query(
                &format!("SELECT edge_id FROM _hdb_graph_edges WHERE {col} IN ({csv})"),
                &[],
            )? {
                if let Some(eid) = as_i64(row.get(0)) {
                    stale_edge_ids.push(eid);
                }
            }
        }
    }
    stale_edge_ids.sort_unstable();
    stale_edge_ids.dedup();

    let owned = !db.in_transaction();
    if owned {
        db.begin()?;
    }

    let res = (|| -> Result<()> {
        for batch in stale_edge_ids.chunks(IN_BATCH) {
            db.execute(&format!(
                "DELETE FROM _hdb_graph_edges WHERE edge_id IN ({})",
                join_ids(batch)
            ))?;
        }
        for batch in stale_node_ids.chunks(IN_BATCH) {
            db.execute(&format!(
                "DELETE FROM _hdb_graph_nodes WHERE node_id IN ({})",
                join_ids(batch)
            ))?;
        }
        stats.stale_nodes_deleted = stale_node_ids.len() as u64;

        // Upsert metadata rows cleanly.
        for doc in &changed {
            let fm = &doc.split.frontmatter;
            let tags_json = serde_json::to_string(&fm.tags).unwrap_or_else(|_| "[]".into());
            db.execute_params(
                &format!(
                    "INSERT INTO {DOC_META_TABLE} (\
                        rel_path, repo_root, doc_id, page_id, title, updated_at, \
                        updated_at_epoch, version, source_url, tags_json, status, \
                        content_hash, body_start_line, line_count\
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
                    ON CONFLICT (rel_path) DO UPDATE SET \
                        repo_root = EXCLUDED.repo_root, \
                        doc_id = EXCLUDED.doc_id, \
                        page_id = EXCLUDED.page_id, \
                        title = EXCLUDED.title, \
                        updated_at = EXCLUDED.updated_at, \
                        updated_at_epoch = EXCLUDED.updated_at_epoch, \
                        version = EXCLUDED.version, \
                        source_url = EXCLUDED.source_url, \
                        tags_json = EXCLUDED.tags_json, \
                        status = EXCLUDED.status, \
                        content_hash = EXCLUDED.content_hash, \
                        body_start_line = EXCLUDED.body_start_line, \
                        line_count = EXCLUDED.line_count"
                ),
                &[
                    Value::String(doc.rel_path.clone()),
                    Value::String(repo_root.to_string()),
                    opt_text(fm.id.as_deref()),
                    opt_text(fm.page_id.as_deref()),
                    opt_text(fm.title.as_deref()),
                    opt_text(fm.updated_at.as_deref()),
                    fm.updated_at_epoch.map_or(Value::Null, Value::Int8),
                    opt_text(fm.version.as_deref()),
                    opt_text(fm.source_url.as_deref()),
                    Value::String(tags_json),
                    opt_text(fm.status.as_deref()),
                    Value::String(doc.content_hash.clone()),
                    Value::Int4(fm.body_start_line as i32),
                    Value::Int4(fm.line_count as i32),
                ],
            )?;
            stats.docs_updated += 1;
        }

        // Collect all DocSection and DocChunk nodes first, then bulk-insert with RETURNING.
        struct NodeSpec {
            kind: &'static str,
            source_ref: String,
            title: String,
            text: String,
            extra: String,
            parent_sec_idx: Option<usize>,
        }

        let mut section_specs: Vec<NodeSpec> = Vec::new();
        let mut chunk_specs: Vec<NodeSpec> = Vec::new();

        for doc in &changed {
            let mut last_sec_key: Option<(String, usize)> = None;
            for (chunk_idx, chunk) in doc.split.chunks.iter().enumerate() {
                let sec_idx = if let Some((ref prev_heading, idx)) = last_sec_key {
                    if prev_heading == &chunk.section_heading {
                        idx
                    } else {
                        let new_idx = section_specs.len();
                        let sec_ref = format!("doc:{}:sec:{chunk_idx}", doc.rel_path);
                        let extra = json!({
                            "rel_path": doc.rel_path,
                            "start_line": chunk.start_line,
                            "end_line": chunk.end_line,
                            "breadcrumb": chunk.breadcrumb,
                            "heading_level": chunk.heading_level,
                        })
                        .to_string();
                        let sec_preview: String = chunk.raw_body.chars().take(1_200).collect();
                        section_specs.push(NodeSpec {
                            kind: "DocSection",
                            source_ref: sec_ref,
                            title: chunk.section_heading.clone(),
                            text: format!("[{}]\n{sec_preview}", chunk.breadcrumb),
                            extra,
                            parent_sec_idx: None,
                        });
                        last_sec_key = Some((chunk.section_heading.clone(), new_idx));
                        new_idx
                    }
                } else {
                    let new_idx = section_specs.len();
                    let sec_ref = format!("doc:{}:sec:{chunk_idx}", doc.rel_path);
                    let extra = json!({
                        "rel_path": doc.rel_path,
                        "start_line": chunk.start_line,
                        "end_line": chunk.end_line,
                        "breadcrumb": chunk.breadcrumb,
                        "heading_level": chunk.heading_level,
                    })
                    .to_string();
                    let sec_preview: String = chunk.raw_body.chars().take(1_200).collect();
                    section_specs.push(NodeSpec {
                        kind: "DocSection",
                        source_ref: sec_ref,
                        title: chunk.section_heading.clone(),
                        text: format!("[{}]\n{sec_preview}", chunk.breadcrumb),
                        extra,
                        parent_sec_idx: None,
                    });
                    last_sec_key = Some((chunk.section_heading.clone(), new_idx));
                    new_idx
                };

                let chunk_ref = format!("doc:{}:chunk:{chunk_idx}", doc.rel_path);
                let extra = json!({
                    "rel_path": doc.rel_path,
                    "start_line": chunk.start_line,
                    "end_line": chunk.end_line,
                    "breadcrumb": chunk.breadcrumb,
                    "heading_level": chunk.heading_level,
                })
                .to_string();
                chunk_specs.push(NodeSpec {
                    kind: "DocChunk",
                    source_ref: chunk_ref,
                    title: chunk.section_heading.clone(),
                    text: chunk.text.clone(),
                    extra,
                    parent_sec_idx: Some(sec_idx),
                });
            }
        }

        let mut sec_node_ids: Vec<i64> = Vec::with_capacity(section_specs.len());
        for batch in section_specs.chunks(IN_BATCH) {
            let mut sql = String::from(
                "INSERT INTO _hdb_graph_nodes (node_kind, source_ref, title, text, extra) VALUES ",
            );
            let mut params = Vec::with_capacity(batch.len() * 5);
            for (i, n) in batch.iter().enumerate() {
                if i != 0 {
                    sql.push_str(", ");
                }
                let b = params.len();
                sql.push_str(&format!(
                    "(${}, ${}, ${}, ${}, ${})",
                    b + 1,
                    b + 2,
                    b + 3,
                    b + 4,
                    b + 5
                ));
                params.push(Value::String(n.kind.to_string()));
                params.push(Value::String(n.source_ref.clone()));
                params.push(Value::String(n.title.clone()));
                params.push(Value::String(n.text.clone()));
                params.push(Value::String(n.extra.clone()));
            }
            sql.push_str(" RETURNING node_id");
            let (_, rows) = db.execute_params_returning(&sql, &params)?;
            for row in rows {
                if let Some(id) = as_i64(row.get(0)) {
                    sec_node_ids.push(id);
                }
            }
        }
        stats.sections_inserted = sec_node_ids.len() as u64;

        let mut part_of_edges: Vec<(i64, i64)> = Vec::with_capacity(chunk_specs.len());
        for batch in chunk_specs.chunks(IN_BATCH) {
            let mut sql = String::from(
                "INSERT INTO _hdb_graph_nodes (node_kind, source_ref, title, text, extra) VALUES ",
            );
            let mut params = Vec::with_capacity(batch.len() * 5);
            for (i, n) in batch.iter().enumerate() {
                if i != 0 {
                    sql.push_str(", ");
                }
                let b = params.len();
                sql.push_str(&format!(
                    "(${}, ${}, ${}, ${}, ${})",
                    b + 1,
                    b + 2,
                    b + 3,
                    b + 4,
                    b + 5
                ));
                params.push(Value::String(n.kind.to_string()));
                params.push(Value::String(n.source_ref.clone()));
                params.push(Value::String(n.title.clone()));
                params.push(Value::String(n.text.clone()));
                params.push(Value::String(n.extra.clone()));
            }
            sql.push_str(" RETURNING node_id");
            let (_, rows) = db.execute_params_returning(&sql, &params)?;
            for (spec, row) in batch.iter().zip(rows) {
                if let Some(cid) = as_i64(row.get(0)) {
                    stats.chunks_inserted += 1;
                    if let Some(sec_idx) = spec.parent_sec_idx {
                        if let Some(&pid) = sec_node_ids.get(sec_idx) {
                            part_of_edges.push((cid, pid));
                        }
                    }
                }
            }
        }

        for batch in part_of_edges.chunks(250) {
            let mut sql = String::from(
                "INSERT INTO _hdb_graph_edges (from_node, to_node, edge_kind, weight) VALUES ",
            );
            let mut params = Vec::with_capacity(batch.len() * 2);
            for (i, (from_id, to_id)) in batch.iter().enumerate() {
                if i != 0 {
                    sql.push_str(", ");
                }
                let b = params.len();
                sql.push_str(&format!("(${}, ${}, 'PART_OF', 1.0)", b + 1, b + 2));
                params.push(Value::Int8(*from_id));
                params.push(Value::Int8(*to_id));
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

fn hash_with_preset(preset: &str, raw: &str) -> String {
    crate::distill::blake_hex(&format!("{preset}\0{}\0{raw}", raw.len()))
}

fn opt_text(s: Option<&str>) -> Value {
    match s {
        Some(v) => Value::String(v.to_string()),
        None => Value::Null,
    }
}

fn join_ids(ids: &[i64]) -> String {
    ids.iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_is_stripped_and_inherited_across_chunks() {
        let md = "\u{FEFF}---\nid: \"98765\"\ntitle: \"2.8 SGA-PGA-RAM Optimierung\"\nupdated_at: \"2026-04-01T10:30:00Z\"\nversion: \"14\"\nsource_url: \"https://wiki.corp.local/pages/98765\"\ntags: [oracle, exacc, awr]\nstatus: published\n---\n\n## Ziel\n\nCheck AWR stats with `db_mem_opt.bash`.\n\n```bash\n# bash comment is NOT a heading\necho ok\n```\n\n## Debugging\n\nInspect `exacc_adhoc_cmd.yml`.\n";
        let split = split_markdown_with_breadcrumbs("ops/mem.md", md);
        assert_eq!(split.doc_title, "2.8 SGA-PGA-RAM Optimierung");
        assert_eq!(split.frontmatter.id.as_deref(), Some("98765"));
        assert_eq!(split.frontmatter.version.as_deref(), Some("14"));
        assert_eq!(
            split.frontmatter.source_url.as_deref(),
            Some("https://wiki.corp.local/pages/98765")
        );
        assert_eq!(split.frontmatter.tags, vec!["oracle", "exacc", "awr"]);
        assert_eq!(split.frontmatter.updated_at_epoch, Some(1_775_039_400));
        assert_eq!(split.frontmatter.body_start_line, 10);

        // Chunks only reflect headings (`Ziel`, `Debugging`), never raw YAML or fence comments.
        assert_eq!(split.chunks.len(), 2);
        assert_eq!(split.chunks[0].section_heading, "Ziel");
        assert!(split.chunks[0]
            .text
            .starts_with("[2.8 SGA-PGA-RAM Optimierung | Ziel | artifacts: db_mem_opt.bash]"));
        assert!(split.chunks[0]
            .raw_body
            .contains("# bash comment is NOT a heading"));
        assert_eq!(split.chunks[1].section_heading, "Debugging");
        assert!(split.chunks[1].text.starts_with(
            "[2.8 SGA-PGA-RAM Optimierung | Debugging | artifacts: exacc_adhoc_cmd.yml]"
        ));
    }

    #[test]
    fn bulk_projection_skips_unchanged_and_attaches_doc_meta() {
        let dir = tempfile::tempdir().unwrap();
        let db = EmbeddedDatabase::new(dir.path()).unwrap();
        let md = "---\npage_id: \"42\"\ntitle: \"AWR Runbook\"\nsource_url: \"https://wiki/42\"\n---\n\n## Overview\n\nRun `check.sh`.\n";
        let docs = vec![("runbooks/awr.md".to_string(), md.to_string())];

        let st1 = project_markdown_docs_bulk(
            &db,
            dir.path().to_str().unwrap(),
            "bge-small-en-v1.5",
            &docs,
        )
        .unwrap();
        assert_eq!(st1.docs_updated, 1);
        assert_eq!(st1.chunks_inserted, 1);

        let st2 = project_markdown_docs_bulk(
            &db,
            dir.path().to_str().unwrap(),
            "bge-small-en-v1.5",
            &docs,
        )
        .unwrap();
        assert_eq!(st2.docs_updated, 0);
        assert_eq!(st2.docs_skipped_unchanged, 1);

        let meta = lookup_doc_meta_for_source_ref(&db, "doc:runbooks/awr.md:chunk:0").unwrap();
        assert_eq!(meta["page_id"], "42");
        assert_eq!(meta["source_url"], "https://wiki/42");
    }
}
