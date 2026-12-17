//! Lightweight extraction of operational artifacts (`*.yml`, `*.bash`,
//! CLI `--flags`, `schema.table`, hosts, GitLab/GitHub URLs) and Markdown/wiki
//! links from prose knowledge bases and runbooks.
//!
//! Enables zero-external-script `Artifact` graph nodes, `REFERENCES_ARTIFACT`
//! / `DOC_LINKS_TO` / `RESOLVES_TO` edges, breadcrumb artifact hints, and
//! single-call reverse fan-out queries on documentation corpora.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

/// Category of an extracted operational artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ArtifactKind {
    ScriptOrFile,
    CommandOrTable,
    CliFlag,
    HostOrUrl,
}

impl ArtifactKind {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::ScriptOrFile => "script_or_file",
            Self::CommandOrTable => "command_or_table",
            Self::CliFlag => "cli_flag",
            Self::HostOrUrl => "host_or_url",
        }
    }

    #[must_use]
    pub fn from_str_lossy(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "script_or_file" => Some(Self::ScriptOrFile),
            "command_or_table" => Some(Self::CommandOrTable),
            "cli_flag" => Some(Self::CliFlag),
            "host_or_url" => Some(Self::HostOrUrl),
            _ => None,
        }
    }

    /// Canonical graph `source_ref` shared across chunks & docs.
    #[must_use]
    pub fn source_ref(&self, canonical: &str) -> String {
        format!(
            "artifact:{}:{}",
            self.as_str(),
            canonical.to_ascii_lowercase()
        )
    }
}

/// One normalized artifact reference found inside a Markdown section or chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactMention {
    pub kind: ArtifactKind,
    /// Normalized lowercase identifier used for deduplication and matching.
    pub canonical: String,
    /// Human-readable original spelling (trimmed of punctuation).
    pub display: String,
}

/// Internal Markdown or Obsidian wiki link pointing to another document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocLink {
    pub raw_target: String,
    pub resolved_target: String,
    pub label: Option<String>,
    pub is_wikilink: bool,
}

/// Combined artifact + doc-link extraction output for a Markdown snippet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractedMarkdownSignals {
    pub artifacts: Vec<ArtifactMention>,
    pub doc_links: Vec<DocLink>,
}

const SCRIPT_AND_FILE_EXTS: &[&str] = &[
    "yml",
    "yaml",
    "bash",
    "sh",
    "zsh",
    "py",
    "sql",
    "rs",
    "go",
    "ts",
    "tsx",
    "js",
    "jsx",
    "toml",
    "json",
    "ini",
    "conf",
    "cfg",
    "cnf",
    "env",
    "tf",
    "hcl",
    "service",
    "ps1",
    "ora",
    "xml",
    "properties",
];

const HOST_TLDS: &[&str] = &[
    "com", "net", "org", "io", "dev", "app", "cloud", "svc", "internal", "local", "corp", "lan",
    "home", "intra", "prod", "stage", "test", "de", "ch", "at", "eu", "uk", "fr", "nl", "us",
];

/// Choose up to `max` high-signal artifact display names to include in a chunk's
/// deterministic `[Title | H1 | H2 | artifacts: ...]` contextual breadcrumb.
#[must_use]
pub fn top_breadcrumb_artifacts(mentions: &[ArtifactMention], max: usize) -> Vec<String> {
    if max == 0 || mentions.is_empty() {
        return Vec::new();
    }
    let mut ordered: Vec<&ArtifactMention> = mentions.iter().collect();
    ordered.sort_by_key(|m| (m.kind, m.canonical.as_str()));
    let mut out = Vec::with_capacity(max.min(ordered.len()));
    let mut seen = HashSet::new();
    for m in ordered {
        if out.len() >= max {
            break;
        }
        if seen.insert(m.canonical.as_str()) {
            out.push(m.display.clone());
        }
    }
    out
}

/// Extract operational artifacts and relative doc/wiki links from Markdown text.
#[must_use]
pub fn extract_markdown_signals(text: &str) -> ExtractedMarkdownSignals {
    extract_markdown_signals_for_doc("", text)
}

