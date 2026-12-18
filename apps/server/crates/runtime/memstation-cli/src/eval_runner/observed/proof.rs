//! Verify the contiguous ingestion stream, then compare exact messages and raw segment ranges.
use super::*;
use memstation_domain::EventAcceptance;

#[derive(Deserialize)]
pub(super) struct Snapshot {
    pub latest_snapshot: MemorySourceSnapshot,
}
#[derive(Deserialize)]
pub(super) struct View {
    pub conversation_id: String,
    pub generation_id: String,
    pub documents: Vec<MemoryDocument>,
}

pub(super) fn accept(
    batch: &IngestBatch,
    receipt: IngestionReceipt,
    stage: &mut PipelineStage,
    accepted: &mut Vec<EventAcceptance>,
) -> Result<()> {
    if receipt.id.is_empty()
        || receipt.stream_id.is_empty()
        || receipt.workspace_id != stage.workspace_id
        || !receipt.partition_id.is_empty()
        || receipt.dead_letter
        || !matches!(
            receipt.status.as_str(),
            "accepted" | "processing" | "complete"
        )
        || stage.receipt_ids.contains(&receipt.id)
        || (!stage.stream_id.is_empty() && stage.stream_id != receipt.stream_id)
        || receipt.events.len() != batch.events.len()
        || receipt.accepted_sequence != (accepted.len() + batch.events.len()) as i64
    {
        bail!("incomplete or out-of-scope event batch");
    }
    let mut messages: HashSet<_> = accepted.iter().map(|a| a.message_id.clone()).collect();
    for (event, a) in batch.events.iter().zip(receipt.events) {
        if a.event_id != event.event_id
            || a.message_id.is_empty()
            || a.conversation_id.is_empty()
            || a.status != "accepted"
            || a.sequence != accepted.len() as i64 + 1
            || !messages.insert(a.message_id.clone())
        {
            bail!("event receipt identity or order mismatch");
        }
        if stage.window_ids.last() != Some(&a.conversation_id) {
            if stage.window_ids.contains(&a.conversation_id) {
                bail!("non-contiguous history window");
            }
            stage.window_ids.push(a.conversation_id.clone());
        }
        accepted.push(a);
    }
    stage.stream_id = receipt.stream_id;
    stage.receipt_ids.push(receipt.id);
    Ok(())
}

pub(super) fn fingerprint(doc: &MemoryDocument) -> Result<String> {
    Ok(sha256_hex(&serde_json::to_vec(&(
        &doc.id,
        &doc.node_id,
        &doc.conversation_id,
        &doc.generation_id,
        doc.revision,
        &doc.memory_type,
        &doc.status,
        &doc.content,
        &doc.source_refs,
        doc.metadata.get("start_sequence"),
        doc.metadata.get("end_sequence"),
        doc.metadata.get("source_conversation_revision"),
        doc.metadata.get("source_quotes"),
    ))?))
}

pub(super) struct Expected<'a> {
    pub window: &'a str,
    pub scope: &'a Scope,
    pub stage: &'a PipelineStage,
    pub session: &'a PipelineSession,
    pub accepted: &'a [EventAcceptance],
}

