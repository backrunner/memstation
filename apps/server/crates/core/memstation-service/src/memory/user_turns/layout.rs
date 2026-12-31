//! Keep the generated group boundaries across admission passes. Never
//! interpret a heading, a speaker name or a timestamp inside a quotation.

use super::*;
use std::ops::Range;

struct DatedGroup<'a> {
    text: String,
    turns: Vec<Turn<'a>>,
    individual_dates: bool,
}

#[derive(Default)]
pub(in crate::memory) struct SessionLabels<'a> {
    headers: Vec<(usize, String, usize)>,
    // An undated group keeps its fallback date and ends the previous run.
    tail: Vec<DatedGroup<'a>>,
    interrupted: bool,
}

impl<'a> SessionLabels<'a> {
    pub(super) fn has_dated_groups(&self) -> bool {
        !self.headers.is_empty()
    }

    pub(super) fn record(&mut self, groups: &[ConversationTurns<'a>], mut offset: usize) {
        for group in groups {
            if group
                .turns
                .iter()
                .all(|(t, _)| message_time(t.doc, t.sequence).is_some())
                && let Some((stamp, clock)) = group.stamp.split_once("]\n")
            {
                let number = group.turns[0].0.conversation_number;
                self.headers.push((offset, format!("{stamp}]\n"), number));
                let mut text = format!("\n[C{number}]\n{clock}");
                let mut turns = Vec::with_capacity(group.turns.len());
                for (turn, line) in &group.turns {
                    text.push_str(line);
                    turns.push(*turn);
                }
                let individual_dates = clock.is_empty() && turns.len() > 1;
                self.tail.push(DatedGroup {
                    text,
                    turns,
                    individual_dates,
                });
            } else {
                self.interrupted = true;
                self.tail.clear();
            }
            offset += group.stamp.len()
                + group
                    .turns
                    .iter()
                    .map(|(_, line)| line.len())
                    .sum::<usize>();
        }
    }

    /// Rebuild the suffix in one pass. Commit only if every generated
    /// stamp is still at its expected position after earlier compaction.
    pub(in crate::memory) fn apply(&self, prompt: &mut String, prefix_savings: usize) -> bool {
        let Some(first) = self
            .headers
            .first()
            .and_then(|v| v.0.checked_sub(prefix_savings))
        else {
            return false;
        };
        let mut cursor = first;
        let mut suffix = String::with_capacity(prompt.len().saturating_sub(first));
        for (offset, stamp, number) in &self.headers {
            let start = offset - prefix_savings;
            let Some(text) = prompt.get(cursor..start) else {
                return false;
            };
            cursor = start + stamp.len();
            if prompt.get(start..cursor) != Some(stamp.as_str()) {
                return false;
            }
            suffix.push_str(text);
            let _ = writeln!(suffix, "\n[C{number}]");
        }
        suffix.push_str(&prompt[cursor..]);
        prompt.replace_range(first.., &suffix);
        true
    }
}

/// Only the last uninterrupted user section is eligible. Linked originals
/// and their heading always precede it. Keep each alias at its first slot.
pub(in crate::memory) fn join_dated_groups<'a>(
    prompt: &mut String,
    sections: &[SessionLabels<'a>],
) -> Option<Joined<'a>> {
    let first = sections.iter().rposition(|s| s.interrupted).unwrap_or(0);
    let groups = || sections[first..].iter().flat_map(|s| &s.tail);
    let body = prompt.strip_suffix(MEMORY_FOOTER)?;
    let body = body
        .strip_suffix(MEMORY_READING_GUIDANCE)
        .and_then(|p| p.strip_suffix('\n'))
        .unwrap_or(body);
    let mut prefix = body;
    let mut by_source = HashMap::new();
    for group in groups().rev() {
        prefix = prefix.strip_suffix(&group.text)?;
        let head = group.turns[0];
        by_source
            .entry((head.conversation_number, source_key(head.doc)))
            .or_insert_with(Vec::new)
            .push(group);
    }
    let mut changes: HashMap<_, _> = by_source
        .into_iter()
        .filter_map(|(key, parts)| Some((key, Some(shared_group(&parts)?))))
        .collect();
    if changes.is_empty() {
        return None;
    }
    let original = &body[prefix.len()..];
    let mut out = String::with_capacity(original.len());
    let mut slots = Vec::new();
    for group in groups() {
        let head = group.turns[0];
        match changes.get_mut(&(head.conversation_number, source_key(head.doc))) {
            None => out.push_str(&group.text),
            Some(change) => {
                if let Some(joined) = change.take() {
                    let start = out.len();
                    write_group(&mut out, &joined);
                    slots.push((start..out.len(), joined));
                }
            }
        }
    }
    if out.len() >= original.len() {
        return None;
    }
    let savings = Space {
        bytes: original.len() - out.len(),
        words: word_count(original).checked_sub(word_count(&out))?,
    };
    let start = prefix.len();
    prompt.replace_range(start..body.len(), &out);
    Some(Joined {
        start,
        savings,
        text: out,
        slots,
    })
}

fn write_group(text: &mut String, group: &ConversationTurns<'_>) {
    text.push_str(&group.stamp);
    for (_, line) in &group.turns {
        text.push_str(line);
    }
}