/// Extract operational artifacts and resolve relative links against `current_rel_path`.
#[must_use]
pub fn extract_markdown_signals_for_doc(
    current_rel_path: &str,
    text: &str,
) -> ExtractedMarkdownSignals {
    let mut by_key: BTreeMap<(ArtifactKind, String), ArtifactMention> = BTreeMap::new();
    let mut links: Vec<DocLink> = Vec::new();
    let mut seen_links: HashSet<String> = HashSet::new();

    let mut fence_char: Option<char> = None;
    let mut fence_len: usize = 0;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start();
        if let Some((ch, len)) = parse_fence_marker(trimmed) {
            match fence_char {
                None => {
                    fence_char = Some(ch);
                    fence_len = len;
                    continue;
                }
                Some(open_ch)
                    if ch == open_ch && len >= fence_len && trimmed[len..].trim().is_empty() =>
                {
                    fence_char = None;
                    fence_len = 0;
                    continue;
                }
                _ => {}
            }
        }

        let in_fence = fence_char.is_some();
        if !in_fence {
            extract_links_from_line(current_rel_path, raw_line, &mut seen_links, &mut links);
        }

        // Scan inline backticks and code-fence content with CLI-flag + table sensitivity.
        if in_fence {
            scan_segment_tokens(raw_line, true, &mut by_key);
        } else {
            scan_prose_with_backticks(raw_line, &mut by_key);
        }
    }

    ExtractedMarkdownSignals {
        artifacts: by_key.into_values().collect(),
        doc_links: links,
    }
}

fn parse_fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count >= 3 {
        Some((first, count))
    } else {
        None
    }
}

fn scan_prose_with_backticks(
    line: &str,
    out: &mut BTreeMap<(ArtifactKind, String), ArtifactMention>,
) {
    let mut rest = line;
    let mut in_code = false;
    while let Some(idx) = rest.find('`') {
        let (head, tail) = rest.split_at(idx);
        if !head.is_empty() {
            scan_segment_tokens(head, in_code, out);
        }
        in_code = !in_code;
        rest = &tail[1..];
    }
    if !rest.is_empty() {
        scan_segment_tokens(rest, in_code, out);
    }
}

fn scan_segment_tokens(
    segment: &str,
    in_code: bool,
    out: &mut BTreeMap<(ArtifactKind, String), ArtifactMention>,
) {
    for raw_tok in segment.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '{' | '}' | '|' | ';'
            )
    }) {
        let tok = trim_token_edges(raw_tok);
        if tok.len() < 3 {
            continue;
        }

        // 1. Explicit URLs / git remotes
        if is_url_or_git_remote(tok) {
            let clean = trim_url_trailing(tok);
            insert_mention(out, ArtifactKind::HostOrUrl, clean);
            if let Some(file_tail) = extract_filename_from_url(clean) {
                insert_mention(out, ArtifactKind::ScriptOrFile, file_tail);
            }
            continue;
        }

        // Strip trailing `:line` or `:line:col` before filename checks (e.g. `foo.yml:42`).
        let tok_no_line = strip_line_suffix(tok);

        // 2. Operational script / config / playbook / code files
        if is_script_or_file(tok_no_line) {
            let cleaned = tok_no_line.trim_start_matches("./");
            insert_mention(out, ArtifactKind::ScriptOrFile, cleaned);
            continue;
        }

        // 3. CLI flags inside inline code or fenced blocks
        if in_code && is_cli_flag(tok) {
            let flag = tok.split('=').next().unwrap_or(tok);
            insert_mention(out, ArtifactKind::CliFlag, flag);
            continue;
        }

        // 4. Multi-label host FQDNs
        if is_host_fqdn(tok_no_line) {
            insert_mention(out, ArtifactKind::HostOrUrl, tok_no_line);
            continue;
        }

        // 5. `schema.table` qualified identifiers inside code spans / blocks
        if in_code && is_schema_table(tok_no_line) {
            insert_mention(out, ArtifactKind::CommandOrTable, tok_no_line);
        }
    }
}

fn trim_token_edges(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, ',' | ';' | '!' | '?' | '*' | '`' | ':'))
        .trim_end_matches('.')
}

fn trim_url_trailing(s: &str) -> &str {
    s.trim_end_matches(['.', ',', ';', ')', ']', '>', '"', '\''])
}

fn strip_line_suffix(s: &str) -> &str {
    if let Some((head, tail)) = s.rsplit_once(':') {
        if !head.is_empty() && !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
            return head.rsplit_once(':').map_or(head, |(h2, t2)| {
                if !h2.is_empty() && !t2.is_empty() && t2.chars().all(|c| c.is_ascii_digit()) {
                    h2
                } else {
                    head
                }
            });
        }
    }
    s
}

