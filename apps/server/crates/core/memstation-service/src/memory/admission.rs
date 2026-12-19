//! Budget full exchanges and original statements together. Ranking still
//! chooses candidates. Only the view of an authorized source changes here.

use std::collections::HashSet;

use chrono::NaiveDate;
use memstation_domain::{DomainResult, MemoryDocument, MemoryType, SearchInput, metadata_bool};

use super::engine::MemoryEngine;
use super::evidence::{
    EvidenceOptions, build_evidence_system_prompt, build_injection_system_prompt,
    estimate_evidence_tokens, injection_eligible, pack_evidence, pack_injection_memories,
};
use super::timeline::source_key;
use super::user_turns::{
    Completion, ExcerptPool, MAX_SUPPLEMENT_BYTES, QuotePlan, Selection, can_quote,
    supplement_injection, verified_spans,
};

fn limits(tokens: usize) -> EvidenceOptions {
    EvidenceOptions {
        max_bytes: tokens.min(64_000) * 4,
        max_estimated_tokens: tokens,
        ..Default::default()
    }
}

struct Context<'a> {
    pool: ExcerptPool<'a>,
    evidence: bool,
}

struct Window {
    records: Vec<MemoryDocument>,
    text: String,
    quotes: Selection,
    guidance: Option<std::ops::Range<usize>>,
    primary_tokens: usize,
    supplement_tokens: usize,
    // A repeated exchange still owns its slot in the ordinary selection.
    // Restore the original ranked record before admitting new positions.
    restore_ranks: Vec<usize>,
}

