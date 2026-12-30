//! Only the workspace-verified, message-for-message projection is visible to
//! the production evidence reader. Dataset references are joined afterwards.
use super::*;
use memstation_service::{
    EvidenceOptions, SourceContextReader, SourceContextTurn, memory::pack_evidence,
};

type Packet = (String, Vec<MemoryDocument>, HashMap<String, String>);

/// Preserve the planner input and any follow-up results before spending the
/// remaining reader bytes. No deferred turn can change an earlier label.
pub(crate) struct EvidenceDraft {
    pub(crate) packet: Packet,
    radius: usize,
    budget: usize,
    pending: Vec<MemoryDocument>,
}

impl EvidenceDraft {
    pub(crate) fn new(packet: Packet, budget: usize, radius: usize) -> Self {
        Self {
            packet,
            budget,
            radius,
            pending: Vec::new(),
        }
    }

    fn protect(
        &mut self,
        docs: &[MemoryDocument],
        required: &[MemoryDocument],
        turns: Vec<MemoryDocument>,
    ) -> Vec<MemoryDocument> {
        if turns.is_empty() {
            return turns;
        }
        // Preserve all turns admitted by the shared evidence policy and
        // reserve the leading citation's immediate dialogue for the reader.
        let opts = EvidenceOptions {
            required_ids: required.iter().map(|d| d.id.clone()).collect(),
            max_bytes: self.budget,
            max_estimated_tokens: 0,
            ..Default::default()
        };
        let admitted: HashSet<_> = pack_evidence(docs, &turns, &opts)
            .into_iter()
            .filter(|d| d.metadata.get("source_context") == Some(&Value::Bool(true)))
            .map(|d| d.id)
            .collect();
        let leading = turns
            .iter()
            .find(|d| d.metadata.get("source_anchor") == Some(&Value::Bool(true)))
            .map(|d| {
                (
                    d.conversation_id.clone(),
                    d.metadata["start_sequence"].as_i64(),
                )
            });
        let (priority, pending): (Vec<_>, Vec<_>) =
            turns.into_iter().partition(|d| admitted.contains(&d.id));
        if let Some((window, Some(seq))) = leading {
            self.pending.extend(pending.into_iter().filter(|d| {
                d.conversation_id == window
                    && d.metadata["start_sequence"]
                        .as_i64()
                        .is_some_and(|n| n.abs_diff(seq) <= self.radius as u64)
            }));
        }
        priority
    }

    pub(crate) fn finish(
        mut self,
        sources: &Sources,
        scope: &Scope,
        query: &str,
    ) -> Result<Packet> {
        if self.radius > 0 && sources.scope.as_ref() != Some(scope) {
            bail!("retrieval session scope changed during evidence admission");
        }
        if self.radius == 0 || self.packet.0.len() >= self.budget {
            return Ok(self.packet);
        }
        let input = SearchInput {
            user_id: scope.user_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            generation_id: sources.generation.clone(),
            include_segments: true,
            query: query.into(),
            ..Default::default()
        };
        let shown: HashSet<_> = self
            .packet
            .1
            .iter()
            .filter(|d| d.memory_type == MemoryType::Segment)
            .flat_map(|d| d.source_refs.iter().map(|r| r.message_id.as_str()))
            .collect();
        self.pending.retain(|d| {
            d.source_refs
                .iter()
                .all(|r| !shown.contains(r.message_id.as_str()))
        });
        append_pipeline_context_evidence(&mut self.packet, &self.pending, self.budget);
        let used = self.packet.0.len();
        let limit = self.budget.min(used.saturating_add(used / 5));
        if used < limit {
            let groups =
                MemoryEngine::linked_source_groups(&input, &self.packet.1, &sources.windows)?;
            append_pipeline_context_groups(
                &mut self.packet,
                groups.iter().map(Vec::as_slice),
                limit,
            );
        }
        Ok(self.packet)
    }
}

struct Neighbors<'a> {
    scope: &'a Scope,
    windows: &'a HashMap<String, Vec<SourceContextTurn>>,
    shown: HashSet<&'a str>,
}

#[async_trait]
impl SourceContextReader for Neighbors<'_> {
    async fn read_turns(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        sequences: &[i32],
        radius: usize,
    ) -> DomainResult<Vec<SourceContextTurn>> {
        if self.scope.user_id != user_id || self.scope.workspace_id != workspace_id || radius > 2 {
            return Err(DomainError::AccessDenied);
        }
        let turns = self
            .windows
            .get(conversation_id)
            .ok_or(DomainError::AccessDenied)?;
        if sequences
            .iter()
            .any(|&seq| seq < 1 || seq as usize > turns.len())
        {
            return Err(DomainError::MemoryTaskObsolete);
        }
        Ok(turns
            .iter()
            .filter(|t| {
                sequences
                    .iter()
                    .any(|s| s.abs_diff(t.sequence_num) as usize <= radius)
                    && t.refs
                        .iter()
                        .all(|r| !self.shown.contains(r.message_id.as_str()))
            })
            .cloned()
            .collect())
    }
}

impl Sources {
    async fn source_turns(
        &self,
        scope: &Scope,
        docs: &[MemoryDocument],
        radius: usize,
        max_anchors: usize,
        shown: HashSet<&str>,
    ) -> Result<Vec<MemoryDocument>> {
        let input = SearchInput {
            user_id: scope.user_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            generation_id: self.generation.clone(),
            // This separately authorized projection follows candidate
            // retrieval, including explicitly hydrated derived records.
            include_segments: true,
            ..Default::default()
        };
        let projection = Neighbors {
            scope,
            windows: &self.windows,
            shown,
        };
        Ok(
            MemoryEngine::verified_source_turns(&input, docs, radius, max_anchors, &projection)
                .await?,
        )
    }