// A different clock in one conversation leaves that conversation intact.
// Other sources in the same section may still share their own dates.
fn shared_group<'a>(parts: &[&DatedGroup<'a>]) -> Option<ConversationTurns<'a>> {
    let head = parts[0].turns[0];
    let key = source_key(head.doc);
    if key.revision? <= 0 || (parts.len() == 1 && !parts[0].individual_dates) {
        return None;
    }
    let mut joined = ConversationTurns {
        stamp: format!("\n[C{}]\n", head.conversation_number),
        first_rank: head.rank,
        turns: parts
            .iter()
            .flat_map(|g| g.turns.iter().map(|t| (*t, String::new())))
            .collect(),
    };
    joined.turns.sort_unstable_by_key(|(t, _)| t.sequence);
    if joined.turns.iter().any(|(t, _)| source_key(t.doc) != key)
        || joined
            .turns
            .windows(2)
            .any(|p| p[0].0.sequence == p[1].0.sequence)
        || !refill::share_excerpt_clock(&mut joined)
    {
        return None;
    }
    Some(joined)
}

/// Only a successfully shortened group can accept another turn. Its
/// rendered range is relative to the exact section that was just written.
pub(in crate::memory) struct Joined<'a> {
    start: usize,
    savings: Space,
    text: String,
    slots: Vec<(Range<usize>, ConversationTurns<'a>)>,
}

impl<'a> Joined<'a> {
    pub(in crate::memory) fn complete(
        mut self,
        input: &SearchInput,
        candidates: &'a [MemoryDocument],
        selected: &mut [MemoryDocument],
        prompt: &mut String,
        opts: &EvidenceOptions,
        linked: Range<usize>,
    ) {
        let end = self.start + self.text.len();
        // A short shared clock can make a previously expensive quote
        // affordable. Spend only the space this change actually returned.
        if !self
            .savings
            .can_fit_line("user: x".len() + ",#1".len(), false)
        {
            return;
        }
        let remaining = Space::remaining(prompt, opts);
        let available = Space {
            bytes: remaining.bytes.min(self.savings.bytes),
            words: remaining.words.min(self.savings.words),
        };
        let mut space = available;
        if !space.can_fit_line("user: x".len(), false)
            || prompt.get(self.start..end) != Some(self.text.as_str())
            || refill::insertion_offset(input, candidates, selected, prompt, &linked) != Some(end)
        {
            return;
        }

        let mut by_rank = HashMap::new();
        let mut displayed = HashSet::new();
        for (index, (_, group)) in self.slots.iter().enumerate() {
            for (turn, _) in &group.turns {
                by_rank.insert(turn.rank, index);
                displayed.insert((turn.rank, turn.sequence));
            }
        }
        let terms = extract_query_terms(&input.query).into_iter().collect();
        let matcher = LiteralMatcher::new(&terms);
        // Most joined groups have no affordable match left. Check only
        // their source spans before reconstructing all partial views. A
        // possible hit must still pass the full ambiguity and scope checks.
        if !by_rank.keys().any(|&rank| {
            let doc = &candidates[rank];
            quotable_spans(input, doc).into_iter().any(|span| {
                let quote = &doc.content[span.start..span.end];
                !displayed.contains(&(rank, span.sequence))
                    && space.can_fit_line(quote.len() + ",#1".len(), false)
                    && word_count(quote) < space.words
                    && !matcher.matches(&quote["user: ".len()..]).is_empty()
            })
        }) {
            return;
        }
        let matches = refill::completion::matches(input, candidates, selected, linked, space.bytes);
        let mut covered = HashMap::<usize, HashSet<&str>>::new();
        let mut additions = HashMap::<usize, ExcerptParts<'_>>::new();
        let mut changed = HashSet::new();
        for &turn in &matches.turns {
            let Some(&index) = by_rank.get(&turn.rank) else {
                continue;
            };
            let group = &mut self.slots[index].1;
            let first = group.turns[0].0;
            if first.conversation_number != turn.conversation_number
                || source_key(first.doc) != source_key(turn.doc)
                || !message_time(first.doc, first.sequence)
                    .is_some_and(|time| refill::same_clock(time, turn))
            {
                continue;
            }
            // The comma and position extend one existing word in the
            // clock. The attributed line still pays its entire cost.
            let line = speaker_line(
                format!("#{}", turn.sequence),
                turn.doc,
                turn.sequence,
                turn.quote,
                turn.conversation_number,
            );
            let bytes = line.len() + format!(",#{}", turn.sequence).len();
            let words = word_count(&line);
            if bytes > space.bytes || words > space.words {
                continue;
            }
            // Compare within this segment only. Another source may use
            // the same term to describe an independent event.
            let known = covered.entry(turn.rank).or_insert_with(|| {
                matches
                    .shown(turn)
                    .iter()
                    .flat_map(|(_, quote)| matcher.matches(&quote["user: ".len()..]))
                    .collect()
            });
            let hits = matcher.matches(&turn.quote["user: ".len()..]);
            if hits.iter().all(|term| known.contains(term)) {
                continue;
            }
            known.extend(hits);
            space.bytes -= bytes;
            space.words -= words;
            group.turns.push((turn, line));
            additions
                .entry(turn.rank)
                .or_default()
                .push((turn.sequence, turn.quote));
            changed.insert(index);
        }
        if additions.is_empty() {
            return;
        }
        let mut out = String::new();
        let mut cursor = 0;
        for (index, (range, mut group)) in self.slots.into_iter().enumerate() {
            if !changed.contains(&index) {
                continue;
            }
            out.push_str(&self.text[cursor..range.start]);
            cursor = range.end;
            group.turns.sort_unstable_by_key(|(turn, _)| turn.sequence);
            group.stamp = format!("\n[C{}]\n", group.turns[0].0.conversation_number);
            if !refill::share_excerpt_clock(&mut group) {
                return;
            }
            write_group(&mut out, &group);
        }
        out.push_str(&self.text[cursor..]);
        if out.len() <= self.text.len() + available.bytes
            && word_count(&out).saturating_sub(word_count(&self.text)) <= available.words
        {
            matches.commit(candidates, selected, additions);
            prompt.replace_range(self.start..end, &out);
        }
    }
}
