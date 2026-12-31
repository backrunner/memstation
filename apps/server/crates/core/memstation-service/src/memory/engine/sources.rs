//! Verify original messages once for both the gateway and scoped evidence readers.

use super::{MemoryEngine, in_workspace_scope};
use crate::memory::evidence::{
    EvidenceDiagnostics, EvidenceOptions, EvidencePacket, build_evidence_system_prompt,
    measure_evidence_coverage, pack_evidence,
};
use crate::memory::timeline::{SourceKey, source_key};
use crate::ports::{SourceContextReader, SourceContextTurn};
use memstation_domain::{DomainError, DomainResult, MemoryDocument, MemoryType, SearchInput};
use serde_json::{Value, json};
use std::collections::HashSet;

fn includes_originals(input: &SearchInput) -> bool {
    input.include_segments
        && (input.memory_types.is_empty() || input.memory_types.contains(&MemoryType::Segment))
}

/// Current-turn readers can check source identity and revision. They cannot
/// establish historical visibility or attributes of adjacent turns.
pub(in crate::memory) fn can_expand_originals(input: &SearchInput) -> bool {
    includes_originals(input)
        && input.as_of.is_none()
        && input.known_at.is_none()
        && input.date_from.is_none()
        && input.date_to.is_none()
        && input.time_tiers.is_empty()
        && input.subject_actor_ids.is_empty()
        && input.topics.is_empty()
        && input.categories.is_empty()
}

impl MemoryEngine {
    /// Hydrates optional original conversation turns around evidence anchors and packs
    /// everything cleanly within byte and estimated token budgets.
    pub async fn prepare_evidence(
        &self,
        input: &SearchInput,
        docs: &[MemoryDocument],
        opts: &EvidenceOptions,
    ) -> DomainResult<EvidencePacket> {
        let (source_docs, diagnostics) = Self::hydrate_sources(
            input,
            docs,
            opts.neighbor_turns,
            opts.max_anchors,
            self.sources.as_deref(),
        )
        .await?;
        let mut packet = EvidencePacket {
            diagnostics,
            ..Default::default()
        };
        packet.memories = pack_evidence(docs, &source_docs, opts);
        if !opts.required_ids.is_empty() {
            packet.diagnostics.core = Some(measure_evidence_coverage(
                &opts.required_ids,
                &packet.memories,
            ));
        }
        for doc in &packet.memories {
            if doc.metadata.get("source_context") == Some(&Value::Bool(true)) {
                packet.diagnostics.packed_source_turns += 1;
                if doc.metadata.get("source_anchor") == Some(&Value::Bool(true)) {
                    packet.diagnostics.packed_anchor_turns += 1;
                }
            }
        }
        if !packet.memories.is_empty() {
            packet.text = build_evidence_system_prompt(&packet.memories);
        }
        for (i, doc) in packet.memories.iter().enumerate() {
            packet
                .source_ids
                .insert(format!("memory-{}", i + 1), doc.id.clone());
        }
        Ok(packet)
    }

    /// Resolve anchor-first turns in a caller-owned, authorized projection.
    /// The caller charges the final rendering against its own budget. Fail
    /// the projection if any source could not be verified.
    pub async fn verified_source_turns(
        input: &SearchInput,
        docs: &[MemoryDocument],
        neighbor_turns: usize,
        max_anchors: usize,
        reader: &dyn SourceContextReader,
    ) -> DomainResult<Vec<MemoryDocument>> {
        let (turns, diagnostics) =
            Self::hydrate_sources(input, docs, neighbor_turns, max_anchors, Some(reader)).await?;
        if diagnostics.unavailable != 0 {
            return Err(DomainError::MemoryTaskObsolete);
        }
        Ok(turns)
    }

