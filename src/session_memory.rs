//! Priority-decayed compaction memory and post-compaction recall.
//!
//! Produces a deterministic, byte-bounded `<codekb_session_state>` block
//! strictly within [`STATE_BUDGET_BYTES`] without cutting any line mid-way.
//! Oversized items collapse into `#<seq> (<bytes> B) <prefix>resume_session(seq: <seq>)`
//! pointers so full contents remain recoverable on demand.

use std::collections::{HashMap, HashSet};

use crate::ctx_chunk::{cap_utf8_bytes, rank_texts_bm25};
use crate::ctx_store::{ContextStore, JournalEvent, SourceRecord};

/// Hard byte ceiling for `<codekb_session_state>` blocks.
pub const STATE_BUDGET_BYTES: usize = 2_048;

/// Items whose rendered line exceeds this size become `resume_session` pointers.
pub const POINTER_MIN_BYTES: usize = 512;

/// Hard byte ceiling for post-compaction turn-boundary recall hints.
pub const RECALL_BUDGET_BYTES: usize = 1_024;

const SECTION_DECAY: f64 = 0.7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Section {
    OpenErrors,
    ChangedFiles,
    Decisions,
    EarlierRequests,
    IndexedSources,
}

impl Section {
    fn base_weight(self) -> f64 {
        match self {
            Self::OpenErrors => 900.0,
            Self::Decisions => 700.0,
            Self::EarlierRequests => 500.0,
            Self::ChangedFiles => 400.0,
            Self::IndexedSources => 200.0,
        }
    }
}

#[derive(Debug, Clone)]
struct Candidate {
    seq: u64,
    section: Section,
    text: String,
    raw_bytes: usize,
    turn: u64,
    query_hint: Option<String>,
}

fn decay_factor(age_turns: u64) -> f64 {
    let clamped = age_turns.min(127) as f64;
    0.25 + 0.75 * 2.0_f64.powf(-clamped / 4.0)
}

fn render_candidate_line(c: &Candidate, tool_prefix: &str) -> String {
    if c.text.len() > POINTER_MIN_BYTES {
        format!(
            "#{} ({} B) {}resume_session(seq: {})",
            c.seq, c.raw_bytes, tool_prefix, c.seq
        )
    } else {
        c.text.clone()
    }
}

fn more_line(queries: &[String], tool_prefix: &str) -> String {
    let q_json = serde_json::to_string(queries).unwrap_or_else(|_| "[]".to_string());
    format!("more: {tool_prefix}search_context(queries:{q_json}, scope:\"session\")")
}