fn insert_mention(
    out: &mut BTreeMap<(ArtifactKind, String), ArtifactMention>,
    kind: ArtifactKind,
    display: &str,
) {
    if display.is_empty() {
        return;
    }
    let canonical = display.to_ascii_lowercase();
    out.entry((kind, canonical.clone()))
        .or_insert_with(|| ArtifactMention {
            kind,
            canonical,
            display: display.to_string(),
        });
}

fn is_url_or_git_remote(tok: &str) -> bool {
    tok.starts_with("https://")
        || tok.starts_with("http://")
        || tok.starts_with("ssh://")
        || tok.starts_with("git@")
}

fn extract_filename_from_url(url: &str) -> Option<&str> {
    let without_query = url.split(['?', '#']).next()?;
    let last = without_query.rsplit('/').next()?;
    if is_script_or_file(last) {
        Some(last)
    } else {
        None
    }
}

fn is_script_or_file(tok: &str) -> bool {
    if tok.contains("://") || tok.contains('@') {
        return false;
    }
    let basename = tok.rsplit('/').next().unwrap_or(tok);
    let Some((stem, ext)) = basename.rsplit_once('.') else {
        return false;
    };
    if stem.len() < 2 || stem.starts_with('.') {
        return false;
    }
    if !stem
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return false;
    }
    if !tok
        .trim_start_matches("./")
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
    {
        return false;
    }
    let ext_lower = ext.to_ascii_lowercase();
    SCRIPT_AND_FILE_EXTS.contains(&ext_lower.as_str())
}

