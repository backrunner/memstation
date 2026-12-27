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
use super::user_turns::{can_quote, supplement_injection};

fn limits(tokens: usize) -> EvidenceOptions {
    EvidenceOptions {
        max_bytes: tokens.min(64_000) * 4,
        max_estimated_tokens: tokens,
        ..Default::default()
    }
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
        let has_derived = head
            .iter()
            .any(|d| !matches!(d.memory_type, MemoryType::KeyMemory | MemoryType::Segment));
        if !inject_context
            || !input.include_segments
            || !has_derived
            || !candidates.iter().any(|d| can_quote(input, d))
        {
            return self
                .pack_injection_window(input, &candidates, head, budget, inject_context)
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
        let (w1_records, w1_text) = self
            .pack_injection_window(input, &candidates, verbatim_head, budget, inject_context)
            .await?;

        let mut novel = Vec::new();
        let mut covered = Vec::new();
        for (ord, doc) in derived.into_iter().enumerate() {
            if is_covered_by_verbatim_window(&doc, &w1_records, &w1_text) {
                covered.push((ord, doc));
            } else {
                novel.push((ord, doc));
            }
        }
        if novel.is_empty() {
            return Ok((w1_records, w1_text));
        }

        let ordered_novel = prioritize_distinct_conversations(novel);

        // Fast spare-first fit: admit uncovered derived records strictly inside
        // Pass 1's unused token slack so zero verbatim turns are evicted.
        let w1_tokens = estimate_evidence_tokens(&w1_text);
        let spare_budget = budget.saturating_sub(w1_tokens).min((budget / 5).max(96));
        if spare_budget >= 28 {
            let spare_items = take_within_derived_allowance(&keys, &ordered_novel, spare_budget, 4);
            if !spare_items.is_empty() {
                let mut spare_head = keys.clone();
                spare_head.extend(spare_items);
                spare_head.extend(segments.clone());
                let (ws_records, ws_text) = self
                    .pack_injection_window(input, &candidates, spare_head, budget, inject_context)
                    .await?;
                if covered_source_count(&ws_records) >= covered_source_count(&w1_records)
                    && verbatim_segment_count(&ws_records) >= verbatim_segment_count(&w1_records)
                {
                    return Ok((ws_records, ws_text));
                }
            }
        }

        // Pass 2: admit uncovered complementary derived memories (<= 20% budget cap).
        let mut hybrid_head = keys.clone();
        hybrid_head.extend(ordered_novel.iter().map(|(_, d)| d.clone()));
        hybrid_head.extend(segments.clone());
        let (w2_records, w2_text) = self
            .pack_injection_window(input, &candidates, hybrid_head, budget, inject_context)
            .await?;

        let newly_uncovered: Vec<(usize, MemoryDocument)> = covered
            .into_iter()
            .filter(|(_, d)| !is_covered_by_verbatim_window(d, &w2_records, &w2_text))
            .collect();
        let (wf_records, wf_text) = if newly_uncovered.is_empty() {
            (w2_records, w2_text)
        } else {
            let mut merged = ordered_novel;
            merged.extend(newly_uncovered);
            merged.sort_by_key(|(ord, _)| *ord);
            let merged = prioritize_distinct_conversations(merged);
            let mut reconciled_head = keys;
            reconciled_head.extend(merged.into_iter().map(|(_, d)| d));
            reconciled_head.extend(segments);
            self.pack_injection_window(input, &candidates, reconciled_head, budget, inject_context)
                .await?
        };

        if covered_source_count(&wf_records) < covered_source_count(&w1_records) {
            return Ok((w1_records, w1_text));
        }
        Ok((wf_records, wf_text))
    }

    async fn pack_injection_window(
        &self,
        input: &SearchInput,
        candidates: &[MemoryDocument],
        mut head: Vec<MemoryDocument>,
        budget: usize,
        inject_context: bool,
    ) -> DomainResult<(Vec<MemoryDocument>, String)> {
        if inject_context {
            cap_complementary_derived(input, &mut head, candidates, budget);
        }
        let cfg = self.evidence_config();
        let opts = limits(budget);
        let (mut records, mut prompt) = if cfg.enabled {
            let scope = SearchInput {
                user_id: input.user_id.clone(),
                workspace_id: input.workspace_id.clone(),
                ..Default::default()
            };
            let mut ev_opts = opts.clone();
            let baseline = self.prepare_evidence(&scope, &head, &ev_opts).await?;
            let mut pool = baseline.memories;
            ev_opts.required_ids = pool.iter().map(|d| d.id.clone()).collect();
            ev_opts.neighbor_turns = cfg.neighbor_turns;
            let mut seen: HashSet<_> = ev_opts.required_ids.iter().cloned().collect();
            for doc in candidates.iter().take(50) {
                if injection_eligible(doc) && seen.insert(doc.id.clone()) {
                    pool.push(doc.clone());
                }
            }
            let (packet, _) = self.prepare_with_sources(&scope, &pool, &ev_opts).await?;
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
            return Ok((records, prompt));
        }

        if prompt.is_empty() {
            prompt = build_evidence_system_prompt(&[]);
        }
        supplement_injection(input, candidates, &mut records, &mut prompt, &opts);
        if records.is_empty() {
            return Ok((Vec::new(), String::new()));
        }
        Ok((records, prompt))
    }
}

/// Returns true when a non-superseding derived record is already verbatim-covered
/// by the visible whole segments or user excerpts in a packed injection window.
fn is_covered_by_verbatim_window(
    doc: &MemoryDocument,
    verbatim_records: &[MemoryDocument],
    verbatim_text: &str,
) -> bool {
    if metadata_bool(&doc.metadata, "supersession_canonicalized")
        || doc
            .metadata
            .get("supersedes_fact_ids")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
    {
        return false;
    }

    let quotes: Vec<&str> = doc
        .metadata
        .get("source_quotes")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|q| q.get("quote").and_then(serde_json::Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    if !quotes.is_empty() {
        if !doc.conversation_id.is_empty() {
            return quotes.iter().all(|q| {
                verbatim_records.iter().any(|seg| {
                    seg.memory_type == MemoryType::Segment
                        && seg.conversation_id == doc.conversation_id
                        && seg.content.contains(q)
                })
            });
        }
        return quotes.iter().all(|q| verbatim_text.contains(q));
    }

    let body = doc.content.trim();
    !body.is_empty() && verbatim_text.contains(body)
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

fn verbatim_segment_count(records: &[MemoryDocument]) -> usize {
    records
        .iter()
        .filter(|d| d.memory_type == MemoryType::Segment)
        .count()
}

fn covered_source_count(records: &[MemoryDocument]) -> usize {
    let mut convs = HashSet::new();
    let mut standalone = 0usize;
    for d in records {
        if !d.conversation_id.is_empty() {
            convs.insert(d.conversation_id.as_str());
        } else if d.memory_type != MemoryType::KeyMemory {
            standalone += 1;
        }
    }
    convs.len() + standalone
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
    if !input.include_segments || budget == 0 || !candidates.iter().any(|d| can_quote(input, d)) {
        return;
    }
    let has_derived = head
        .iter()
        .any(|d| !matches!(d.memory_type, MemoryType::KeyMemory | MemoryType::Segment));
    if !has_derived {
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
