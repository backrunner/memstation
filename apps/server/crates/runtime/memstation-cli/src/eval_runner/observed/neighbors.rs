//! Only the workspace-verified, message-for-message projection is visible to
//! the production evidence reader. Dataset references are joined afterwards.
use super::*;
use memstation_service::{EvidenceOptions, SourceContextReader, SourceContextTurn};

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
    pub async fn evidence(
        &self,
        scope: &Scope,
        docs: &[MemoryDocument],
        budget: usize,
        radius: usize,
    ) -> Result<(String, Vec<MemoryDocument>, HashMap<String, String>)> {
        self.check(scope, docs)?;
        let primary = pack_pipeline_context_evidence(docs, budget);
        if radius == 0 || docs.is_empty() {
            return Ok(primary);
        }
        let shown = primary
            .1
            .iter()
            .filter(|d| d.memory_type == MemoryType::Segment)
            .flat_map(|d| d.source_refs.iter().map(|r| r.message_id.as_str()))
            .collect();
        let projection = Neighbors {
            scope,
            windows: &self.windows,
            shown,
        };
        let input = SearchInput {
            user_id: scope.user_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            ..Default::default()
        };
        let options = EvidenceOptions {
            neighbor_turns: radius,
            max_bytes: budget,
            max_estimated_tokens: 0,
            max_anchors: (budget / 1_000).clamp(16, 48),
            required_ids: primary.1.iter().map(|d| d.id.clone()).collect(),
        };
        let packet =
            MemoryEngine::prepare_evidence_from_reader(&input, docs, &options, &projection).await?;
        if packet.diagnostics.unavailable != 0 {
            bail!("source projection failed to verify a retrieved anchor");
        }
        // Keep every admitted primary record intact. Only use the original
        // spare bytes for verified turns. Render opaque labels after admission.
        let mut combined = primary.1;
        combined.extend(
            packet
                .memories
                .into_iter()
                .filter(|d| d.metadata.get("source_context") == Some(&Value::Bool(true))),
        );
        Ok(pack_pipeline_context_evidence(&combined, budget))
    }

    pub async fn evidence_with_followup(
        &self,
        scope: &Scope,
        pass1_pool: &[MemoryDocument],
        (p1_text, p1_selected): (&str, Vec<MemoryDocument>),
        followup_lists: &[Vec<MemoryDocument>],
        budget: usize,
        radius: usize,
    ) -> Result<(String, Vec<MemoryDocument>, HashMap<String, String>)> {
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
            return Ok(pack_pipeline_context_evidence(&p1_selected, budget));
        }

        let has_derived = pass1_pool
            .iter()
            .chain(novel_followups.iter())
            .any(|d| d.memory_type != MemoryType::Segment);

        if !has_derived {
            // Segment-only (`raw`) mode: preserve Pass-1 verbatim records at the front and fill up to `budget`.
            let mut combined = p1_selected;
            let mut all_seg_msgs = shown_msgs_owned;
            for d in &novel_followups {
                for r in &d.source_refs {
                    all_seg_msgs.insert(r.message_id.clone());
                }
            }
            let mut extra_turns = Vec::new();
            if radius > 0 {
                let shown: HashSet<&str> = all_seg_msgs.iter().map(String::as_str).collect();
                let projection = Neighbors {
                    scope,
                    windows: &self.windows,
                    shown,
                };
                let input = SearchInput {
                    user_id: scope.user_id.clone(),
                    workspace_id: scope.workspace_id.clone(),
                    ..Default::default()
                };
                let options = EvidenceOptions {
                    neighbor_turns: radius,
                    max_bytes: budget,
                    max_estimated_tokens: 0,
                    max_anchors: novel_followups.len().max(16),
                    required_ids: novel_followups.iter().map(|d| d.id.clone()).collect(),
                };
                let packet = MemoryEngine::prepare_evidence_from_reader(
                    &input,
                    &novel_followups,
                    &options,
                    &projection,
                )
                .await?;
                if packet.diagnostics.unavailable != 0 {
                    bail!("source projection failed to verify a retrieved anchor");
                }
                extra_turns.extend(
                    packet
                        .memories
                        .into_iter()
                        .filter(|d| d.metadata.get("source_context") == Some(&Value::Bool(true))),
                );
            }
            combined.extend(novel_followups);
            combined.extend(extra_turns);
            return Ok(pack_pipeline_context_evidence(&combined, budget));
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
            let projection = Neighbors {
                scope,
                windows: &self.windows,
                shown,
            };
            let input = SearchInput {
                user_id: scope.user_id.clone(),
                workspace_id: scope.workspace_id.clone(),
                ..Default::default()
            };
            let options = EvidenceOptions {
                neighbor_turns: radius,
                max_bytes: budget,
                max_estimated_tokens: 0,
                max_anchors: max_tier_b,
                required_ids: tier_b.iter().map(|d| d.id.clone()).collect(),
            };
            let packet =
                MemoryEngine::prepare_evidence_from_reader(&input, &tier_b, &options, &projection)
                    .await?;
            if packet.diagnostics.unavailable != 0 {
                bail!("source projection failed to verify a retrieved anchor");
            }
            tier_c.extend(
                packet
                    .memories
                    .into_iter()
                    .filter(|d| d.metadata.get("source_context") == Some(&Value::Bool(true))),
            );
        }

        let mut combined = p1_selected;
        combined.extend(tier_b);
        combined.extend(tier_c);
        combined.extend(tier_d);
        Ok(pack_pipeline_context_evidence(&combined, cap))
    }
}
