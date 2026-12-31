//! Provenance-grounded budget coordination between KeyMemory, complementary derived
//! records, primary verbatim segments, and supplemental user excerpts.

use std::collections::HashSet;

use chrono::NaiveDate;
use memstation_domain::{DomainResult, MemoryDocument, MemoryType, SearchInput, metadata_bool};

use super::engine::MemoryEngine;
use super::evidence::{
    EvidenceOptions, build_evidence_system_prompt, build_injection_system_prompt,
    estimate_evidence_tokens, injection_eligible, pack_injection_memories,
};
use super::timeline::source_key;
use super::user_turns::{
    ClockPatch, MAX_SUPPLEMENT_BYTES, can_quote, cited_turn, complete_after_compaction,
    join_dated_groups, refill_user_turns, supplement_injection,
};

fn limits(tokens: usize) -> EvidenceOptions {
    EvidenceOptions {
        max_bytes: tokens.min(64_000) * 4,
        max_estimated_tokens: tokens,
        ..Default::default()
    }
}

#[derive(Default)]
struct Primary<'a> {
    records: Vec<MemoryDocument>,
    prompt: String,
    clocks: Option<ClockPatch<'a>>,
}

impl MemoryEngine {
    pub(super) async fn pack_injection(
        &self,
        input: &SearchInput,
        _question_date: NaiveDate,
        candidates: Vec<MemoryDocument>,
        head: Vec<MemoryDocument>,
        requested: i32,
        inject_context: bool,
    ) -> DomainResult<(Vec<MemoryDocument>, String)> {
        let default = EvidenceOptions::default().max_estimated_tokens;
        let budget = if requested > 0 {
            requested as usize
        } else {
            default
        };
        let Primary {
            mut records,
            mut prompt,
            clocks,
        } = self
            .pack_primary(input, &candidates, head, budget, inject_context)
            .await?;
        if inject_context && input.include_segments {
            let primary_count = records.len();
            self.extend_linked_injection(input, &mut records, &mut prompt, budget, &candidates)
                .await?;
            let reserved_bytes = prompt.len();
            super::evidence::compact_clocks(&records, &mut prompt, self.evidence_config().enabled);
            let before_refill = prompt.len();
            let linked = primary_count..records.len();
            let opts = limits(budget);
            let additional =
                if prompt.len() < reserved_bytes || opts.max_bytes > MAX_SUPPLEMENT_BYTES {
                    refill_user_turns(
                        input,
                        &candidates,
                        &mut records,
                        &mut prompt,
                        &opts,
                        linked.len(),
                    )
                } else {
                    Default::default()
                };
            let appended = prompt.len() > before_refill;
            let prefix_savings = reserved_bytes.saturating_sub(before_refill);
            let before_sharing = prompt.len();
            let mut shared_savings = 0;
            let mut first = Default::default();
            if let Some(patch) = &clocks
                && patch.apply(&mut prompt, prefix_savings)
            {
                shared_savings = before_sharing - prompt.len();
                first = complete_after_compaction(
                    input,
                    &candidates,
                    &mut records,
                    &mut prompt,
                    &opts,
                    linked.clone(),
                    appended,
                );
            }
            // Session stamps are fallbacks. Keep paying for them through all
            // preceding decisions, then shorten only fully dated groups.
            let user_tail = appended || prompt.len() > before_sharing - shared_savings;
            let before_labels = prompt.len();
            additional.apply(&mut prompt, shared_savings);
            let mut initial = Default::default();
            if let Some(patch) = clocks {
                patch.sessions.apply(&mut prompt, prefix_savings);
                if linked.is_empty() {
                    initial = patch.sessions;
                }
            }
            let mut last = Default::default();
            if prompt.len() < before_labels {
                last = complete_after_compaction(
                    input,
                    &candidates,
                    &mut records,
                    &mut prompt,
                    &opts,
                    linked.clone(),
                    user_tail,
                );
            }
            if let Some(joined) =
                join_dated_groups(&mut prompt, &[initial, additional, first, last])
            {
                joined.complete(input, &candidates, &mut records, &mut prompt, &opts, linked);
            }
        }
        Ok((records, prompt))
    }