    async fn hydrate_sources(
        input: &SearchInput,
        docs: &[MemoryDocument],
        neighbor_turns: usize,
        max_anchors: usize,
        reader: Option<&dyn SourceContextReader>,
    ) -> DomainResult<(Vec<MemoryDocument>, EvidenceDiagnostics)> {
        if neighbor_turns > 2 {
            return Err(DomainError::Validation(
                "source radius exceeds two turns".into(),
            ));
        }
        if docs.iter().any(|doc| {
            input.user_id.trim().is_empty()
                || input.workspace_id.trim().is_empty()
                || !in_workspace_scope(doc, &input.user_id, &input.workspace_id)
                || (doc.memory_type == MemoryType::Segment && !includes_originals(input))
                || doc
                    .source_refs
                    .iter()
                    .any(|r| r.workspace_id != input.workspace_id)
                || (doc.memory_type != MemoryType::KeyMemory
                    && (input.generation_id.trim().is_empty()
                        || doc.generation_id != input.generation_id))
        }) {
            return Err(DomainError::AccessDenied);
        }
        let mut diagnostics = EvidenceDiagnostics::default();
        let mut source_docs: Vec<MemoryDocument> = Vec::new();

        if let Some(reader) = reader.filter(|_| can_expand_originals(input)) {
            let max_anchors = if max_anchors == 0 { 16 } else { max_anchors };
            // Preserve first anchor rank when several conversations compete
            // for the same space. A hash map's iteration order is randomized.
            let mut conv_seqs: Vec<(SourceKey<'_>, Vec<i32>)> = Vec::new();
            let mut anchor_count = 0usize;

            for doc in docs {
                if anchor_count >= max_anchors {
                    break;
                }
                // A profile can be shown but cannot authorize a conversation read.
                if doc.memory_type == MemoryType::KeyMemory || doc.conversation_id.is_empty() {
                    continue;
                }
                let seqs = source_anchor_sequences(doc);
                if seqs.is_empty() {
                    continue;
                }
                anchor_count += 1;
                let source = source_key(doc);
                if let Some((_, group)) = conv_seqs.iter_mut().find(|(key, _)| *key == source) {
                    group.extend(seqs);
                } else {
                    conv_seqs.push((source, seqs));
                }
            }
            diagnostics.anchors = anchor_count;

            // A reader addresses a conversation by user, workspace and
            // conversation ID. Skip ambiguous revisions instead of guessing
            // which source owns an otherwise identical sequence number.
            for (source, mut seqs) in conv_seqs {
                let conv_id = source.conversation;
                if !source.partition.is_empty()
                    || source.generation.is_empty()
                    || source.revision.is_none_or(|v| v <= 0)
                    || docs.iter().any(|doc| {
                        doc.memory_type != MemoryType::KeyMemory
                            && doc.conversation_id == conv_id
                            && source_key(doc) != source
                    })
                {
                    diagnostics.unavailable += 1;
                    continue;
                }
                seqs.sort_unstable();
                seqs.dedup();
                match reader
                    .read_turns(
                        &input.user_id,
                        &input.workspace_id,
                        conv_id,
                        &seqs,
                        neighbor_turns,
                    )
                    .await
                {
                    Ok(turns) => {
                        let mut seen = HashSet::new();
                        for turn in turns {
                            if !matches_source(input, source, &turn)
                                || !seen.insert(turn.sequence_num)
                                || !seqs.iter().any(|seq| {
                                    seq.abs_diff(turn.sequence_num) as usize <= neighbor_turns
                                })
                            {
                                diagnostics.unavailable += 1;
                                continue;
                            }
                            let anchor = seqs.binary_search(&turn.sequence_num).is_ok();
                            source_docs.push(source_document(input, source, turn, anchor));
                        }
                    }
                    Err(_) => {
                        diagnostics.unavailable += 1;
                    }
                }
            }
            // Anchors precede neighboring context turns so a neighbor cannot crowd out a direct citation.
            source_docs.sort_by(|a, b| {
                let aa = a.metadata.get("source_anchor") == Some(&Value::Bool(true));
                let ba = b.metadata.get("source_anchor") == Some(&Value::Bool(true));
                ba.cmp(&aa)
            });
        } else {
            diagnostics.sources_disabled = true;
        }

        diagnostics.source_turns = source_docs.len();
        Ok((source_docs, diagnostics))
    }
}

/// A reference to a partial message cannot authenticate the full text. The
/// caller owns the authorized raw projection with the exact source bytes.
pub(super) fn matches_source(
    input: &SearchInput,
    source: SourceKey<'_>,
    turn: &SourceContextTurn,
) -> bool {
    let Some(first) = turn.refs.first() else {
        return false;
    };
    turn.conversation_id == source.conversation
        && turn.sequence_num > 0
        && !turn.role.trim().is_empty()
        && turn
            .text
            .strip_prefix(&turn.role)
            .and_then(|s| s.strip_prefix(": "))
            .is_some_and(|s| !s.trim().is_empty())
        && turn
            .metadata
            .get("source_conversation_revision")
            .and_then(Value::as_i64)
            == source.revision
        && !first.message_id.trim().is_empty()
        && first.revision > 0
        && turn.refs.iter().enumerate().all(|(part, r)| {
            r.workspace_id == input.workspace_id
                && r.message_id == first.message_id
                && r.revision == first.revision
                && usize::try_from(r.part_index) == Ok(part)
                && r.span.is_none()
        })
}

pub(super) fn source_document(
    input: &SearchInput,
    source: SourceKey<'_>,
    turn: SourceContextTurn,
    anchor: bool,
) -> MemoryDocument {
    let mut meta = turn.metadata;
    if let Some(revision) = source.revision {
        meta.insert("source_conversation_revision".into(), json!(revision));
    }
    meta.insert("source_context".into(), Value::Bool(true));
    meta.insert("source_anchor".into(), Value::Bool(anchor));
    meta.insert("start_sequence".into(), json!(turn.sequence_num));
    meta.insert("end_sequence".into(), json!(turn.sequence_num));
    if !turn.speaker.is_empty() {
        meta.insert("speaker".into(), Value::String(turn.speaker));
    }
    if !turn.role.is_empty() {
        meta.insert("role".into(), Value::String(turn.role));
    }
    MemoryDocument {
        id: format!("turn:{}:{}", turn.conversation_id, turn.sequence_num),
        node_id: format!("turn:{}:{}", turn.conversation_id, turn.sequence_num),
        user_id: input.user_id.clone(),
        workspace_id: input.workspace_id.clone(),
        generation_id: source.generation.into(),
        partition_id: source.partition.into(),
        conversation_id: turn.conversation_id,
        memory_type: MemoryType::Segment,
        content: turn.text,
        source_refs: turn.refs,
        metadata: meta,
        ..Default::default()
    }
}

fn source_anchor_sequences(doc: &MemoryDocument) -> Vec<i32> {
    let mut out = Vec::new();
    let sequence = |v: &Value| i32::try_from(v.as_u64()?).ok();
    if let Some(start) = doc.metadata.get("start_sequence").and_then(sequence) {
        out.push(start);
        if let Some(end) = doc.metadata.get("end_sequence").and_then(sequence)
            && end > start
        {
            out.push(end);
        }
    }
    if let Some(Value::Array(quotes)) = doc.metadata.get("source_quotes") {
        for q in quotes {
            if let Some(seq) = q.get("sequence_num").and_then(sequence) {
                out.push(seq);
                if out.len() == 32 {
                    break;
                }
            }
        }
    }
    out
}
