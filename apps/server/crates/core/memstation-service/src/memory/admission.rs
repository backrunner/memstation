//! Budget full exchanges and original statements together. Ranking still
//! chooses candidates. Only the view of an authorized source changes here.

use std::collections::HashSet;

use chrono::NaiveDate;
use memstation_domain::{DomainResult, MemoryDocument, MemoryType, SearchInput};

use super::engine::MemoryEngine;
use super::evidence::{
    EvidenceOptions, build_evidence_system_prompt, build_injection_system_prompt,
    estimate_evidence_tokens, injection_eligible, pack_evidence, pack_injection_memories,
};
use super::timeline::source_key;
use super::user_turns::{
    ExcerptPool, MAX_SUPPLEMENT_BYTES, QuotePlan, Selection, can_quote, supplement_injection,
    verified_spans,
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
}

impl Context<'_> {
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
            quotes,
            guidance,
            primary_tokens: bytes.div_ceil(4).max(2 * words),
            supplement_tokens: extra_bytes.div_ceil(4).max(2 * extra_words),
        }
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
        let (records, text) = if self.evidence {
            let mut opts = limits(allowance);
            opts.required_ids = core.iter().map(|doc| doc.id.clone()).collect();
            let records = pack_evidence(pool, sources, &opts);
            let text = build_evidence_system_prompt(&records);
            (records, text)
        } else {
            let records = pack_injection_memories(pool, allowance);
            let text = build_injection_system_prompt(&records);
            (records, text)
        };
        if !records.starts_with(core) {
            return false;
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
        let text = if self.evidence {
            build_evidence_system_prompt(&records)
        } else {
            build_injection_system_prompt(&records)
        };
        let next = self.render(records, text, tokens, QuotePlan::Retain(&current.quotes));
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
        let target = prepare_primary(self.pool.input, head, self.pool.candidates, tokens)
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
        mut candidates: Vec<MemoryDocument>,
        mut head: Vec<MemoryDocument>,
        requested: i32,
        inject_context: bool,
    ) -> DomainResult<(Vec<MemoryDocument>, String)> {
        let default = EvidenceOptions::default().max_estimated_tokens;
        let budget = if requested > 0 {
            requested as usize
        } else {
            default
        };
        let grow =
            inject_context && budget > default && candidates.iter().any(|d| can_quote(input, d));
        let mut size = if grow { default } else { budget };
        let mut expanded_head = if grow { head.clone() } else { Vec::new() };
        let whole = if inject_context {
            prepare_primary(input, &mut head, &candidates, size)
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
        if !recall_reply {
            context.omit_competing_exchanges(&mut window, size, 0);
        }
        let mut remaining = input.top_n;
        // Doubling gives each larger window the same protected prefix of
        // decisions as a smaller one, without repeating retrieval or hydration.
        while size < budget {
            let protected = window.records.len();
            size = size.saturating_mul(2).min(budget);
            context.expand(&mut window, &mut expanded_head, &tail, &sources, size);
            context.complete_dialogues(&mut window, size, &mut remaining);
            if !recall_reply {
                context.omit_competing_exchanges(&mut window, size, protected);
            }
        }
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
fn refers_to_reply(query: &str) -> bool {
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

/// Account for matching receipts and activities before spending a nearly full
/// window on replies. Always retain intact exchanges for reply recall.
pub(super) fn prepare_primary(
    input: &SearchInput,
    head: &mut [MemoryDocument],
    candidates: &[MemoryDocument],
    budget: usize,
) -> usize {
    if !input.include_segments || input.query.trim().is_empty() || head.len() < 2 {
        return budget;
    }

    let max_bytes = budget.saturating_mul(4);
    if head.iter().map(|doc| doc.content.len()).sum::<usize>() <= max_bytes
        && let Some(spare) = budget.checked_sub(estimate_evidence_tokens(
            &build_injection_system_prompt(head),
        ))
        && (spare >= MAX_SUPPLEMENT_BYTES / 4
            || refers_to_reply(&input.query)
            || !super::receipts::need_space(input, head, candidates, spare))
    {
        return budget;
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
    let whole = budget - (free - free.div_ceil(compactable)).min(MAX_SUPPLEMENT_BYTES / 4);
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
            |docs: &[MemoryDocument]| prepare_primary(&input, &mut head.clone(), docs, budget);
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
            prepare_primary(&query(), &mut docs, &original, cost);
            assert_eq!(docs[..3], original[..3]);
            assert_eq!(docs[3], original[4]);
            assert_eq!(docs[4], original[3]);
            let mut fitting = original.clone();
            prepare_primary(&query(), &mut fitting, &original, cost * 2);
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