    async fn pack_primary<'a>(
        &self,
        input: &SearchInput,
        candidates: &'a [MemoryDocument],
        head: Vec<MemoryDocument>,
        budget: usize,
        inject_context: bool,
    ) -> DomainResult<Primary<'a>> {
        let has_derived = head
            .iter()
            .any(|d| !matches!(d.memory_type, MemoryType::KeyMemory | MemoryType::Segment));
        if !inject_context
            || !input.include_segments
            || !has_derived
            || !candidates.iter().any(|d| can_quote(input, d))
        {
            return self
                .pack_injection_window(input, candidates, head, budget, inject_context)
                .await;
        }

        let mut keys = Vec::new();
        let mut derived = Vec::new();
        let mut segments = Vec::new();
        for doc in head {
            match doc.memory_type {
                MemoryType::KeyMemory => keys.push(doc),
                MemoryType::Segment => segments.push(doc),
                _ => derived.push(doc),
            }
        }

        // Pass 1: pack KeyMemory + verbatim Segments without derived interference
        // to observe which primary conversations and quotes fit verbatim.
        let mut verbatim_head = keys.clone();
        verbatim_head.extend(segments.clone());
        let w1 = self
            .pack_injection_window(input, candidates, verbatim_head, budget, inject_context)
            .await?;

        let mut novel = Vec::new();
        let mut covered = Vec::new();
        for (ord, doc) in derived.into_iter().enumerate() {
            if is_covered_by_verbatim_window(&doc, &w1.records, candidates) {
                covered.push((ord, doc));
            } else {
                novel.push((ord, doc));
            }
        }
        if novel.is_empty() {
            return Ok(w1);
        }

        let ordered_novel = prioritize_distinct_conversations(novel);

        // Fast spare-first fit: admit uncovered derived records strictly inside
        // Pass 1's unused token slack so zero verbatim turns are evicted.
        let w1_tokens = estimate_evidence_tokens(&w1.prompt);
        let spare_budget = budget.saturating_sub(w1_tokens).min((budget / 5).max(96));
        if spare_budget >= 28 {
            let spare_items = take_within_derived_allowance(&keys, &ordered_novel, spare_budget, 4);
            if !spare_items.is_empty() {
                let mut spare_head = keys.clone();
                spare_head.extend(spare_items);
                spare_head.extend(segments.clone());
                let ws = self
                    .pack_injection_window(input, candidates, spare_head, budget, inject_context)
                    .await?;
                // A different excerpt of the same segment is a material change.
                if w1.records.iter().all(|record| ws.records.contains(record)) {
                    return Ok(ws);
                }
            }
        }

        // Pass 2: admit uncovered complementary derived memories (<= 20% budget cap).
        let mut hybrid_head = keys.clone();
        hybrid_head.extend(ordered_novel.iter().map(|(_, d)| d.clone()));
        hybrid_head.extend(segments.clone());
        let w2 = self
            .pack_injection_window(input, candidates, hybrid_head, budget, inject_context)
            .await?;

        let newly_uncovered: Vec<(usize, MemoryDocument)> = covered
            .into_iter()
            .filter(|(_, d)| !is_covered_by_verbatim_window(d, &w2.records, candidates))
            .collect();
        let wf = if newly_uncovered.is_empty() {
            w2
        } else {
            let mut merged = ordered_novel;
            merged.extend(newly_uncovered);
            merged.sort_by_key(|(ord, _)| *ord);
            let merged = prioritize_distinct_conversations(merged);
            let mut reconciled_head = keys;
            reconciled_head.extend(merged.into_iter().map(|(_, d)| d));
            reconciled_head.extend(segments);
            self.pack_injection_window(input, candidates, reconciled_head, budget, inject_context)
                .await?
        };

        if !supports_source_trade(&w1.records, &wf.records, candidates) {
            return Ok(w1);
        }
        Ok(wf)
    }

    async fn pack_injection_window<'a>(
        &self,
        input: &SearchInput,
        candidates: &'a [MemoryDocument],
        mut head: Vec<MemoryDocument>,
        budget: usize,
        inject_context: bool,
    ) -> DomainResult<Primary<'a>> {
        if inject_context {
            cap_complementary_derived(input, &mut head, candidates, budget);
        }
        let cfg = self.evidence_config();
        let opts = limits(budget);
        let (mut records, mut prompt) = if cfg.enabled {
            let mut ev_opts = opts.clone();
            let baseline = self.prepare_evidence(input, &head, &ev_opts).await?;
            let mut pool = baseline.memories;
            ev_opts.required_ids = pool.iter().map(|d| d.id.clone()).collect();
            ev_opts.neighbor_turns = cfg.neighbor_turns;
            let mut seen: HashSet<_> = ev_opts.required_ids.iter().cloned().collect();
            for doc in candidates.iter().take(50) {
                if injection_eligible(doc) && seen.insert(doc.id.clone()) {
                    pool.push(doc.clone());
                }
            }
            let packet = self.prepare_evidence(input, &pool, &ev_opts).await?;
            (packet.memories, packet.text)
        } else {
            let packed = pack_injection_memories(&head, budget);
            let prompt = if packed.is_empty() {
                String::new()
            } else {
                build_injection_system_prompt(&packed)
            };
            (packed, prompt)
        };

        if !inject_context {
            return Ok(Primary {
                records,
                prompt,
                clocks: None,
            });
        }

        if prompt.is_empty() {
            prompt = build_evidence_system_prompt(&[]);
        }
        let under_pressure = records
            .iter()
            .any(|d| d.metadata.contains_key("assistant_turn_spans"))
            && head.iter().any(|d| {
                d.memory_type == MemoryType::Segment
                    && !records.iter().any(|m| m.id == d.id)
                    && can_quote(input, d)
            });
        let render: fn(&[MemoryDocument]) -> String = if cfg.enabled {
            build_evidence_system_prompt
        } else {
            build_injection_system_prompt
        };
        let clocks = supplement_injection(
            input,
            candidates,
            &mut records,
            &mut prompt,
            &opts,
            under_pressure.then_some(render),
        );
        if records.is_empty() {
            return Ok(Primary::default());
        }
        Ok(Primary {
            records,
            prompt,
            clocks,
        })
    }
}

