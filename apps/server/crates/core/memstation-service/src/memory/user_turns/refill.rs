use super::*;
use crate::memory::timeline::whole_records;

pub(super) mod completion;

/// The first pass protects space for linked originals. Spend any remaining
/// room on direct matches without displacing a previously admitted turn.
pub(in crate::memory) fn refill_user_turns<'a>(
    input: &SearchInput,
    candidates: &'a [MemoryDocument],
    selected: &mut Vec<MemoryDocument>,
    prompt: &mut String,
    opts: &EvidenceOptions,
    linked_count: usize,
) -> SessionLabels<'a> {
    let mut labels = SessionLabels::default();
    let Some(start) = selected.len().checked_sub(linked_count) else {
        return labels;
    };
    let linked = start..selected.len();
    let Some(offset) = insertion_offset(input, candidates, selected, prompt, &linked) else {
        return labels;
    };

    // Linked blocks may include replies. Never put user-only quotes
    // under that heading, even if an earlier user section was present.
    let whole = whole_records(selected);
    let heading = if linked_count > 0 || whole.len() == selected.len() {
        HEADER
    } else {
        ""
    };
    let available = Space::remaining(prompt, opts);
    let space = available.after(heading);
    if !space.can_fit_line("user: x".len(), true) {
        return labels;
    }

    let mut turns = collect_turns(candidates, whole, space.bytes, |_, doc| {
        if eligible_source(doc)
            && !selected
                .iter()
                .any(|s| s.id == doc.id || s.node_id == doc.node_id)
        {
            quotable_spans(input, doc)
        } else {
            Vec::new()
        }
    });
    if !turns.is_empty() {
        retain_new_matches(&mut turns, selected, &input.query);
    }
    let mut groups = select_turns(&turns, space, 0);
    for group in &mut groups {
        share_excerpt_clock(group);
    }
    labels.record(&groups, offset + heading.len());
    let (mut extra, views) = render_turns(candidates, groups, heading);
    selected.extend(views);

    // Protect every selected line. Only the actual remainder can be spent
    // on unseen positions, even when there were no new nodes to add.
    let (remaining, label) = if extra.is_empty() {
        (space, heading)
    } else {
        (available.after(&extra), "")
    };
    if remaining.can_fit_line("user: x".len(), true) {
        extra.push_str(&completion::extend(
            input,
            candidates,
            selected,
            linked,
            remaining,
            label,
            (&mut labels, offset + extra.len()),
        ));
    }
    if !extra.is_empty() {
        prompt.insert_str(offset, &extra);
    }
    labels
}

pub(super) fn insertion_offset(
    input: &SearchInput,
    candidates: &[MemoryDocument],
    selected: &[MemoryDocument],
    prompt: &str,
    linked: &std::ops::Range<usize>,
) -> Option<usize> {
    if selected.is_empty()
        || linked.end > selected.len()
        || linked.start > linked.end
        || !crate::memory::engine::can_expand_originals(input)
        || input.query.trim().is_empty()
        || input.generation_id.trim().is_empty()
        || input.user_id.trim().is_empty()
        || input.workspace_id.trim().is_empty()
        || !candidates
            .iter()
            .any(|d| d.memory_type == MemoryType::Segment && !d.source_refs.is_empty())
    {
        return None;
    }
    let body = prompt.strip_suffix(MEMORY_FOOTER)?;
    Some(
        body.strip_suffix(MEMORY_READING_GUIDANCE)
            .and_then(|p| p.strip_suffix('\n'))
            .unwrap_or(body)
            .len(),
    )
}

/// An initial excerpt may now have room for another original statement.
/// Keep the linked range from before the first refill appended any views.
pub(in crate::memory) fn complete_after_compaction<'a>(
    input: &SearchInput,
    candidates: &'a [MemoryDocument],
    selected: &mut [MemoryDocument],
    prompt: &mut String,
    opts: &EvidenceOptions,
    linked: std::ops::Range<usize>,
    appended: bool,
) -> SessionLabels<'a> {
    let mut labels = SessionLabels::default();
    let Some(offset) = insertion_offset(input, candidates, selected, prompt, &linked) else {
        return labels;
    };
    let heading = if !linked.is_empty() && !appended {
        HEADER
    } else {
        ""
    };
    let space = Space::remaining(prompt, opts).after(heading);
    if !space.can_fit_line("user: x".len(), true) {
        return labels;
    }
    let extra = completion::extend(
        input,
        candidates,
        selected,
        linked,
        space,
        heading,
        (&mut labels, offset),
    );
    if !extra.is_empty() {
        prompt.insert_str(offset, &extra);
        labels.apply(prompt, 0);
    }
    labels
}

fn eligible_source(doc: &MemoryDocument) -> bool {
    matches!(doc.status.as_str(), "active" | "current")
        && source_key(doc).revision.is_some_and(|n| n > 0)
        && !doc.id.is_empty()
        && !doc.node_id.is_empty()
        && !doc.source_refs.is_empty()
        && doc.source_refs.iter().all(|r| r.span.is_none())
}

pub(super) fn same_clock(time: chrono::DateTime<chrono::FixedOffset>, turn: Turn<'_>) -> bool {
    message_time(turn.doc, turn.sequence)
        .is_some_and(|other| other == time && other.offset() == time.offset())
}

/// The reservation used individual timestamps. Only after selection can
/// a group share one clock. List sparse positions without implying a range.
pub(super) fn share_excerpt_clock(group: &mut ConversationTurns<'_>) -> bool {
    if group.turns.len() < 2 {
        return false;
    }
    let first = group.turns[0].0;
    let Some(time) = message_time(first.doc, first.sequence) else {
        return false;
    };
    if !group
        .turns
        .iter()
        .skip(1)
        .all(|(t, _)| same_clock(time, *t))
    {
        return false;
    }
    for (i, (t, line)) in group.turns.iter_mut().enumerate() {
        if i > 0 {
            group.stamp.push(',');
        }
        let _ = write!(group.stamp, "#{}", t.sequence);
        *line = speaker_line(
            format!("#{}", t.sequence),
            t.doc,
            t.sequence,
            t.quote,
            t.conversation_number,
        );
    }
    let _ = writeln!(group.stamp, "={}", time.format("%Y-%m-%d %a %H:%M:%S%:z"));
    true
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
