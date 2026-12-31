//! Once primary packing has finished, a gateway with source access can
//! use remaining space for originals. Never evict prior evidence to do so.

use super::{MAX_RANKED_POOL, MemoryEngine, can_expand_originals, projection::Window};
use crate::memory::evidence::{MEMORY_FOOTER, MEMORY_READING_GUIDANCE, estimate_evidence_tokens};
use crate::memory::timeline::{conversation_numbers, source_key, whole_records};
use crate::memory::user_turns::{
    MAX_SUPPLEMENT_BYTES, excerpt_view, format_excerpt_line, format_group_stamp,
};
use memstation_domain::{DomainResult, MemoryDocument, MemoryType, SearchInput, metadata_bool};
use memstation_store::WorkspaceRead;
use std::collections::{HashMap, HashSet};

const HEADING: &str = "\n\nRelated source excerpts (intervening turns omitted)\n";

// A group stamp needs at least four words, plus one for the line position.
// Ignore optional timestamps and speaker labels when ruling out a fit.
fn minimum_prefix_words() -> usize {
    HEADING.split_whitespace().count() + 4 + 1
}

fn allowance(prompt: &str, budget: usize) -> usize {
    if !prompt.ends_with(MEMORY_FOOTER) {
        return 0;
    }
    let used = estimate_evidence_tokens(prompt);
    let available = budget
        .saturating_sub(used)
        .min(used / 5)
        .min(MAX_SUPPLEMENT_BYTES / 4)
        .min((budget.min(64_000) * 4).saturating_sub(prompt.len()) / 4);
    // Even a missing date needs "[C1 session date unavailable]". A valid
    // excerpt has a position, role and at least one word of source text.
    // Use the same word limit as the renderer before reading any segments.
    let minimum_words = minimum_prefix_words() + 2;
    if available / 2 < minimum_words {
        return 0;
    }
    available
}

fn visible_messages(selected: &[MemoryDocument]) -> HashSet<&str> {
    selected
        .iter()
        .filter(|d| d.memory_type == MemoryType::Segment)
        .flat_map(|d| d.source_refs.iter().map(|r| r.message_id.as_str()))
        .collect()
}