/// Source positions are one-based. Optional byte offsets refer to the
/// original message body, excluding the renderer's role prefix.
struct Citation<'a> {
    sequence: i64,
    text: &'a str,
    bytes: Option<std::ops::Range<usize>>,
}

impl<'a> Citation<'a> {
    fn parse(quote: &'a serde_json::Value) -> Option<Self> {
        let sequence = quote.get("sequence_num")?.as_i64()?;
        let text = quote.get("quote")?.as_str()?;
        if sequence <= 0 || text.trim().is_empty() {
            return None;
        }
        let bytes = match (quote.get("start_byte"), quote.get("end_byte")) {
            (None, None) => None,
            (Some(start), Some(end)) => {
                let start = usize::try_from(start.as_u64()?).ok()?;
                let end = usize::try_from(end.as_u64()?).ok()?;
                if end.checked_sub(start)? != text.len() {
                    return None;
                }
                Some(start..end)
            }
            _ => return None,
        };
        Some(Self {
            sequence,
            text,
            bytes,
        })
    }
}

fn carries_replacement(doc: &MemoryDocument) -> bool {
    metadata_bool(&doc.metadata, "supersession_canonicalized")
        || doc
            .metadata
            .get("supersedes_fact_ids")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
}

/// Returns true when a non-superseding derived record is already verbatim-covered
/// by the visible whole segments or user excerpts in a packed injection window.
fn is_covered_by_verbatim_window(
    doc: &MemoryDocument,
    verbatim_records: &[MemoryDocument],
    candidates: &[MemoryDocument],
) -> bool {
    if doc.conversation_id.is_empty() || carries_replacement(doc) {
        return false;
    }

    // A phrase elsewhere in the segment (or in another speaker's reply)
    // does not prove the cited statement is present.
    let source = source_key(doc);
    // Two unknown revisions do not establish a shared message sequence.
    if source.revision.is_none_or(|revision| revision <= 0) {
        return false;
    }
    let matching = || {
        verbatim_records
            .iter()
            .filter(|seg| seg.memory_type == MemoryType::Segment && source_key(seg) == source)
    };
    if let Some(value) = doc.metadata.get("source_quotes") {
        let Some(quotes) = value.as_array() else {
            return false;
        };
        if !quotes.is_empty() {
            return quotes.iter().all(|q| {
                let Some(citation) = Citation::parse(q) else {
                    return false;
                };
                matching().any(|seg| {
                    seg.content.contains(citation.text)
                        && cited_turn(seg, candidates, citation.sequence).is_some_and(|body| {
                            match &citation.bytes {
                                None => body.contains(citation.text),
                                Some(range) => body.get(range.clone()) == Some(citation.text),
                            }
                        })
                })
            });
        }
    }
    let text = doc.content.trim();
    !text.is_empty()
        && matching().any(|seg| {
            !seg.metadata.contains_key("excerpt_sequences") && seg.content.contains(text)
        })
}