impl Expected<'_> {
    pub fn verify(
        &self,
        conv: &ConversationRecord,
        snapshot: &MemorySourceSnapshot,
        view: &View,
        sources: &mut Sources,
    ) -> Result<String> {
        let scope = self.scope;
        let finished = |status: &str| matches!(status, "completed" | "skipped" | "deferred");
        if sources.scope.as_ref().is_some_and(|s| s != scope)
            || sources.windows.contains_key(self.window)
            || self.accepted.is_empty()
            || conv.conversation_id != self.window
            || conv.user_id != scope.user_id
            || conv.workspace_id != scope.workspace_id
            || conv.agent_id != scope.agent_id
            || conv.revision < 1
            || conv.messages.len() != self.accepted.len()
            || !matches!(conv.finalize_status.as_str(), "ended" | "timeout")
            || !finished(&conv.summary_status)
            || !finished(&conv.analysis_status)
            || snapshot.conversation_id != self.window
            || snapshot.workspace_id != scope.workspace_id
            || snapshot.user_id != scope.user_id
            || !snapshot.partition_id.is_empty()
            || snapshot.content_status != "active"
            || snapshot.source_hash.is_empty()
            || snapshot.messages != conv.messages
            || snapshot.message_count != conv.messages.len() as i32
            || view.conversation_id != self.window
            || view.generation_id != self.stage.generation_id
        {
            bail!("conversation, source snapshot or generation mismatch");
        }
        let mut turns = Vec::new();
        for (msg, event) in conv.messages.iter().zip(self.accepted) {
            let turn = self
                .session
                .turns
                .get((event.sequence - 1) as usize)
                .context("unknown history position")?;
            let src = msg.source.as_ref().context("missing message provenance")?;
            let key = (turn.role.clone(), turn.speaker.clone());
            if src.message_id != event.message_id
                || src.occurred_at != self.session.at.to_rfc3339()
                || src.speaker_actor_id.is_empty()
                || msg.role.as_str() != turn.role
                || msg.text != turn.rendered_text
                || !msg.blocks.is_empty()
                || !msg.tool_calls.is_empty()
                || !msg.tool_results.is_empty()
                || sources
                    .speakers
                    .iter()
                    .any(|(k, v)| k != &key && v == &src.speaker_actor_id)
                || sources
                    .speakers
                    .insert(key, src.speaker_actor_id.clone())
                    .is_some_and(|prior| prior != src.speaker_actor_id)
            {
                bail!("raw transcript or speaker mismatch");
            }
            turns.push(turn);
        }

        let mut covered = vec![false; turns.len()];
        let mut segments = Vec::new();
        for doc in &view.documents {
            if doc.user_id != scope.user_id
                || doc.workspace_id != scope.workspace_id
                || doc.conversation_id != self.window
                || doc.generation_id != view.generation_id
                || !doc.partition_id.is_empty()
            {
                bail!("out-of-scope memory readback");
            }
            if doc
                .metadata
                .get("source_conversation_revision")
                .and_then(Value::as_i64)
                != Some(conv.revision)
            {
                bail!("indexed document does not match the source revision");
            }
            let hash = fingerprint(doc)?;
            segments.push(hash.clone());
            if sources.documents.insert(doc.id.clone(), hash).is_some() {
                bail!("duplicate indexed document");
            }
            if doc.memory_type != MemoryType::Segment {
                continue;
            }
            let sequence = |field: &str| {
                doc.metadata
                    .get(field)
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .context("invalid segment range")
            };
            let start = sequence("start_sequence")?
                .checked_sub(1)
                .context("invalid segment start")?;
            let end = sequence("end_sequence")?;
            let slice = turns
                .get(start..end)
                .filter(|s| !s.is_empty())
                .context("segment outside window")?;
            let text = slice
                .iter()
                .map(|t| format!("{}: {}", t.role, t.rendered_text.trim()))
                .collect::<Vec<_>>()
                .join("\n");
            if doc.id.is_empty()
                || doc.node_id.is_empty()
                || doc.status != "active"
                || doc.content != text
                || doc.source_refs.len() != slice.len()
                || doc
                    .source_refs
                    .iter()
                    .zip(&self.accepted[start..end])
                    .any(|(r, event)| {
                        r.workspace_id != scope.workspace_id
                            || r.revision != 1
                            || r.message_id != event.message_id
                            || r.part_index != 0
                            || r.span.is_some()
                    })
            {
                bail!("segment differs from declared source range");
            }
            covered[start..end].fill(true);
        }
        if covered.contains(&false) {
            bail!("raw segment coverage incomplete");
        }
        // Keep the replay-only ID join separate from the projection read by
        // MemoryEngine. This index contains only verified, typed source text.
        let mut original = Vec::with_capacity(turns.len());
        for (i, (turn, event)) in turns.iter().zip(self.accepted).enumerate() {
            if sources
                .references
                .insert(event.message_id.clone(), turn.ref_id.clone())
                .is_some()
            {
                bail!("source message belongs to more than one history position");
            }
            original.push(memstation_service::SourceContextTurn {
                conversation_id: self.window.to_owned(),
                sequence_num: i as i32 + 1,
                role: turn.role.clone(),
                speaker: turn.speaker.clone(),
                text: format!("{}: {}", turn.role, conv.messages[i].text.trim()),
                is_anchor: false,
                refs: vec![memstation_domain::SourceRef {
                    workspace_id: scope.workspace_id.clone(),
                    message_id: event.message_id.clone(),
                    revision: 1,
                    ..Default::default()
                }],
                metadata: HashMap::from([(
                    "source_conversation_revision".into(),
                    json!(conv.revision),
                )]),
            });
        }
        sources.scope = Some(scope.clone());
        sources.windows.insert(self.window.to_owned(), original);
        segments.sort();
        Ok(sha256_hex(&serde_json::to_vec(&(
            &snapshot.source_hash,
            &conv.messages,
            segments,
        ))?))
    }
}
