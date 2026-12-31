//! Direct matches inside an already authorized, revision-verified source
//! projection. A derived record's invalidation links alone confer no access.

use super::{
    MAX_RANKED_POOL, MemoryEngine,
    sources::{can_expand_originals, matches_source, source_document},
};
use crate::memory::timeline::{SourceKey, source_key};
use crate::ports::SourceContextTurn;
use memstation_domain::{
    DomainError, DomainResult, MemoryDocument, MemoryType, SearchInput, metadata_bool,
};
use memstation_store::lexical::{LiteralMatcher, extract_query_terms};
use std::collections::{HashMap, HashSet};

mod gateway;
mod projection;
#[cfg(test)]
mod tests;

type Statement<'d, 'w> = (SourceKey<'d>, Vec<&'w SourceContextTurn>);

impl MemoryEngine {
    /// Rank linked originals in an authorized projection for this principal
    /// and generation. Each inner group is an indivisible addition. An
    /// uninterrupted statement can span messages. Later responses may
    /// qualify it without repeating the words of the question.
    pub fn linked_source_groups(
        input: &SearchInput,
        selected: &[MemoryDocument],
        windows: &HashMap<String, Vec<SourceContextTurn>>,
    ) -> DomainResult<Vec<Vec<MemoryDocument>>> {
        Ok(Self::matching_statements(input, selected, windows)?
            .into_iter()
            .map(|(source, turns)| {
                turns
                    .into_iter()
                    .map(|turn| source_document(input, source, turn.clone(), false))
                    .collect()
            })
            .collect())
    }