impl Context<'_> {
    // Do not replace a whole record unless every original user position
    // and the new account all fit, with their own dates and labels.
    fn complete_reports(&self, current: &mut Window, tokens: usize) {
        if tokens.saturating_sub(current.primary_tokens) >= MAX_SUPPLEMENT_BYTES / 4 {
            return;
        }
        let Some((omit, rank, required)) = self
            .pool
            .repeated_response(&current.records, &current.quotes)
        else {
            return;
        };
        let mut records = current.records.clone();
        records.remove(omit);
        let mut next = self.rerender(records, tokens, QuotePlan::Retain(&required));
        if (current.guidance.is_none() || next.guidance.is_some())
            && self.pool.preserves(&required, &next.records, &next.quotes)
        {
            next.restore_ranks.push(rank);
            *current = next;
        }
    }

    fn can_complete_inventory(&self, current: &Window) -> bool {
        current.restore_ranks.is_empty()
            && self.pool.input.include_segments
            && current.quotes.can_complete_inventory()
            && super::aggregate::inventory(&self.pool.input.query)
            && !refers_to_reply(&self.pool.input.query)
    }

    // Prefer exact repeat relief to removing a user request. This
    // proposal cannot change the ordinary ranking or fund a later search.
    fn inventory_window(&self, current: &Window, tokens: usize) -> Option<Window> {
        if !self.can_complete_inventory(current) {
            return None;
        }
        if let Some(choices) = self.pool.inventory_space(&current.records, &current.quotes) {
            for choice in &choices {
                let records = current
                    .records
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !choice.omit.iter().any(|(slot, _)| slot == i))
                    .map(|(_, doc)| doc.clone())
                    .collect();
                let mut next = self.rerender(records, tokens, QuotePlan::Retain(&choice.required));
                if (current.guidance.is_none() || next.guidance.is_some())
                    && self
                        .pool
                        .preserves(&choice.required, &next.records, &next.quotes)
                {
                    next.restore_ranks = choice.omit.iter().map(|&(_, r)| r).collect();
                    return Some(next);
                }
            }
        }
        let next = self.rerender(
            current.records.clone(),
            tokens,
            QuotePlan::Inventory(&current.quotes),
        );
        ((current.guidance.is_none() || next.guidance.is_some())
            && next.quotes.added_to(&current.quotes))
        .then_some(next)
    }

    // First try the ordinary wider selection, including its own count
    // proposal. Only intervene if that would lose an earlier position.
    fn complete_inventory(&self, current: &mut Window, tokens: usize, earlier: Option<&Selection>) {
        let proposed = self.inventory_window(current, tokens);
        let view = proposed.as_ref().unwrap_or(current);
        if let Some(prior) = earlier
            && self.can_complete_inventory(current)
            && !self.pool.preserves(prior, &view.records, &view.quotes)
        {
            let next = self.rerender(
                current.records.clone(),
                tokens,
                QuotePlan::WidenInventory {
                    prior,
                    allowed: &current.quotes,
                },
            );
            if (current.guidance.is_none() || next.guidance.is_some())
                && self.pool.preserves(prior, &next.records, &next.quotes)
            {
                *current = next;
                return;
            }
        }
        if let Some(next) = proposed {
            *current = next;
        }
    }

    fn primary_text(&self, records: &[MemoryDocument]) -> String {
        if self.evidence {
            build_evidence_system_prompt(records)
        } else {
            build_injection_system_prompt(records)
        }
    }

    fn rerender(&self, records: Vec<MemoryDocument>, tokens: usize, plan: QuotePlan<'_>) -> Window {
        let text = self.primary_text(&records);
        self.render(records, text, tokens, plan)
    }

    fn render(
        &self,
        records: Vec<MemoryDocument>,
        mut text: String,
        tokens: usize,
        plan: QuotePlan<'_>,
    ) -> Window {
        if text.is_empty() {
            text = build_evidence_system_prompt(&[]);
        }
        let bytes = text.len();
        let words = text.split_whitespace().count();
        let (quotes, guidance) =
            supplement_injection(&self.pool, &records, &mut text, &limits(tokens), plan);
        let extra_bytes = text.len().saturating_sub(bytes);
        let extra_words = text.split_whitespace().count().saturating_sub(words);
        Window {
            records,
            text,
            restore_ranks: Vec::new(),
            supplement_tokens: quotes.supplement_cost(extra_bytes, extra_words),
            quotes,
            guidance,
            primary_tokens: bytes.div_ceil(4).max(2 * words),
        }
    }

    /// Complete one leading excerpt, preserving the full records from other
    /// conversations and all previously selected user messages.
    fn complete_reply(
        &self,
        current: &Window,
        head: &[MemoryDocument],
        tokens: usize,
    ) -> Option<Window> {
        let doc = head.first()?;
        let query = &self.pool.input.query;
        if current.records.len() >= self.pool.input.top_n
            || current.records.iter().any(|prior| {
                prior.memory_type != MemoryType::Segment
                    || prior.conversation_id == doc.conversation_id
            })
            || doc.content.len() > tokens.saturating_mul(2)
            || super::aggregate::needs_quantity_evidence(query)
            || super::salience::advice_subject(query).is_some()
        {
            return None;
        }
        let completion = self.pool.completion(&current.quotes, doc, tokens / 2)?;
        let mut records = current.records.clone();
        let required = match &completion {
            Completion::Whole => {
                records.insert(0, doc.clone());
                &current.quotes
            }
            Completion::Excerpt(keep) => keep,
        };
        let text = self.primary_text(&records);
        let price = estimate_evidence_tokens(&text);
        if price > tokens / 2 {
            return None;
        }

        let next = self.render(records, text, tokens, QuotePlan::Retain(required));
        ((current.guidance.is_none() || next.guidance.is_some())
            && self.pool.preserves(required, &next.records, &next.quotes))
        .then_some(next)
    }

    fn try_expand(
        &self,
        current: &mut Window,
        pool: &[MemoryDocument],
        sources: &[MemoryDocument],
        tokens: usize,
        allowance: usize,
    ) -> bool {
        let core = &current.records;
        let records = if self.evidence {
            let mut opts = limits(allowance);
            opts.required_ids = core.iter().map(|doc| doc.id.clone()).collect();
            pack_evidence(pool, sources, &opts)
        } else {
            pack_injection_memories(pool, allowance)
        };
        if !records.starts_with(core) {
            return false;
        }
        if !current.restore_ranks.is_empty() {
            let restored = self.pool.visible_ranks(&records);
            if current
                .restore_ranks
                .iter()
                .any(|rank| !restored.contains(rank))
            {
                return false;
            }
        }
        let text = self.primary_text(&records);
        // A choice may have displaced a marginal question in a smaller
        // window. Prefer the original allocation when both now fit.
        if let Some(base) = current.quotes.expansion_base() {
            let next = self.render(
                records.clone(),
                text.clone(),
                tokens,
                QuotePlan::Expand(&base),
            );
            // An unrelated whole reply must not claim space freed only
            // by promoting a shorter user statement in the last window.
            if !self.pool.preserves(&base, &next.records, &next.quotes) {
                return false;
            }
            if self
                .pool
                .preserves(&current.quotes, &next.records, &next.quotes)
            {
                *current = next;
                return true;
            }
            // A short account may cost less than the question it replaced.
            // Keep that space reserved until both allocations fit. A retry
            // from just the shorter one could introduce a new invoice.
            if self.pool.has_recurring_reports() {
                return false;
            }
            // Keep the new space within the wider window's ordinary
            // selection. A second free ranking can admit unrelated charges.
            if let Some(required) = current.quotes.with_additions(&base, &next.quotes) {
                let retained = self.render(records, text, tokens, QuotePlan::Retain(&required));
                if !self
                    .pool
                    .preserves(&required, &retained.records, &retained.quotes)
                {
                    return false;
                }
                *current = retained;
                return true;
            }
        }
        let next = self.render(records, text, tokens, QuotePlan::Expand(&current.quotes));
        if !self
            .pool
            .preserves(&current.quotes, &next.records, &next.quotes)
        {
            return false;
        }
        *current = next;
        true
    }

    fn omit_competing_exchanges(&self, current: &mut Window, tokens: usize, protected: usize) {
        if current.records.len() <= protected {
            return;
        }
        let mut omit = self
            .pool
            .competing_exchanges(&current.records, &current.quotes);
        for prior in &current.records[..protected] {
            omit.remove(&prior.node_id);
        }
        if omit.is_empty() {
            return;
        }
        let records: Vec<_> = current
            .records
            .iter()
            .filter(|r| !omit.contains(&r.node_id))
            .cloned()
            .collect();
        let next = self.rerender(records, tokens, QuotePlan::Retain(&current.quotes));
        if self
            .pool
            .preserves(&current.quotes, &next.records, &next.quotes)
        {
            *current = next;
        }
    }

    fn expand(
        &self,
        current: &mut Window,
        head: &mut [MemoryDocument],
        tail: &[MemoryDocument],
        sources: &[MemoryDocument],
        tokens: usize,
    ) {
        let core = &current.records;
        let target = prepare_primary(
            self.pool.input,
            head,
            self.pool.candidates,
            tokens,
            current.supplement_tokens,
        )
        .max(current.primary_tokens);
        let mut pool = core.to_vec();
        let mut seen: HashSet<_> = core.iter().map(|doc| doc.id.as_str()).collect();
        pool.extend(
            head.iter()
                .chain(tail)
                .filter(|doc| seen.insert(&doc.id))
                .cloned(),
        );

        // An exact-fit whole exchange can replace its own excerpt, so check
        // that allocation before reserving space for the earlier quotes.
        let reserved = tokens
            .saturating_sub(current.supplement_tokens)
            .max(current.primary_tokens);
        for allowance in std::iter::once(target).chain((reserved < target).then_some(reserved)) {
            if self.try_expand(current, &pool, sources, tokens, allowance) {
                break;
            }
        }
    }

    /// Only widen selected exchanges if a full excerpt allowance remains
    /// unused. The limit on upgrades applies across all doubling steps.
    fn complete_dialogues(&self, current: &mut Window, tokens: usize, remaining: &mut usize) {
        let allowance = tokens.saturating_sub(current.supplement_tokens);
        let spare = allowance.saturating_sub(current.primary_tokens);
        if *remaining == 0 || spare < MAX_SUPPLEMENT_BYTES / 4 {
            return;
        }
        let extra = self
            .pool
            .dialogues(&current.quotes, &current.records, limits(spare).max_bytes);
        if extra.is_empty() {
            return;
        }
        let count = current.records.len();
        let mut pool = current.records.clone();
        pool.extend(extra.into_iter().take(*remaining).cloned());
        if self.try_expand(current, &pool, &[], tokens, allowance) {
            *remaining -= current.records.len() - count;
        }
    }
}