fn prioritize_distinct_conversations(
    items: Vec<(usize, MemoryDocument)>,
) -> Vec<(usize, MemoryDocument)> {
    let mut seen_convs = HashSet::new();
    let mut first_per_conv = Vec::with_capacity(items.len());
    let mut rest = Vec::new();
    for (ord, doc) in items {
        if doc.conversation_id.is_empty() || seen_convs.insert(doc.conversation_id.clone()) {
            first_per_conv.push((ord, doc));
        } else {
            rest.push((ord, doc));
        }
    }
    first_per_conv.extend(rest);
    first_per_conv
}

fn take_within_derived_allowance(
    keys: &[MemoryDocument],
    items: &[(usize, MemoryDocument)],
    allowance: usize,
    max_items: usize,
) -> Vec<MemoryDocument> {
    let per_item_limit = 128.min(allowance);
    let base_cost = estimate_evidence_tokens(&build_injection_system_prompt(keys));
    let mut probe = keys.to_vec();
    let mut prev_cost = base_cost;
    let mut kept = Vec::new();
    for (_, doc) in items {
        if kept.len() >= max_items {
            break;
        }
        probe.push(doc.clone());
        let total_cost = estimate_evidence_tokens(&build_injection_system_prompt(&probe));
        let item_cost = total_cost.saturating_sub(prev_cost);
        let used = total_cost.saturating_sub(base_cost);
        if item_cost <= per_item_limit && used <= allowance {
            kept.push(doc.clone());
            prev_cost = total_cost;
        } else {
            probe.pop();
        }
    }
    kept
}

/// Source references alone may describe invalidation dependencies. Only
/// a current record with an explicit positional citation can justify a
/// trade. This is a budget rule, never proof that the quote is visible.
fn has_cited_source(doc: &MemoryDocument) -> bool {
    !matches!(doc.memory_type, MemoryType::KeyMemory | MemoryType::Segment)
        && matches!(doc.status.as_str(), "active" | "current")
        && !metadata_bool(&doc.metadata, "is_superseded")
        && !doc.conversation_id.is_empty()
        && source_key(doc)
            .revision
            .is_some_and(|revision| revision > 0)
        && !doc.source_refs.is_empty()
        && doc.source_refs.iter().all(|r| {
            r.workspace_id == doc.workspace_id
                && r.revision > 0
                && !r.message_id.trim().is_empty()
                && r.part_index >= 0
        })
        && doc
            .metadata
            .get("source_quotes")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|quotes| {
                !quotes.is_empty() && quotes.iter().all(|q| Citation::parse(q).is_some())
            })
}