/// Render a deterministic `<codekb_session_state>` block for `session_id`
/// strictly `<= STATE_BUDGET_BYTES`.
pub fn render_session_state(
    session_id: &str,
    events: &[JournalEvent],
    sources: &[SourceRecord],
    current_turn: u64,
    tool_prefix: &str,
) -> String {
    let session_events: Vec<&JournalEvent> = events
        .iter()
        .filter(|e| e.session_id == session_id)
        .collect();
    let upto_seq = session_events.iter().map(|e| e.seq).max().unwrap_or(0);

    let open_tag = format!("<codekb_session_state session=\"{session_id}\" upto=\"{upto_seq}\">");
    let close_tag = "</codekb_session_state>";
    let empty_more = more_line(&[], tool_prefix);
    let wrapper_cost = open_tag.len() + 1 + empty_more.len() + 1 + close_tag.len();
    let budget = STATE_BUDGET_BYTES.saturating_sub(wrapper_cost);

    // Track keys that later succeeded so resolved tool errors drop out.
    let mut last_ok_seq: HashMap<String, u64> = HashMap::new();
    for ev in &session_events {
        if ev.ok {
            if let Some(ref key) = ev.key {
                if !key.is_empty() {
                    let entry = last_ok_seq.entry(key.clone()).or_insert(0);
                    *entry = (*entry).max(ev.seq);
                }
            }
        }
    }

    // Find newest prompt (pinned first).
    let last_prompt = session_events
        .iter()
        .rev()
        .find(|e| e.kind == "prompt" && !e.body.trim().is_empty())
        .copied();

    // Deduplicate edits by path (latest wins).
    let mut latest_edit_by_path: HashMap<String, &JournalEvent> = HashMap::new();
    for ev in &session_events {
        if ev.kind == "edit" {
            if let Some(ref p) = ev.path {
                if !p.is_empty() {
                    latest_edit_by_path.insert(p.clone(), ev);
                }
            }
        }
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    for ev in &session_events {
        match ev.kind.as_str() {
            "toolerr" => {
                if let Some(ref key) = ev.key {
                    if last_ok_seq.get(key).is_some_and(|&ok_seq| ok_seq > ev.seq) {
                        continue;
                    }
                }
                let first_line = ev.body.lines().next().unwrap_or("error").trim();
                let tool = ev.tool.as_deref().unwrap_or("tool");
                let text = format!(
                    "err #{}: {tool} — {}",
                    ev.seq,
                    cap_utf8_bytes(first_line, 180)
                );
                candidates.push(Candidate {
                    seq: ev.seq,
                    section: Section::OpenErrors,
                    raw_bytes: ev.body.len().max(ev.bytes),
                    text,
                    turn: ev.turn,
                    query_hint: Some(tool.to_string()),
                });
            }
            "decision" => {
                let first_line = ev.body.lines().next().unwrap_or("decision").trim();
                candidates.push(Candidate {
                    seq: ev.seq,
                    section: Section::Decisions,
                    raw_bytes: ev.body.len().max(ev.bytes),
                    text: format!("decision #{}: {}", ev.seq, cap_utf8_bytes(first_line, 180)),
                    turn: ev.turn,
                    query_hint: ev.key.clone(),
                });
            }
            "prompt" => {
                if last_prompt.is_some_and(|lp| lp.seq == ev.seq) {
                    continue;
                }
                let first_line = ev.body.lines().next().unwrap_or("").trim();
                if first_line.is_empty() {
                    continue;
                }
                candidates.push(Candidate {
                    seq: ev.seq,
                    section: Section::EarlierRequests,
                    raw_bytes: ev.body.len().max(ev.bytes),
                    text: format!("ask #{}: {}", ev.seq, cap_utf8_bytes(first_line, 160)),
                    turn: ev.turn,
                    query_hint: None,
                });
            }
            "index" => {
                let label = ev
                    .path
                    .as_deref()
                    .or(ev.tool.as_deref())
                    .unwrap_or("source");
                candidates.push(Candidate {
                    seq: ev.seq,
                    section: Section::IndexedSources,
                    raw_bytes: ev.bytes,
                    text: format!("indexed #{}: {}", ev.seq, cap_utf8_bytes(label, 120)),
                    turn: ev.turn,
                    query_hint: Some(label.to_string()),
                });
            }
            _ => {}
        }
    }

    for ev in latest_edit_by_path.values() {
        let path = ev.path.as_deref().unwrap_or("file");
        candidates.push(Candidate {
            seq: ev.seq,
            section: Section::ChangedFiles,
            raw_bytes: ev.bytes,
            text: format!("edited: {path}"),
            turn: ev.turn,
            query_hint: Some(path.to_string()),
        });
    }

    let mut used = 0usize;
    let mut lines: Vec<String> = vec![open_tag];

    // Pin newest user prompt first.
    if let Some(lp) = last_prompt {
        let first_line = lp.body.lines().next().unwrap_or("").trim();
        let pinned_text = format!("now: {}", cap_utf8_bytes(first_line, 240));
        let pinned_cand = Candidate {
            seq: lp.seq,
            section: Section::EarlierRequests,
            raw_bytes: lp.body.len().max(lp.bytes),
            text: pinned_text,
            turn: lp.turn,
            query_hint: None,
        };
        let rendered = render_candidate_line(&pinned_cand, tool_prefix);
        let cost = rendered.len() + 1;
        if cost <= budget {
            lines.push(rendered);
            used += cost;
        }
    }

    // Budgeted lazy greedy selection by priority * decay * section_decay^k / bytes.
    let mut remaining = candidates;
    let mut section_counts: HashMap<Section, i32> = HashMap::new();
    let mut taken: Vec<Candidate> = Vec::new();
    let mut skipped: Vec<Candidate> = Vec::new();

    while !remaining.is_empty() {
        let mut best_idx = 0usize;
        let mut best_ratio = f64::NEG_INFINITY;
        for (i, c) in remaining.iter().enumerate() {
            let age = current_turn.saturating_sub(c.turn);
            let k = section_counts.get(&c.section).copied().unwrap_or(0);
            let score = c.section.base_weight() * decay_factor(age) * SECTION_DECAY.powi(k);
            let rendered_len = render_candidate_line(c, tool_prefix).len().max(1);
            let ratio = score / rendered_len as f64;
            if ratio > best_ratio
                || ((ratio - best_ratio).abs() < f64::EPSILON && c.seq > remaining[best_idx].seq)
            {
                best_idx = i;
                best_ratio = ratio;
            }
        }
        let chosen = remaining.swap_remove(best_idx);
        let line = render_candidate_line(&chosen, tool_prefix);
        let cost = line.len() + 1;
        if used + cost <= budget {
            used += cost;
            *section_counts.entry(chosen.section).or_insert(0) += 1;
            taken.push(chosen);
        } else {
            skipped.push(chosen);
        }
    }

    // Emit sections in fixed semantic order, ascending seq inside each section.
    for section in [
        Section::OpenErrors,
        Section::ChangedFiles,
        Section::Decisions,
        Section::EarlierRequests,
        Section::IndexedSources,
    ] {
        let mut sec_items: Vec<&Candidate> =
            taken.iter().filter(|c| c.section == section).collect();
        sec_items.sort_by_key(|c| c.seq);
        for item in sec_items {
            lines.push(render_candidate_line(item, tool_prefix));
        }
    }

    // Append active session source handles while budget permits.
    for src in sources
        .iter()
        .filter(|s| !s.superseded && s.session_id == session_id)
    {
        let label = cap_utf8_bytes(&src.label, 48);
        let line = format!("source {}: {} ({} B)", src.handle, label, src.bytes_total);
        if used + line.len() + 1 > budget {
            continue;
        }
        used += line.len() + 1;
        lines.push(line);
    }

    // Collect deduplicated query hints for skipped items while budget permits.
    skipped.sort_by_key(|c| c.seq);
    let mut queries: Vec<String> = Vec::new();
    let mut seen_q: HashSet<String> = HashSet::new();
    for item in skipped {
        if let Some(q) = item.query_hint {
            if seen_q.insert(q.clone()) {
                let candidate_more = {
                    let mut next = queries.clone();
                    next.push(q.clone());
                    more_line(&next, tool_prefix)
                };
                if candidate_more.len().saturating_sub(empty_more.len())
                    > budget.saturating_sub(used)
                {
                    break;
                }
                queries.push(q);
            }
        }
    }

    lines.push(more_line(&queries, tool_prefix));
    lines.push(close_tag.to_string());
    let result = lines.join("\n");
    if result.len() > STATE_BUDGET_BYTES {
        cap_utf8_bytes(&result, STATE_BUDGET_BYTES)
    } else {
        result
    }
}

/// After compaction, rank pre-compaction journal events and stored source chunks
/// against the user's new `prompt`, returning a compact `<codekb_recall>` hint
/// within [`RECALL_BUDGET_BYTES`]. Items are emitted at most once per session.
pub fn recall_for_prompt(
    store: &ContextStore,
    session_id: &str,
    worktree: &str,
    prompt: &str,
    tool_prefix: &str,
) -> Option<String> {
    if prompt.trim().is_empty() {
        return None;
    }
    let boundary = store.get_compacted(session_id)?;
    let (seen_seqs, seen_sources) = store.get_recall_seen(session_id);

    let events = store.read_all_events().ok()?;
    let event_cands: Vec<&JournalEvent> = events
        .iter()
        .filter(|e| {
            e.worktree == worktree
                && e.seq <= boundary.seq
                && !seen_seqs.contains(&e.seq)
                && matches!(e.kind.as_str(), "toolerr" | "decision" | "edit" | "prompt")
                && !e.body.trim().is_empty()
        })
        .collect();

    let sources = store.read_all_sources().ok()?;
    let source_cands: Vec<&SourceRecord> = sources
        .iter()
        .filter(|s| {
            !s.superseded
                && s.worktree == worktree
                && s.id <= boundary.source_id
                && !seen_sources.contains(&s.id)
        })
        .collect();

    let mut texts: Vec<String> = Vec::with_capacity(event_cands.len() + source_cands.len());
    for e in &event_cands {
        texts.push(format!(
            "{} {} {}",
            e.kind,
            e.path.as_deref().unwrap_or(""),
            cap_utf8_bytes(&e.body, 320)
        ));
    }
    for s in &source_cands {
        texts.push(format!("{} {}", s.handle, s.label));
    }

    if texts.is_empty() {
        return None;
    }

    let scores = rank_texts_bm25(&texts, prompt, true);
    let mut ranked: Vec<(usize, f64)> = scores
        .into_iter()
        .enumerate()
        .filter(|&(_, s)| s >= 0.5)
        .collect();
    if ranked.is_empty() {
        return None;
    }
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));

    let open = "<codekb_recall>";
    let close = "</codekb_recall>";
    let mut lines = vec![open.to_string()];
    let mut used = open.len() + 1 + close.len();
    let mut picked_seqs = Vec::new();
    let mut picked_srcs = Vec::new();

    for (idx, _score) in ranked.into_iter().take(6) {
        let line = if idx < event_cands.len() {
            let e = event_cands[idx];
            let first = e.body.lines().next().unwrap_or("").trim();
            picked_seqs.push(e.seq);
            format!(
                "- event #{} ({}): {} [{tool_prefix}resume_session(seq:{})]",
                e.seq,
                e.kind,
                cap_utf8_bytes(first, 140),
                e.seq
            )
        } else {
            let s = source_cands[idx - event_cands.len()];
            picked_srcs.push(s.id);
            format!(
                "- source {} ({}): {} B [{tool_prefix}search_context(source:\"{}\")]",
                s.handle,
                cap_utf8_bytes(&s.label, 80),
                s.bytes_total,
                s.handle
            )
        };
        if used + line.len() + 1 > RECALL_BUDGET_BYTES {
            break;
        }
        used += line.len() + 1;
        lines.push(line);
    }

    if lines.len() == 1 {
        return None;
    }
    lines.push(close.to_string());
    store.add_recall_seen(session_id, &picked_seqs, &picked_srcs);
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_event(
        seq: u64,
        kind: &str,
        ok: bool,
        key: Option<&str>,
        path: Option<&str>,
        body: &str,
        turn: u64,
    ) -> JournalEvent {
        JournalEvent {
            seq,
            session_id: "s-test".to_string(),
            worktree: "/tmp/wt".to_string(),
            agent: "claude-code".to_string(),
            subagent: None,
            kind: kind.to_string(),
            tool: Some("Bash".to_string()),
            key: key.map(str::to_string),
            path: path.map(str::to_string),
            ok,
            exit_code: Some(if ok { 0 } else { 1 }),
            bytes: body.len(),
            body: body.to_string(),
            turn,
            sandbox_bytes: body.len(),
            returned_bytes: body.len(),
            created_at_ms: seq * 1000,
        }
    }

    #[test]
    fn render_state_filters_resolved_errors_and_respects_budget() {
        let mut events = vec![
            mk_event(1, "prompt", true, None, None, "fix build errors", 1),
            mk_event(
                2,
                "toolerr",
                false,
                Some("cmd:test"),
                None,
                "old error resolved later",
                1,
            ),
            mk_event(3, "cmd", true, Some("cmd:test"), None, "ok", 2),
            mk_event(
                4,
                "toolerr",
                false,
                Some("cmd:lint"),
                None,
                "clippy error still open",
                3,
            ),
            mk_event(5, "edit", true, None, Some("src/lib.rs"), "updated", 3),
            mk_event(6, "prompt", true, None, None, "verify release build", 4),
        ];
        for i in 7..45 {
            events.push(mk_event(
                i,
                "prompt",
                true,
                None,
                None,
                &format!("turn {i} investigation notes with plenty of text to test budget cap"),
                i,
            ));
        }
        let block = render_session_state("s-test", &events, &[], 45, "");
        assert!(block.len() <= STATE_BUDGET_BYTES, "len={}", block.len());
        assert!(block.starts_with("<codekb_session_state session=\"s-test\""));
        assert!(block.ends_with("</codekb_session_state>"));
        assert!(block.contains("clippy error still open"));
        assert!(!block.contains("old error resolved later"));
        assert!(block.contains("edited: src/lib.rs"));
    }
}