impl MemoryEngine {
    pub(super) async fn pack_injection(
        &self,
        input: &SearchInput,
        question_date: NaiveDate,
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
                .pack_injection_window(
                    input,
                    question_date,
                    candidates,
                    head,
                    budget,
                    inject_context,
                )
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
            .pack_injection_window(
                input,
                question_date,
                candidates.clone(),
                verbatim_head,
                budget,
                inject_context,
            )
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

        // Prioritize at most one top-ranked derived item per distinct uncovered
        // conversation first so derived slots maximize cross-session coverage.
        let ordered_novel = prioritize_distinct_conversations(novel);

        // Fast spare-first fit: try admitting uncovered derived records strictly
        // inside Pass 1's unused token slack so zero verbatim turns are evicted.
        let w1_tokens = estimate_evidence_tokens(&w1_text);
        let spare_budget = budget.saturating_sub(w1_tokens).min((budget / 5).max(96));
        if spare_budget >= 28 {
            let spare_items = take_within_derived_allowance(&keys, &ordered_novel, spare_budget, 4);
            if !spare_items.is_empty() {
                let mut spare_head = keys.clone();
                spare_head.extend(spare_items);
                spare_head.extend(segments.clone());
                let (ws_records, ws_text) = self
                    .pack_injection_window(
                        input,
                        question_date,
                        candidates.clone(),
                        spare_head,
                        budget,
                        inject_context,
                    )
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
            .pack_injection_window(
                input,
                question_date,
                candidates.clone(),
                hybrid_head,
                budget,
                inject_context,
            )
            .await?;

        // Reconcile once if admitting uncovered derived memories displaced a
        // borderline verbose segment whose own derived summary was skipped in Pass 1.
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
            self.pack_injection_window(
                input,
                question_date,
                candidates,
                reconciled_head,
                budget,
                inject_context,
            )
            .await?
        };

        if covered_source_count(&wf_records) < covered_source_count(&w1_records) {
            return Ok((w1_records, w1_text));
        }
        Ok((wf_records, wf_text))
    }

    #[allow(clippy::too_many_arguments)]
    async fn pack_injection_window(
        &self,
        input: &SearchInput,
        question_date: NaiveDate,
        mut candidates: Vec<MemoryDocument>,
        mut head: Vec<MemoryDocument>,
        budget: usize,
        inject_context: bool,
    ) -> DomainResult<(Vec<MemoryDocument>, String)> {
        let default = EvidenceOptions::default().max_estimated_tokens;
        let grow =
            inject_context && budget > default && candidates.iter().any(|d| can_quote(input, d));
        let mut size = if grow { default } else { budget };
        let mut expanded_head = if grow {
            let mut wide = head.clone();
            cap_complementary_derived(input, &mut wide, &candidates, budget);
            wide
        } else {
            Vec::new()
        };
        if inject_context {
            cap_complementary_derived(input, &mut head, &candidates, size);
        }
        let whole = if inject_context {
            prepare_primary(input, &mut head, &candidates, size, 0)
        } else {
            size
        };
        let cfg = self.evidence_config();
        let (records, prompt, tail, sources) = if cfg.enabled {
            let scope = SearchInput {
                user_id: input.user_id.clone(),
                workspace_id: input.workspace_id.clone(),
                ..Default::default()
            };
            let mut opts = limits(whole);
            let baseline = self.prepare_evidence(&scope, &head, &opts).await?;
            let mut pool = baseline.memories;
            opts.required_ids = pool.iter().map(|d| d.id.clone()).collect();
            opts.neighbor_turns = cfg.neighbor_turns;
            let mut seen: HashSet<_> = opts.required_ids.iter().cloned().collect();
            for doc in candidates.iter().take(50) {
                if injection_eligible(doc) && seen.insert(doc.id.clone()) {
                    pool.push(doc.clone());
                }
            }
            let (packet, sources) = self.prepare_with_sources(&scope, &pool, &opts).await?;
            (packet.memories, packet.text, pool, sources)
        } else {
            let packed = pack_injection_memories(&head, whole);
            let prompt = build_injection_system_prompt(&packed);
            (packed, prompt, Vec::new(), Vec::new())
        };
        if !inject_context {
            return Ok((records, prompt));
        }
        // Hydration and primary admission must never see a recovered reply.
        let ranked_count = candidates.len();
        let recall_reply = refers_to_reply(&input.query);
        if super::aggregate::needs_quantity_evidence(&input.query) && !recall_reply {
            self.add_openings(input, &mut candidates).await?;
        } else if !recall_reply {
            self.add_choice(input, &mut candidates).await?;
        }
        let context = Context {
            pool: ExcerptPool::new(input, question_date, &candidates, ranked_count),
            evidence: cfg.enabled,
        };
        let mut window = context.render(
            records,
            prompt,
            size,
            QuotePlan::Expand(&Selection::default()),
        );
        context.complete_reports(&mut window, size);
        // A supported reply must survive widening, but admitting it as
        // a new primary can displace other whole records. Carry its last
        // verified rendering separately until the ordinary window includes
        // the full leading record, or a larger rendering replaces it.
        let mut inventory = None;
        let mut completed = None;
        let mut protected = 0;
        let mut remaining = input.top_n;
        loop {
            if !recall_reply {
                context.omit_competing_exchanges(&mut window, size, protected);
                if let Some(next) = context.complete_reply(&window, &head, size) {
                    completed = Some(next);
                } else if completed.is_some()
                    && context.pool.visible_ranks(&window.records).contains(&0)
                {
                    completed = None;
                }
            }
            if size == budget {
                break;
            }
            if size == default && completed.is_none() {
                // Whole exchanges are restored separately. Saving only their
                // user excerpts would make a repeated reply pay for other turns.
                inventory = context
                    .inventory_window(&window, size)
                    .filter(|w| w.restore_ranks.is_empty())
                    .map(|w| w.quotes);
            }
            protected = window.records.len();
            size = size.saturating_mul(2).min(budget);
            context.expand(&mut window, &mut expanded_head, &tail, &sources, size);
            context.complete_dialogues(&mut window, size, &mut remaining);
        }
        if let Some(next) = completed {
            window = next;
        }
        context.complete_inventory(&mut window, size, inventory.as_ref());
        window.records.extend(context.pool.views(&window.quotes));
        // Budget one fixed guidance allowance throughout admission. Only
        // replace our own range after selection, never text inside a source.
        if let Some(slot) = window.guidance
            && let Some(hint) = super::aggregate::guidance(&input.query, question_date)
        {
            window.text.replace_range(slot, &hint);
        }
        Ok((window.records, window.text))
    }
}

/// References to a previous response need the response itself. Bare requests
/// for help ("can you ...") don't establish that the reply is the subject.
pub(super) fn refers_to_reply(query: &str) -> bool {
    let lower = query.to_lowercase();
    let mut previous = "";
    for word in lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        // A shared conversation or a generated artifact can be the object
        // of recall even if the question never names the assistant.
        if matches!(
            word,
            "your"
                | "yours"
                | "assistant"
                | "chatbot"
                | "vous"
                | "deine"
                | "dein"
                | "dijiste"
                | "conversation"
                | "chat"
                | "discussion"
                | "dialogue"
                | "transcript"
                | "reply"
                | "response"
                | "antwort"
                | "gespräch"
                | "réponse"
                | "conversación"
                | "respuesta"
        ) || (word == "you"
            && !matches!(
                previous,
                "can" | "would" | "could" | "will" | "do" | "tell" | "told" | "asked"
            ))
        {
            return true;
        }
        previous = word;
    }
    [
        "你的",
        "您的",
        "你说",
        "你說",
        "你给",
        "你給",
        "你曾",
        "你之前",
        "助手",
        "对话",
        "對話",
        "聊天",
        "回复",
        "回覆",
        "あなた",
        "会話",
        "대화",
        "回答した",
        "답해",
    ]
    .iter()
    .any(|cue| lower.contains(cue))
}