    fn matching_statements<'d, 'w>(
        input: &SearchInput,
        selected: impl IntoIterator<Item = &'d MemoryDocument>,
        windows: &'w HashMap<String, Vec<SourceContextTurn>>,
    ) -> DomainResult<Vec<Statement<'d, 'w>>> {
        if !can_expand_originals(input) || input.query.trim().is_empty() {
            return Ok(Vec::new());
        }
        if input.user_id.trim().is_empty()
            || input.workspace_id.trim().is_empty()
            || input.generation_id.trim().is_empty()
        {
            return Err(DomainError::AccessDenied);
        }
        let mut shown = HashSet::new();
        let mut sources = Vec::new();
        let mut links = HashMap::new();
        for doc in selected {
            if doc.user_id != input.user_id
                || doc.workspace_id != input.workspace_id
                || !doc.partition_id.is_empty()
            {
                return Err(DomainError::AccessDenied);
            }
            if doc.memory_type == MemoryType::KeyMemory {
                continue;
            }
            let source = source_key(doc);
            if source.generation != input.generation_id
                || doc
                    .source_refs
                    .iter()
                    .any(|r| r.workspace_id != input.workspace_id)
            {
                return Err(DomainError::AccessDenied);
            }
            if doc.memory_type == MemoryType::Segment {
                shown.extend(doc.source_refs.iter().map(|r| r.message_id.as_str()));
                continue;
            }
            if !matches!(doc.status.as_str(), "active" | "current")
                || metadata_bool(&doc.metadata, "is_superseded")
                || source.revision.is_none_or(|rev| rev <= 0)
                || source.conversation.is_empty()
                || doc.source_refs.is_empty()
            {
                continue;
            }
            // Retain rank order independently of hash iteration order.
            let refs = links.entry(source).or_insert_with(|| {
                sources.push(source);
                HashSet::new()
            });
            for r in &doc.source_refs {
                if r.revision > 0
                    && r.part_index >= 0
                    && !r.message_id.is_empty()
                    && r.span.is_none()
                {
                    refs.insert((r.message_id.as_str(), r.revision, r.part_index));
                }
            }
        }

        let query: HashSet<_> = extract_query_terms(&input.query).into_iter().collect();
        let matcher = LiteralMatcher::new(&query);
        let mut frequency = HashMap::new();
        let mut matches = Vec::new();
        let mut total = 0;
        let mut message_ids = HashSet::new();
        for source in sources {
            let turns = windows
                .get(source.conversation)
                .ok_or(DomainError::MemoryTaskObsolete)?;
            let refs = &links[&source];
            // Apply this only to optional direct matches, never to an
            // admitted segment or a neighbor. Repeated wording by another
            // speaker or at a separately recorded time can be new evidence.
            let mut visible = HashMap::<&str, Vec<&SourceContextTurn>>::new();
            let mut accounted = 0;
            for (index, turn) in turns.iter().enumerate() {
                if usize::try_from(turn.sequence_num) != Ok(index + 1)
                    || !matches_source(input, source, turn)
                    || !message_ids.insert(turn.refs[0].message_id.as_str())
                {
                    return Err(DomainError::MemoryTaskObsolete);
                }
                accounted += turn
                    .refs
                    .iter()
                    .filter(|r| refs.contains(&(r.message_id.as_str(), r.revision, r.part_index)))
                    .count();
                if shown.contains(turn.refs[0].message_id.as_str()) {
                    visible.entry(&turn.text).or_default().push(turn);
                }
            }
            // A contiguous prefix alone cannot prove that a statement ended.
            // Every linked part must be accounted for in this projection.
            if accounted != refs.len() {
                continue;
            }
            // A later speaker can correct the original assertion. Do not
            // start an excerpt before a gap in the authorized chronology.
            let last_gap = turns
                .iter()
                .rev()
                .find(|t| {
                    t.refs
                        .iter()
                        .any(|r| !refs.contains(&(r.message_id.as_str(), r.revision, r.part_index)))
                })
                .map_or(0, |t| t.sequence_num);
            for statement in turns.chunk_by(|a, b| a.role == b.role && a.speaker == b.speaker) {
                if statement
                    .iter()
                    .flat_map(|t| &t.refs)
                    .any(|r| !refs.contains(&(r.message_id.as_str(), r.revision, r.part_index)))
                {
                    continue;
                }
                for turn in statement {
                    total += 1;
                    let direct = matcher.matches(&turn.text);
                    for &term in &direct {
                        *frequency.entry(term).or_insert(0usize) += 1;
                    }
                    if statement[0].sequence_num > last_gap
                        && !direct.is_empty()
                        && !visible.get(turn.text.as_str()).is_some_and(|group| {
                            group.iter().any(|prior| {
                                prior.role == turn.role
                                    && prior.speaker == turn.speaker
                                    && prior.metadata == turn.metadata
                            })
                        })
                    {
                        matches.push((source, statement[0].sequence_num as usize - 1, direct));
                    }
                }
            }
        }
        // Repeated headers and common terms carry little evidence. A hit
        // must include a term that distinguishes it from most of the window.
        let mut ranked = Vec::new();
        for (source, start, mut terms) in matches {
            terms.retain(|t| frequency[t] * 2 <= total);
            let weight: f64 = terms
                .iter()
                .map(|term| frequency[term])
                .map(|n| ((total as f64 + 1.0) / (n as f64 + 1.0)).ln())
                .sum();
            if weight > 0.0 {
                ranked.push((weight, source, start, terms));
            }
        }
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        // Give each distinct query term a chance before admitting another
        // mention. Keep the strongest combination of terms together.
        let mut covered = HashSet::new();
        let mut choices = Vec::<(SourceKey<'d>, usize)>::new();
        for (_, source, start, terms) in ranked {
            let previous = covered.len();
            covered.extend(terms);
            if covered.len() == previous {
                continue;
            }
            if let Some((_, first)) = choices.iter_mut().find(|(key, _)| *key == source) {
                *first = start.min(*first);
            } else {
                choices.push((source, start));
            }
        }
        // Emit each remaining suffix exactly once and in message order.
        // A budget failure skips that source, never just the end of a reply.
        let mut remaining = MAX_RANKED_POOL;
        let mut result = Vec::new();
        for (source, start) in choices {
            let unseen: Vec<_> = windows[source.conversation][start..]
                .iter()
                .filter(|t| !shown.contains(t.refs[0].message_id.as_str()))
                .take(remaining + 1)
                .collect();
            if unseen.len() > remaining {
                continue;
            }
            remaining -= unseen.len();
            result.push((source, unseen));
            if remaining == 0 {
                break;
            }
        }
        Ok(result)
    }
}