    pub async fn evidence(
        &self,
        scope: &Scope,
        docs: &[MemoryDocument],
        budget: usize,
        radius: usize,
    ) -> Result<EvidenceDraft> {
        self.check(scope, docs)?;
        let mut primary = pack_pipeline_context_evidence(docs, budget);
        let mut draft = EvidenceDraft::new(Default::default(), budget, radius);
        if radius == 0 || docs.is_empty() {
            draft.packet = primary;
            return Ok(draft);
        }
        let shown = primary
            .1
            .iter()
            .filter(|d| d.memory_type == MemoryType::Segment)
            .flat_map(|d| d.source_refs.iter().map(|r| r.message_id.as_str()))
            .collect();
        let turns = self
            .source_turns(scope, docs, radius, (budget / 1_000).clamp(16, 48), shown)
            .await?;
        // Charge only the opaque lines that reach this reader. Keep the
        // admitted records, their original bytes and their labels intact.
        let turns = draft.protect(docs, &primary.1, turns);
        append_pipeline_context_evidence(&mut primary, &turns, budget);
        draft.packet = primary;
        Ok(draft)
    }

    pub async fn evidence_with_followup(
        &self,
        scope: &Scope,
        pass1_pool: &[MemoryDocument],
        mut draft: EvidenceDraft,
        followup_lists: &[Vec<MemoryDocument>],
    ) -> Result<EvidenceDraft> {
        let (budget, radius) = (draft.budget, draft.radius);
        let (p1_text, p1_selected, _) = &draft.packet;
        self.check(scope, pass1_pool)?;
        for list in followup_lists {
            self.check(scope, list)?;
        }

        let mut seen_ids: HashSet<String> = p1_selected.iter().map(|d| d.id.clone()).collect();
        let shown_msgs_owned: HashSet<String> = p1_selected
            .iter()
            .filter(|d| d.memory_type == MemoryType::Segment)
            .flat_map(|d| d.source_refs.iter().map(|r| r.message_id.clone()))
            .collect();

        // Round-robin interleave across follow-up queries so neither sub-query starves the other.
        let max_len = followup_lists.iter().map(Vec::len).max().unwrap_or(0);
        let mut novel_followups = Vec::new();
        for idx in 0..max_len {
            for list in followup_lists {
                let Some(doc) = list.get(idx) else {
                    continue;
                };
                if doc.id.is_empty() || seen_ids.contains(&doc.id) {
                    continue;
                }
                if doc.memory_type == MemoryType::Segment
                    && !doc.source_refs.is_empty()
                    && doc
                        .source_refs
                        .iter()
                        .all(|r| shown_msgs_owned.contains(&r.message_id))
                {
                    continue;
                }
                seen_ids.insert(doc.id.clone());
                novel_followups.push(doc.clone());
            }
        }

        if novel_followups.is_empty() {
            return Ok(draft);
        }

        let has_derived = pass1_pool
            .iter()
            .chain(novel_followups.iter())
            .any(|d| d.memory_type != MemoryType::Segment);

        if !has_derived {
            // Segment-only (`raw`) mode: preserve Pass-1 verbatim records at the front and fill up to `budget`.
            let mut all_seg_msgs = shown_msgs_owned;
            for d in &novel_followups {
                for r in &d.source_refs {
                    all_seg_msgs.insert(r.message_id.clone());
                }
            }
            let mut extra_turns = Vec::new();
            if radius > 0 {
                let shown: HashSet<&str> = all_seg_msgs.iter().map(String::as_str).collect();
                extra_turns = self
                    .source_turns(
                        scope,
                        &novel_followups,
                        radius,
                        novel_followups.len().max(16),
                        shown,
                    )
                    .await?;
            }
            let turns = draft.protect(&novel_followups, &novel_followups, extra_turns);
            append_pipeline_context_evidence(&mut draft.packet, &novel_followups, budget);
            append_pipeline_context_evidence(&mut draft.packet, &turns, budget);
            return Ok(draft);
        }

        // Mixed/derived mode: lock 100% of Pass-1 (`p1_selected`) at the front and append a bounded
        // gap-completion suffix of concise derived records + verified turns scaled to `budget`.
        let extra_budget = if budget > 16_000 {
            (budget - 16_000).min(8_000)
        } else {
            1_250
        };
        let max_tier_b = if budget > 16_000 { 10 } else { 4 };
        let cap = p1_text.len().saturating_add(extra_budget).min(budget);
        let mut tier_b = Vec::new();
        let mut tier_d = Vec::new();
        for doc in novel_followups {
            if tier_b.len() < max_tier_b
                && (doc.memory_type != MemoryType::Segment || doc.content.len() <= 600)
            {
                tier_b.push(doc);
            } else {
                tier_d.push(doc);
            }
        }

        let mut tier_c = Vec::new();
        if radius > 0 && !tier_b.is_empty() {
            let mut shown_with_b = shown_msgs_owned;
            for d in &tier_b {
                if d.memory_type == MemoryType::Segment {
                    for r in &d.source_refs {
                        shown_with_b.insert(r.message_id.clone());
                    }
                }
            }
            let shown: HashSet<&str> = shown_with_b.iter().map(String::as_str).collect();
            tier_c = self
                .source_turns(scope, &tier_b, radius, max_tier_b, shown)
                .await?;
        }

        let turns = draft.protect(&tier_b, &tier_b, tier_c);
        draft.budget = cap;
        for tier in [&tier_b, &turns, &tier_d] {
            append_pipeline_context_evidence(&mut draft.packet, tier, cap);
        }
        Ok(draft)
    }
}