/// Two nearby matches may refer to a reply between them or an immediate
/// clarification. Keep the top three hits intact and move at most one complete
/// exchange ahead of other exchanges in that same source.
fn keep_reply_context(input: &SearchInput, head: &mut [MemoryDocument]) {
    let [first, second, _, ..] = &*head else {
        return;
    };
    let source = source_key(first);
    let span = |doc: &MemoryDocument| {
        if !can_quote(input, doc) || source_key(doc) != source {
            return None;
        }
        let start = doc.metadata.get("start_sequence")?.as_i64()?;
        let end = doc.metadata.get("end_sequence")?.as_i64()?;
        (start > 0 && end > start && !verified_spans(doc).is_empty()).then_some((start, end))
    };
    let (Some(a), Some(b)) = (span(first), span(second)) else {
        return;
    };
    let (left, right) = (a.min(b), a.max(b));
    let gap = right.0 - left.1;
    if !(1..=3).contains(&gap) {
        return;
    }
    for (rank, doc) in head.iter().enumerate().skip(2) {
        let Some((start, end)) = span(doc) else {
            break;
        };
        if (gap == 1 && start - right.1 == 1) || (start - left.1 == 1 && right.0 - end == 1) {
            if rank > 3 {
                head[3..=rank].rotate_right(1);
            }
            break;
        }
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

/// Account for matching receipts and activities before spending a nearly full
/// window on replies. Always retain intact exchanges for reply recall.
pub(super) fn prepare_primary(
    input: &SearchInput,
    head: &mut [MemoryDocument],
    candidates: &[MemoryDocument],
    budget: usize,
    committed: usize,
) -> usize {
    if !input.include_segments || input.query.trim().is_empty() || head.len() < 2 {
        return budget;
    }

    let max_bytes = budget.saturating_mul(4);
    let mut minimum = 0;
    if head.iter().map(|d| d.content.len()).sum::<usize>() <= max_bytes {
        let primary = build_injection_system_prompt(head);
        if let Some(spare) = budget.checked_sub(estimate_evidence_tokens(&primary)) {
            if spare >= MAX_SUPPLEMENT_BYTES / 4 || refers_to_reply(&input.query) {
                return budget;
            }
            let Some(limit) = super::receipts::primary_limit(
                input, head, candidates, &primary, budget, committed,
            ) else {
                return budget;
            };
            // A previous window may have reserved more space than the
            // missing payments alone. Do not pledge that space twice.
            minimum = limit.min(budget.saturating_sub(committed));
        }
    }
    if refers_to_reply(&input.query) {
        keep_reply_context(input, head);
        return budget;
    }

    // Keep profile entries, derived records and sources with no verifiable
    // excerpt in the full-record budget. Never infer roles from line breaks.
    let mut protected = Vec::new();
    let mut compactable = 0;
    for doc in head.iter() {
        if can_quote(input, doc)
            && candidates.iter().any(|other| other.node_id == doc.node_id)
            && verified_spans(doc)
                .iter()
                .any(|s| s.end - s.start < doc.content.len())
        {
            compactable += 1;
        } else {
            protected.push(doc.clone());
        }
    }
    if compactable < 2 {
        return budget;
    }
    let fixed = if protected.is_empty() {
        0
    } else {
        let packed = pack_injection_memories(&protected, budget);
        estimate_evidence_tokens(&build_injection_system_prompt(&packed)).min(budget)
    };
    // As more independent exchanges compete for space, give the whole
    // replies a smaller share. Never reserve more than the excerpt cap.
    let free = budget - fixed;
    let whole =
        minimum.max(budget - (free - free.div_ceil(compactable)).min(MAX_SUPPLEMENT_BYTES / 4));
    // Protect the allowance for typed records. Keep original segments in
    // retrieval order, including standalone turns and segments with no
    // excerpt. A short standalone reply is not inherently more relevant.
    if whole < budget && !protected.is_empty() {
        head.sort_by_key(|doc| doc.memory_type == MemoryType::Segment);
    }
    whole
}

#[cfg(test)]
mod tests {
    mod coverage;
    mod dialogue;
    mod duplicates;
    mod inventory;
    mod inventory_growth;
    mod receipt_frame;
    mod recurring;

    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    fn exchange(seq: i32) -> MemoryDocument {
        let user = format!("user: notes {seq}");
        let content = format!("{user}\nassistant: detail");
        let mut doc = MemoryDocument {
            user_id: "owner".into(),
            workspace_id: "ws".into(),
            conversation_id: "garden".into(),
            node_id: format!("node-{seq}"),
            effective_score: 1.0,
            memory_type: MemoryType::Segment,
            ..Default::default()
        };
        doc.metadata.insert("start_sequence".into(), json!(seq));
        doc.metadata.insert("end_sequence".into(), json!(seq + 1));
        doc.metadata.insert(
            "user_turn_spans".into(),
            json!([{"sequence":seq,"start":0,"end":user.len()}]),
        );
        doc.metadata.insert(
            "content_hash".into(),
            json!(hex::encode(Sha256::digest(&content))),
        );
        doc.content = content;
        doc
    }

    fn query() -> SearchInput {
        SearchInput {
            user_id: "owner".into(),
            workspace_id: "ws".into(),
            query: "What did you suggest?".into(),
            include_segments: true,
            ..Default::default()
        }
    }

    #[test]
    fn leave_excerpt_space_only_for_an_independent_matching_activity() {
        let mut input = query();
        input.query = "How often did I attend evening classes?".into();
        input.top_n = 2;
        let mut docs = [exchange(1), exchange(3), exchange(5), exchange(7)];
        for (i, doc) in docs.iter_mut().enumerate() {
            doc.conversation_id = format!("class-{i}");
            let first = "user: I attended evening classes.";
            let text = format!(
                "{first}\nassistant: lengthy class notes {}",
                "some detail ".repeat(23)
            );
            doc.metadata.get_mut("user_turn_spans").unwrap()[0]["end"] = json!(first.len());
            doc.metadata.insert(
                "content_hash".into(),
                json!(hex::encode(Sha256::digest(&text))),
            );
            doc.content = text;
        }
        let head = docs[..2].to_vec();
        let budget = estimate_evidence_tokens(&build_injection_system_prompt(&head)) + 4;
        let whole =
            |docs: &[MemoryDocument]| prepare_primary(&input, &mut head.clone(), docs, budget, 0);
        assert_eq!(whole(&head), budget);
        assert!(whole(&docs) < budget);
        for doc in &mut docs[2..] {
            doc.content.push_str("stale");
        }
        assert_eq!(whole(&docs), budget);
    }

    #[test]
    fn reply_recall_protects_top_hits_and_keeps_a_gap_or_followup_in_the_same_source() {
        for order in [[7, 3, 11, 1, 5], [3, 5, 11, 1, 7]] {
            let mut docs = order.map(exchange);
            let original = docs.clone();
            let cost = estimate_evidence_tokens(&build_injection_system_prompt(&docs[..4]));
            prepare_primary(&query(), &mut docs, &original, cost, 0);
            assert_eq!(docs[..3], original[..3]);
            assert_eq!(docs[3], original[4]);
            assert_eq!(docs[4], original[3]);
            let mut fitting = original.clone();
            prepare_primary(&query(), &mut fitting, &original, cost * 2, 0);
            assert_eq!(fitting, original);
        }
    }

    #[test]
    fn adjacency_never_crosses_a_source_boundary_or_displaces_a_typed_record() {
        for n in 0..6 {
            let mut docs = [3, 5, 11, 1, 7].map(exchange);
            match n {
                0 => docs[4].partition_id = "other".into(),
                1 => docs[4].generation_id = "other".into(),
                2 => {
                    docs[4]
                        .metadata
                        .insert("source_conversation_revision".into(), json!(2));
                }
                3 => docs[3].memory_type = MemoryType::KeyMemory,
                4 => docs[4].content.push_str(" edited"),
                _ => docs[2].conversation_id = "another".into(),
            }
            let original = docs.clone();
            keep_reply_context(&query(), &mut docs);
            assert_eq!(docs, original);
        }
    }
}
