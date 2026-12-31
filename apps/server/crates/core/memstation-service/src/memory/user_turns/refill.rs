use super::*;
use crate::memory::timeline::whole_records;

/// The first pass protects space for linked originals. Spend any remaining
/// room on direct matches without reopening an already admitted selection.
pub(in crate::memory) fn refill_user_turns(
    input: &SearchInput,
    candidates: &[MemoryDocument],
    selected: &mut Vec<MemoryDocument>,
    prompt: &mut String,
    opts: &EvidenceOptions,
    has_linked: bool,
) {
    if selected.is_empty()
        || !crate::memory::engine::can_expand_originals(input)
        || input.query.trim().is_empty()
        || input.generation_id.trim().is_empty()
        || input.user_id.trim().is_empty()
        || input.workspace_id.trim().is_empty()
        || !candidates
            .iter()
            .any(|d| d.memory_type == MemoryType::Segment && !d.source_refs.is_empty())
    {
        return;
    }
    let Some(body) = prompt.strip_suffix(MEMORY_FOOTER) else {
        return;
    };
    let offset = body
        .strip_suffix(MEMORY_READING_GUIDANCE)
        .and_then(|p| p.strip_suffix('\n'))
        .unwrap_or(body)
        .len();

    // Linked blocks may include replies. Never put user-only quotes
    // under that heading, even if an earlier user section was present.
    let whole = whole_records(selected);
    let heading = if has_linked || whole.len() == selected.len() {
        HEADER
    } else {
        ""
    };
    let mut space = Space::remaining(prompt, opts);
    space.bytes = space.bytes.saturating_sub(heading.len());
    space.words = space.words.saturating_sub(word_count(heading));
    if !space.can_fit_line("user: x".len(), true) {
        return;
    }

    let mut turns = collect_turns(input, candidates, whole, space.bytes, |doc| {
        matches!(doc.status.as_str(), "active" | "current")
            && source_key(doc).revision.is_some_and(|n| n > 0)
            && !doc.id.is_empty()
            && !doc.node_id.is_empty()
            && !doc.source_refs.is_empty()
            && !selected
                .iter()
                .any(|s| s.id == doc.id || s.node_id == doc.node_id)
            && doc.source_refs.iter().all(|r| r.span.is_none())
    });
    if turns.is_empty() {
        return;
    }
    retain_new_matches(&mut turns, selected, &input.query);
    let (extra, views) = render_turns(candidates, select_turns(&turns, space, 0), heading);
    if !views.is_empty() {
        prompt.insert_str(offset, &extra);
        selected.extend(views);
    }
}

/// Match the verified sequence to its message, including multipart sources.
/// A shared boundary can cover one turn without covering the rest of a segment.
fn retain_new_matches(turns: &mut Vec<Turn<'_>>, selected: &[MemoryDocument], query: &str) {
    let mut versions = HashMap::new();
    let mut messages = HashMap::new();
    let mut occupied = HashSet::new();
    for doc in selected {
        if doc.memory_type == MemoryType::Segment {
            // An overlapping node may give a different ID for a position
            // already quoted by the first pass or a linked statement.
            if let Some(sequences) = doc
                .metadata
                .get("excerpt_sequences")
                .and_then(Value::as_array)
            {
                let key = source_key(doc);
                occupied.extend(sequences.iter().filter_map(Value::as_i64).map(|n| (key, n)));
            }
            messages.extend(
                doc.source_refs
                    .iter()
                    .map(|r| (r.message_id.as_str(), None)),
            );
        }
    }
    for doc in selected.iter().chain(turns.iter().map(|t| t.doc)) {
        let key = source_key(doc);
        let version = versions.entry(key.conversation).or_insert(Some(key));
        if *version != Some(key) {
            *version = None;
        }
    }

    // collect_turns has already checked the ordered links, ranges and spans,
    // and collapsed repeated positions in overlapping segments.
    for group in turns.chunk_by(|a, b| a.rank == b.rank) {
        let doc = group[0].doc;
        let Some(start) = doc.metadata.get("start_sequence").and_then(Value::as_i64) else {
            continue;
        };
        let refs: Vec<_> = doc
            .source_refs
            .iter()
            .filter(|r| r.part_index == 0)
            .collect();
        for t in group {
            if let Ok(offset) = usize::try_from(i64::from(t.sequence) - start)
                && let Some(r) = refs.get(offset)
            {
                messages
                    .entry(r.message_id.as_str())
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some((t.rank, t.sequence)));
            }
        }
    }
    let unique: HashSet<_> = messages.into_values().flatten().collect();
    let terms = extract_query_terms(query).into_iter().collect();
    let matcher = LiteralMatcher::new(&terms);
    turns.retain(|t| {
        versions[t.doc.conversation_id.as_str()].is_some()
            && unique.contains(&(t.rank, t.sequence))
            && !occupied.contains(&(source_key(t.doc), i64::from(t.sequence)))
            && !matcher.matches(&t.quote["user: ".len()..]).is_empty()
    });
}