fn source_ids<'a>(
    input: &SearchInput,
    selected: &'a [MemoryDocument],
) -> DomainResult<Vec<&'a str>> {
    if !can_expand_originals(input)
        || !input.memory_types.is_empty()
        || input.query.trim().is_empty()
        || !selected.iter().any(|d| {
            !matches!(d.memory_type, MemoryType::KeyMemory | MemoryType::Segment)
                && !d.source_refs.is_empty()
        })
    {
        return Ok(Vec::new());
    }
    let scope = WorkspaceRead::from_search(input)?;
    let shown = visible_messages(selected);
    let mut ids = Vec::new();
    for doc in selected {
        if matches!(doc.memory_type, MemoryType::KeyMemory | MemoryType::Segment)
            || !scope.allows(doc)
            || !matches!(doc.status.as_str(), "active" | "current")
            || metadata_bool(&doc.metadata, "is_superseded")
            || doc.conversation_id.is_empty()
            || source_key(doc).revision.is_none_or(|n| n <= 0)
            || !doc.source_refs.iter().any(|r| {
                r.workspace_id == input.workspace_id
                    && !r.message_id.is_empty()
                    && r.revision > 0
                    && r.part_index >= 0
                    && r.span.is_none()
                    && !shown.contains(r.message_id.as_str())
            })
        {
            continue;
        }
        let id = doc.conversation_id.as_str();
        if !ids.contains(&id)
            && !selected.iter().any(|d| {
                d.conversation_id == id
                    && (source_key(d) != source_key(doc)
                        || (d.memory_type == MemoryType::Segment && d.source_refs.is_empty()))
            })
        {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// The ranked pool can rule out a read, never authorize an excerpt. Any
/// unknown part leaves the entire batch intact, including its term counts.
pub(super) fn none_fit(
    ids: &[&str],
    selected: &[MemoryDocument],
    candidates: &[MemoryDocument],
    extra: usize,
) -> bool {
    let shown = visible_messages(selected);
    let max_words = (extra / 2).saturating_sub(minimum_prefix_words());
    let max_bytes = (extra * 4).saturating_sub(HEADING.len());
    ids.iter().all(|&id| {
        let mut anchors = selected
            .iter()
            .filter(|d| {
                d.conversation_id == id
                    && !matches!(d.memory_type, MemoryType::Segment | MemoryType::KeyMemory)
            })
            .peekable();
        let Some(anchor) = anchors.peek() else {
            return false;
        };
        let raw = candidates
            .iter()
            .filter(|d| d.memory_type == MemoryType::Segment);
        let Some(window) = Window::from_segments(source_key(anchor), raw) else {
            return false;
        };
        let mut pending = HashSet::new();
        for doc in anchors {
            for r in &doc.source_refs {
                if r.workspace_id != doc.workspace_id || r.span.is_some() {
                    return false;
                }
                if !shown.contains(r.message_id.as_str()) {
                    pending.insert((r.message_id.as_str(), r.revision, r.part_index));
                }
            }
        }
        for turn in &window.turns {
            if turn.text.len() > max_bytes || turn.text.split_whitespace().nth(max_words).is_some()
            {
                for part in &turn.refs {
                    pending.remove(&(part.message_id.as_str(), part.revision, part.part_index));
                }
            }
        }
        pending.is_empty()
    })
}

impl MemoryEngine {
    pub(in crate::memory) async fn extend_linked_injection(
        &self,
        input: &SearchInput,
        selected: &mut Vec<MemoryDocument>,
        prompt: &mut String,
        budget: usize,
        candidates: &[MemoryDocument],
    ) -> DomainResult<()> {
        let ids = source_ids(input, selected)?;
        if ids.is_empty() {
            return Ok(());
        }
        let extra = allowance(prompt, budget);
        if extra == 0 || none_fit(&ids, selected, candidates, extra) {
            return Ok(());
        }
        if let Some(segments) = self
            .repo
            .load_source_segments(WorkspaceRead::from_search(input)?, &ids, MAX_RANKED_POOL)
            .await?
        {
            Self::append_linked_segments(input, selected, prompt, budget, &segments)?;
        }
        Ok(())
    }

    pub(in crate::memory) fn append_linked_segments(
        input: &SearchInput,
        selected: &mut Vec<MemoryDocument>,
        prompt: &mut String,
        budget: usize,
        segments: &[MemoryDocument],
    ) -> DomainResult<()> {
        let extra = allowance(prompt, budget);
        if extra == 0 || segments.len() > MAX_RANKED_POOL {
            return Ok(());
        }
        let mut windows = HashMap::new();
        let mut originals = HashMap::new();
        for id in source_ids(input, selected)? {
            let Some(anchor) = selected.iter().find(|d| d.conversation_id == id) else {
                continue;
            };
            if let Some(window) = Window::from_segments(source_key(anchor), segments) {
                windows.insert(id.to_owned(), window.turns);
                originals.insert(id, window.documents);
            }
        }
        if windows.is_empty() {
            return Ok(());
        }
        let anchors = selected
            .iter()
            .filter(|doc| windows.contains_key(&doc.conversation_id));
        let ranked = Self::matching_statements(input, anchors, &windows)?;
        let numbers = conversation_numbers(whole_records(selected));
        let mut text = HEADING.to_owned();
        let mut words = HEADING.split_whitespace().count();
        let mut parts = Vec::<(&MemoryDocument, Vec<(i32, &str)>)>::new();
        let mut previous = None;
        'statements: for (source, turns) in ranked {
            let docs = &originals[source.conversation];
            // Every linked group must reuse its whole derived anchor's alias.
            let Some(&number) = numbers.get(&source) else {
                continue;
            };
            let mut block = String::new();
            for turn in &turns {
                // Both arrays derive from the same complete, ordered window.
                let doc = docs[turn.sequence_num as usize - 1];
                if selected
                    .iter()
                    .any(|d| d.node_id == doc.node_id || d.id == doc.id)
                    || text.len() + block.len() + turn.text.len() > extra * 4
                {
                    continue 'statements;
                }
                if block.is_empty() && previous != Some(source) {
                    block.push_str(&format_group_stamp(doc, number));
                }
                block.push_str(&format_excerpt_line(
                    doc,
                    turn.sequence_num,
                    &turn.text,
                    number,
                ));
            }
            let next = words + block.split_whitespace().count();
            if next > extra / 2 || block.len() + text.len() > extra * 4 {
                continue;
            }
            text.push_str(&block);
            words = next;
            previous = Some(source);
            for turn in turns {
                let sequence = turn.sequence_num;
                let doc = docs[sequence as usize - 1];
                if let Some((_, quotes)) = parts.iter_mut().find(|(d, _)| d.node_id == doc.node_id)
                {
                    quotes.push((sequence, &turn.text));
                } else {
                    parts.push((doc, vec![(sequence, &turn.text)]));
                }
            }
        }
        if !parts.is_empty() {
            let body = prompt.strip_suffix(MEMORY_FOOTER).unwrap();
            let offset = body
                .strip_suffix(MEMORY_READING_GUIDANCE)
                .and_then(|p| p.strip_suffix('\n'))
                .unwrap_or(body)
                .len();
            prompt.insert_str(offset, &text);
            selected.extend(parts.into_iter().map(|(doc, mut quotes)| {
                quotes.sort_unstable_by_key(|(pos, _)| *pos);
                excerpt_view(doc, quotes)
            }));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_read_sources_when_the_shortest_possible_line_could_fit() {
        let cases: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../../../tests/eval/testdata/context_admission.json"
        ))
        .unwrap();
        let case = &cases["linked_minimum"];
        let doc = MemoryDocument {
            created_at: chrono::DateTime::UNIX_EPOCH,
            ..Default::default()
        };
        let rendered = |text| {
            format!(
                "{HEADING}{}{}",
                format_group_stamp(&doc, 1),
                format_excerpt_line(&doc, 1, text, 1)
            )
        };
        let cost = estimate_evidence_tokens(&rendered(case["quote"].as_str().unwrap()));
        assert_eq!(cost, case["remaining_tokens"].as_u64().unwrap() as usize);
        for line in case["other_examples"].as_array().unwrap() {
            assert!(estimate_evidence_tokens(&rendered(line.as_str().unwrap())) >= cost);
        }
        let prompt = format!("{}{MEMORY_FOOTER}", "record ".repeat(160));
        let used = estimate_evidence_tokens(&prompt);
        assert_eq!(allowance(&prompt, used + cost - 1), 0);
        assert_eq!(allowance(&prompt, used + cost), cost);
    }
}