/// A shorter excerpt is a different record but not necessarily new evidence.
/// Compare the union of visible positions, including overlapping segments.
/// No sequence range is expanded from stored endpoints.
fn adds_verbatim_statement(
    doc: &MemoryDocument,
    before: &[MemoryDocument],
    candidates: &[MemoryDocument],
) -> bool {
    let key = source_key(doc);
    let same_source = || {
        before
            .iter()
            .filter(|d| d.memory_type == MemoryType::Segment && source_key(d) == key)
    };
    if same_source().any(|d| {
        d.id == doc.id
            && d.node_id == doc.node_id
            && d.revision == doc.revision
            && !d.metadata.contains_key("excerpt_sequences")
    }) {
        return false;
    }
    let Some(excerpt) = doc.metadata.get("excerpt_sequences") else {
        return true;
    };
    let Some(positions) = excerpt.as_array() else {
        return false;
    };
    // cited_turn checks the entire view against the original record, including
    // every position and separator, even when asking for just the first turn.
    let Some(start) = positions.first().and_then(serde_json::Value::as_i64) else {
        return false;
    };
    if key.revision.is_none_or(|n| n <= 0) || cited_turn(doc, candidates, start).is_none() {
        return false;
    }
    positions
        .iter()
        .filter_map(serde_json::Value::as_i64)
        .any(|seq| !same_source().any(|old| cited_turn(old, candidates, seq).is_some()))
}

/// Keep the source count in each scope. A background record alone cannot
/// justify dropping a statement even if its conversation stays represented.
fn supports_source_trade(
    before: &[MemoryDocument],
    after: &[MemoryDocument],
    candidates: &[MemoryDocument],
) -> bool {
    fn scope(doc: &MemoryDocument) -> (&str, &str, &str, &str) {
        (
            &doc.user_id,
            &doc.workspace_id,
            &doc.generation_id,
            &doc.partition_id,
        )
    }

    let mut scopes = HashSet::new();
    for doc in before {
        if doc.memory_type == MemoryType::Segment && !doc.conversation_id.is_empty() {
            scopes.insert(scope(doc));
        } else if !after.contains(doc) {
            return false;
        }
    }

    scopes.into_iter().all(|identity| {
        let mut loses_record = false;
        let mut required = HashSet::new();
        for doc in before.iter().filter(|d| {
            d.memory_type == MemoryType::Segment
                && scope(d) == identity
                && !d.conversation_id.is_empty()
        }) {
            required.insert(source_key(doc));
            loses_record |= !after.contains(doc);
        }
        let mut represented = HashSet::new();
        let mut original = HashSet::new();
        let mut has_derived = false;
        let mut independent = false;
        for doc in after
            .iter()
            .filter(|d| scope(d) == identity && !d.conversation_id.is_empty())
        {
            if doc.memory_type == MemoryType::KeyMemory {
                continue;
            }
            let key = source_key(doc);
            represented.insert(key);
            if doc.memory_type == MemoryType::Segment {
                original.insert(key);
                if loses_record && !independent && !before.contains(doc) {
                    independent = adds_verbatim_statement(doc, before, candidates);
                }
            } else {
                has_derived = true;
                independent |= has_cited_source(doc) || carries_replacement(doc);
            }
        }
        represented.len() >= required.len()
            && (required.is_subset(&original) || has_derived)
            && (!loses_record || independent)
    })
}