fn is_cli_flag(tok: &str) -> bool {
    let flag = tok.split('=').next().unwrap_or(tok);
    let Some(rest) = flag.strip_prefix("--") else {
        return false;
    };
    if rest.len() < 3 {
        return false;
    }
    let mut chars = rest.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn is_host_fqdn(tok: &str) -> bool {
    if tok.contains('/') || tok.contains('\\') || tok.contains('@') || tok.contains(':') {
        return false;
    }
    let parts: Vec<&str> = tok.split('.').collect();
    if parts.len() < 3 {
        return false;
    }
    let Some(tld) = parts.last() else {
        return false;
    };
    let tld_lower = tld.to_ascii_lowercase();
    if SCRIPT_AND_FILE_EXTS.contains(&tld_lower.as_str())
        || !HOST_TLDS.contains(&tld_lower.as_str())
    {
        return false;
    }
    parts.iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

fn is_schema_table(tok: &str) -> bool {
    if tok.contains('/') || tok.contains(':') {
        return false;
    }
    let mut parts = tok.split('.');
    let (Some(left), Some(right), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if left.len() < 2 || right.len() < 2 || left.len() > 32 || right.len() > 48 {
        return false;
    }
    let left_lower = left.to_ascii_lowercase();
    if matches!(
        left_lower.as_str(),
        "self" | "this" | "super" | "crate" | "std" | "core" | "alloc"
    ) {
        return false;
    }
    let ext_lower = right.to_ascii_lowercase();
    if SCRIPT_AND_FILE_EXTS.contains(&ext_lower.as_str()) || ext_lower == "md" {
        return false;
    }
    let valid_ident = |s: &str| {
        let mut ch = s.chars();
        matches!(ch.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
            && ch.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
    };
    valid_ident(left) && valid_ident(right)
}

fn extract_links_from_line(
    current_rel_path: &str,
    line: &str,
    seen: &mut HashSet<String>,
    out: &mut Vec<DocLink>,
) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_inline_code = false;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            in_inline_code = !in_inline_code;
            i += 1;
            continue;
        }
        if in_inline_code {
            i += 1;
            continue;
        }

        // Obsidian wikilink: `[[Target|Alias]]` or `[[Target]]`
        if i + 1 < bytes.len() && bytes[i] == b'[' && bytes[i + 1] == b'[' {
            if let Some(rel_end) = line[i + 2..].find("]]") {
                let inner = line[i + 2..i + 2 + rel_end].trim();
                if !inner.is_empty() {
                    let (target_part, alias) = match inner.split_once('|') {
                        Some((t, a)) => (t.trim(), Some(a.trim().to_string())),
                        None => (inner, None),
                    };
                    if let Some(resolved) = resolve_relative_doc_link(current_rel_path, target_part)
                    {
                        if seen.insert(format!("wiki:{resolved}")) {
                            out.push(DocLink {
                                raw_target: target_part.to_string(),
                                resolved_target: resolved,
                                label: alias,
                                is_wikilink: true,
                            });
                        }
                    }
                }
                i += rel_end + 4;
                continue;
            }
        }

        // Standard Markdown link: `[label](target)` (skip images `![...](...)`)
        if bytes[i] == b'[' && (i == 0 || bytes[i - 1] != b'!') {
            if let Some(close_bracket) = line[i + 1..].find(']') {
                let label_end = i + 1 + close_bracket;
                if label_end + 1 < bytes.len() && bytes[label_end + 1] == b'(' {
                    if let Some(close_paren) = line[label_end + 2..].find(')') {
                        let label = line[i + 1..label_end].trim();
                        let raw_paren = line[label_end + 2..label_end + 2 + close_paren].trim();
                        let target_token = raw_paren
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .trim_matches(['<', '>']);
                        if let Some(resolved) =
                            resolve_relative_doc_link(current_rel_path, target_token)
                        {
                            if seen.insert(format!("md:{resolved}")) {
                                out.push(DocLink {
                                    raw_target: target_token.to_string(),
                                    resolved_target: resolved,
                                    label: (!label.is_empty()).then(|| label.to_string()),
                                    is_wikilink: false,
                                });
                            }
                        }
                        i = label_end + 2 + close_paren + 1;
                        continue;
                    }
                }
            }
        }

        i += 1;
    }
}

/// Resolve a Markdown or wiki link target relative to `current_rel_path`,
/// ignoring external URLs and `#anchor`-only links.
#[must_use]
pub fn resolve_relative_doc_link(current_rel_path: &str, raw_target: &str) -> Option<String> {
    let trimmed = raw_target.trim().trim_matches(['<', '>']);
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
        || lower.starts_with("javascript:")
        || lower.starts_with("data:")
    {
        return None;
    }
    let without_fragment = trimmed.split(['#', '?']).next()?.trim();
    if without_fragment.is_empty() {
        return None;
    }

    let base_dir = Path::new(current_rel_path)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    let joined = if without_fragment.starts_with('/') {
        PathBuf::from(without_fragment.trim_start_matches('/'))
    } else {
        base_dir.join(without_fragment)
    };

    let mut stack: Vec<String> = Vec::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                stack.pop();
            }
            Component::Normal(s) => {
                let piece = s.to_string_lossy();
                if !piece.is_empty() {
                    stack.push(piece.into_owned());
                }
            }
        }
    }
    if stack.is_empty() {
        None
    } else {
        Some(stack.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_operational_artifacts_and_resolves_doc_links() {
        let md = r#"
See [Memory Tuning](../tuning/sga_pga.md#ziel) and [[AWR Overview|AWR]].
Run `exacc_adhoc_cmd.yml` via `db_mem_opt.bash --target-host db01.prod.internal --dry-run`.
Query `sys.awr_pdb_snapshot` and check https://gitlab.corp.local/dba/exacc/-/blob/main/scripts/db_mem_opt.bash.
```bash
# not a heading; inside fence
./run_check.sh --verify-only
```
"#;
        let sig = extract_markdown_signals_for_doc("ops/runbooks/mem.md", md);
        let names: Vec<&str> = sig.artifacts.iter().map(|a| a.canonical.as_str()).collect();
        assert!(names.contains(&"exacc_adhoc_cmd.yml"));
        assert!(names.contains(&"db_mem_opt.bash"));
        assert!(names.contains(&"run_check.sh"));
        assert!(names.contains(&"--target-host"));
        assert!(names.contains(&"--dry-run"));
        assert!(names.contains(&"--verify-only"));
        assert!(names.contains(&"db01.prod.internal"));
        assert!(names.contains(&"sys.awr_pdb_snapshot"));

        assert_eq!(sig.doc_links.len(), 2);
        assert_eq!(sig.doc_links[0].resolved_target, "ops/tuning/sga_pga.md");
        assert!(sig.doc_links[1].is_wikilink);
        assert_eq!(
            sig.doc_links[1].resolved_target,
            "ops/runbooks/AWR Overview"
        );

        let top = top_breadcrumb_artifacts(&sig.artifacts, 3);
        assert_eq!(top.len(), 3);
        assert!(top.iter().all(|s| !s.starts_with("--")));
    }
}