/// Bound non-profile derived records (`Fact`, `Event`, `Task`, etc.) to a
/// complementary share (`<= 20%` of `budget`, at most 6 items) whenever
/// quotable verbatim segments exist, keeping `>= 80%` of the window for
/// original exchanges, supplemental user turns, and reading guidance.
fn cap_complementary_derived(
    input: &SearchInput,
    head: &mut Vec<MemoryDocument>,
    candidates: &[MemoryDocument],
    budget: usize,
) {
    if !input.include_segments || budget == 0 {
        return;
    }
    let has_derived = head
        .iter()
        .any(|d| !matches!(d.memory_type, MemoryType::KeyMemory | MemoryType::Segment));
    if !has_derived || !candidates.iter().any(|d| can_quote(input, d)) {
        return;
    }

    let mut keys = Vec::new();
    let mut derived = Vec::new();
    let mut segments = Vec::new();
    for doc in head.drain(..) {
        match doc.memory_type {
            MemoryType::KeyMemory => keys.push(doc),
            MemoryType::Segment => segments.push(doc),
            _ => derived.push(doc),
        }
    }

    let derived_allowance = (budget / 5).max(96);
    let per_item_limit = 128.min(derived_allowance);
    let base_cost = estimate_evidence_tokens(&build_injection_system_prompt(&keys));
    let mut probe = keys.clone();
    let mut prev_cost = base_cost;
    let mut kept_derived = Vec::new();
    for doc in derived {
        if kept_derived.len() >= 6 {
            break;
        }
        probe.push(doc.clone());
        let total_cost = estimate_evidence_tokens(&build_injection_system_prompt(&probe));
        let item_cost = total_cost.saturating_sub(prev_cost);
        let used = total_cost.saturating_sub(base_cost);
        if item_cost <= per_item_limit && used <= derived_allowance {
            kept_derived.push(doc);
            prev_cost = total_cost;
        } else {
            probe.pop();
        }
    }

    head.extend(keys);
    head.extend(kept_derived);
    head.extend(segments);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn repeated_text_in_an_excerpt_does_not_cover_a_different_citation() {
        let data: Value = serde_json::from_str(include_str!(
            "../../../../../tests/eval/testdata/context_admission.json"
        ))
        .unwrap();
        let case = &data["excerpt_coverage"];
        let phrase = case["text"].as_str().unwrap();
        let mut raw = anchors::segment("dialogue", &vec![json!(phrase); 4]);
        raw.metadata.insert(
            "source_conversation_revision".into(),
            case["same_revision"].clone(),
        );
        let parts = super::super::user_turns::verified_spans(&raw)
            .into_iter()
            .filter(|s| {
                case["shown"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(s.sequence))
            })
            .map(|s| (s.sequence, &raw.content[s.start..s.end]))
            .collect();
        let view = super::super::user_turns::excerpt_view(&raw, parts);
        assert_eq!(view.metadata["excerpt_sequences"], case["shown"]);
        let mut fact = view.clone();
        fact.memory_type = MemoryType::Fact;
        fact.content = "The desk accepts returns".into();
        fact.metadata.remove("excerpt_sequences");
        let covered = |fact: &MemoryDocument| {
            is_covered_by_verbatim_window(
                fact,
                std::slice::from_ref(&view),
                std::slice::from_ref(&raw),
            )
        };
        for (group, expected) in [("shown", true), ("omitted", false)] {
            for position in case[group].as_array().unwrap() {
                fact.metadata.insert(
                    "source_quotes".into(),
                    json!([{"sequence_num":position,"quote":phrase}]),
                );
                assert_eq!(covered(&fact), expected, "position {position}");
            }
        }
        fact.metadata.insert(
            "source_quotes".into(),
            json!([{"sequence_num":1,"quote":phrase}]),
        );
        fact.metadata.insert(
            "source_conversation_revision".into(),
            case["other_revision"].clone(),
        );
        assert!(!covered(&fact));
        fact.metadata.insert(
            "source_conversation_revision".into(),
            case["same_revision"].clone(),
        );
        fact.partition_id = "another-agent".into();
        assert!(!covered(&fact));
    }
}

#[cfg(test)]
mod anchors;

#[cfg(test)]
mod clock;

#[cfg(test)]
mod refill;
