//! Conversation persistence, threshold/explicit/timeout finalization, outbox event emission,
//! and overlapping conversation segment chunking.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use memstation_domain::{
    ConversationListItem, ConversationRecord, ConversationSegment, DomainError, DomainResult,
    MessageRole, OutboxEvent, UnifiedRequest, UnifiedResponse, personal_workspace_id,
    strip_injected_memory_context,
};
use memstation_store::{ConversationFinalizeInput, ConversationRepository};
use parking_lot::RwLock;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const EVENT_CONVERSATION_FINALIZED: &str = "conversation.finalized";

/// Manages conversation exchange persistence, finalization triggers, and outbox notifications.
pub struct ConversationService {
    repo: Arc<dyn ConversationRepository>,
    thresholds: RwLock<(i32, i32)>,
}

impl ConversationService {
    pub fn new(
        repo: Arc<dyn ConversationRepository>,
        message_threshold: i32,
        token_threshold: i32,
    ) -> Self {
        Self {
            repo,
            thresholds: RwLock::new((message_threshold, token_threshold)),
        }
    }

    pub fn update_thresholds(&self, message_threshold: i32, token_threshold: i32) {
        *self.thresholds.write() = (message_threshold, token_threshold);
    }

    pub fn thresholds(&self) -> (i32, i32) {
        *self.thresholds.read()
    }

    /// Persists an incoming request and optional assistant response into a conversation record.
    pub async fn persist_exchange(
        &self,
        req: &UnifiedRequest,
        resp: Option<&UnifiedResponse>,
    ) -> DomainResult<String> {
        for key in req.request_metadata.keys() {
            if key.starts_with("_processing_")
                || key.starts_with("source_index_")
                || matches!(
                    key.as_str(),
                    "processing_strategy" | "processing_policy_id" | "semantic_status"
                )
            {
                return Err(DomainError::Validation(format!(
                    "reserved conversation metadata key: {key}"
                )));
            }
        }

        let conversation_id = if req.conversation_id.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            req.conversation_id.trim().to_string()
        };
        let workspace_id = if req.workspace_id.trim().is_empty() && !req.user_id.trim().is_empty() {
            personal_workspace_id(&req.user_id)
        } else {
            req.workspace_id.clone()
        };

        let existing = match self
            .repo
            .get_conversation(&req.user_id, &conversation_id)
            .await
        {
            Ok(rec) => Some(rec),
            Err(DomainError::ConversationNotFound) | Err(DomainError::NotFound(_)) => None,
            Err(err) => return Err(err),
        };

        let now = Utc::now();
        let mut metadata = req.request_metadata.clone();
        metadata.insert(
            "conversation_id".into(),
            Value::String(conversation_id.clone()),
        );
        if !req.request_id.is_empty() {
            metadata.insert("request_id".into(), Value::String(req.request_id.clone()));
        }
        if !req.session_id.is_empty() {
            metadata.insert("session_id".into(), Value::String(req.session_id.clone()));
        }
        metadata.insert(
            "memory_persist_enabled".into(),
            Value::Bool(req.persist_memory_enabled()),
        );
        metadata.insert(
            "source_retain_enabled".into(),
            Value::Bool(req.source_retain_enabled(false)),
        );
        metadata.insert(
            "tool_write_enabled".into(),
            Value::Bool(req.tool_write_enabled),
        );
        metadata.insert(
            "request_received_at_utc".into(),
            Value::String(req.received_at.to_rfc3339()),
        );

        let mut finalize_status = "active".to_string();
        let mut summary_status = "pending".to_string();
        let mut analysis_status = "pending".to_string();
        let mut created_at = now;

        if !req.persist_memory_enabled() && !req.source_retain_enabled(false) {
            summary_status = "skipped".into();
            analysis_status = "skipped".into();
        }

        if let Some(prev) = existing {
            created_at = prev.created_at;
            if !prev.finalize_status.is_empty() {
                finalize_status = prev.finalize_status;
            }
            if !prev.summary_status.is_empty() {
                summary_status = prev.summary_status;
            }
            if !prev.analysis_status.is_empty() {
                analysis_status = prev.analysis_status;
            }
            let mut merged = prev.metadata;
            for (k, v) in metadata {
                merged.insert(k, v);
            }
            metadata = merged;
        }

        let mut messages = strip_injected_memory_context(&req.messages);
        let mut usage = Default::default();
        if let Some(r) = resp {
            usage = r.usage.clone();
            messages.push(r.message.clone());
        }

        let record = ConversationRecord {
            conversation_id: conversation_id.clone(),
            user_id: req.user_id.clone(),
            workspace_id,
            agent_id: req.agent_id.clone(),
            expected_revision: req.expected_conversation_revision,
            revision: 0,
            request_format: req.protocol.clone(),
            provider: req.provider.clone(),
            mode: req.mode.clone(),
            finalize_status,
            summary_status,
            analysis_status,
            messages,
            segments: Vec::new(),
            response: resp.cloned(),
            usage: usage.clone(),
            metadata,
            created_at,
            updated_at: now,
        };

        self.repo.persist_exchange(record).await?;

        Ok(conversation_id)
    }

    pub async fn get_conversation(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> DomainResult<ConversationRecord> {
        self.repo.get_conversation(user_id, conversation_id).await
    }

    pub async fn list_conversations(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<ConversationListItem>> {
        let ws = if workspace_id.trim().is_empty() && !user_id.trim().is_empty() {
            personal_workspace_id(user_id)
        } else {
            workspace_id.to_string()
        };
        let limit = if limit == 0 { 100 } else { limit.min(500) };
        self.repo.list_conversations(user_id, &ws, limit).await
    }

    /// Evaluates explicit end, message threshold, and token threshold rules and triggers
    /// atomic finalization + outbox event emission if any trigger fires.
    pub async fn finalize_if_needed(
        &self,
        req: &UnifiedRequest,
        resp: Option<&UnifiedResponse>,
    ) -> DomainResult<bool> {
        if req.conversation_id.trim().is_empty() {
            return Ok(false);
        }
        let Some((status, reason)) = self.should_finalize(req, resp) else {
            return Ok(false);
        };
        self.request_finalization(ConversationFinalizeInput {
            user_id: req.user_id.clone(),
            workspace_id: if req.workspace_id.trim().is_empty() {
                personal_workspace_id(&req.user_id)
            } else {
                req.workspace_id.clone()
            },
            conversation_id: req.conversation_id.clone(),
            finalize_status: status.to_string(),
            reason: reason.to_string(),
            ..Default::default()
        })
        .await
    }

    /// Atomically transitions a conversation to finalized and records a `conversation.finalized`
    /// outbox event. Returns `true` if newly finalized, `false` if already finalized (deduplicated).
    pub async fn request_finalization(
        &self,
        mut input: ConversationFinalizeInput,
    ) -> DomainResult<bool> {
        if input.user_id.trim().is_empty() || input.conversation_id.trim().is_empty() {
            return Err(DomainError::Validation(
                "user_id and conversation_id are required".into(),
            ));
        }
        if input.workspace_id.trim().is_empty() {
            input.workspace_id = personal_workspace_id(&input.user_id);
        }
        if input.finalize_status.trim().is_empty() {
            input.finalize_status = "ended".into();
        }
        let now = Utc::now();
        let mut payload = HashMap::new();
        payload.insert("user_id".into(), Value::String(input.user_id.clone()));
        payload.insert(
            "workspace_id".into(),
            Value::String(input.workspace_id.clone()),
        );
        payload.insert(
            "conversation_id".into(),
            Value::String(input.conversation_id.clone()),
        );
        payload.insert(
            "finalize_status".into(),
            Value::String(input.finalize_status.clone()),
        );
        payload.insert("reason".into(), Value::String(input.reason.clone()));

        let event = OutboxEvent {
            id: Uuid::new_v4().to_string(),
            user_id: input.user_id.clone(),
            event_type: EVENT_CONVERSATION_FINALIZED.into(),
            aggregate_type: "conversation".into(),
            aggregate_id: input.conversation_id.clone(),
            payload,
            status: "pending".into(),
            available_at: now,
            processed_at: None,
            retry_count: 0,
            created_at: now,
        };
        self.repo.request_finalization(input, event).await
    }

    /// Scans timed-out active conversations updated before `before` and atomically finalizes them.
    pub async fn finalize_timed_out(
        &self,
        before: DateTime<Utc>,
        limit: usize,
    ) -> DomainResult<usize> {
        let limit = if limit == 0 { 100 } else { limit.min(500) };
        let timed_out = self
            .repo
            .list_timed_out_conversations(before, limit)
            .await?;
        let mut count = 0usize;
        for conv in timed_out {
            let finalized = self
                .request_finalization(ConversationFinalizeInput {
                    user_id: conv.user_id,
                    workspace_id: conv.workspace_id,
                    conversation_id: conv.conversation_id,
                    finalize_status: "timeout".into(),
                    reason: "timeout".into(),
                    idle_before: Some(before),
                    ..Default::default()
                })
                .await?;
            if finalized {
                count += 1;
            }
        }
        Ok(count)
    }

    fn should_finalize(
        &self,
        req: &UnifiedRequest,
        resp: Option<&UnifiedResponse>,
    ) -> Option<(&'static str, &'static str)> {
        let (msg_threshold, tok_threshold) = *self.thresholds.read();
        if req.end_conversation {
            return Some(("ended", "explicit"));
        }
        if msg_threshold > 0
            && strip_injected_memory_context(&req.messages).len() as i32 >= msg_threshold
        {
            return Some(("ended", "message_threshold"));
        }
        if let Some(r) = resp
            && tok_threshold > 0
            && r.usage.total_tokens >= tok_threshold
        {
            return Some(("ended", "token_threshold"));
        }
        None
    }
}

/// Byte range in the rendered segment, including the original role prefix.
/// Store the structured message boundary so quoted role labels cannot create turns.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct UserTurnSpan {
    pub sequence: i32,
    pub start: usize,
    pub end: usize,
}

/// Both sides of a split record the same boundary. The byte count excludes
/// the newline separating the repeated messages from the first new one.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SegmentOverlap {
    pub first: i32,
    pub last: i32,
    pub next: i32,
    pub bytes: usize,
}

pub(crate) fn segment_id(conversation_id: &str, index: i32) -> String {
    format!("seg:{conversation_id}:{index}")
}

/// Splits a conversation's messages into deterministic overlapping segments for source indexing.
pub fn build_conversation_segments(
    conv: &ConversationRecord,
    generation_id: &str,
    max_chars: usize,
    overlap_messages: usize,
) -> Vec<ConversationSegment> {
    let max_chars = max_chars.max(256);
    let mut lines = Vec::new();
    for (idx, msg) in conv.messages.iter().enumerate() {
        let text = msg.effective_text();
        if text.is_empty() {
            continue;
        }
        lines.push((
            (idx + 1) as i32,
            format!("{}: {text}", msg.role.as_str()),
            msg.role == MessageRole::User,
        ));
    }
    if lines.is_empty() {
        return Vec::new();
    }

    let now = Utc::now();
    let mut segments: Vec<ConversationSegment> = Vec::new();
    // An actor identifier belongs to the source system. Retain only a
    // conversation-local ordinal, shared across overlapping segments.
    let mut speakers = HashMap::new();
    let mut i = 0usize;
    while i < lines.len() {
        let start_idx = i.saturating_sub(if i > 0 { overlap_messages } else { 0 });
        let overlap_count = i - start_idx;
        let overlap_from_seq = if overlap_count > 0 {
            lines[start_idx].0
        } else {
            0
        };

        let mut buf = String::new();
        let mut user_turns = Vec::new();
        let mut prefix = None;
        let mut message_times = serde_json::Map::new();
        let mut message_speakers = serde_json::Map::new();
        let mut end_idx = start_idx;
        while end_idx < lines.len() {
            let (sequence, line, is_user) = &lines[end_idx];
            if !buf.is_empty() && buf.len() + 1 + line.len() > max_chars && end_idx > i {
                break;
            }
            if end_idx == i && overlap_count > 0 {
                prefix = Some(json!(SegmentOverlap {
                    first: overlap_from_seq,
                    last: lines[i - 1].0,
                    next: *sequence,
                    bytes: buf.len(),
                }));
            }
            if !buf.is_empty() {
                buf.push('\n');
            }
            let start = buf.len();
            buf.push_str(line);
            // Keep the sender's offset. Converting it to UTC before interpreting
            // "yesterday" can change the calendar date around midnight.
            if let Some(source) = &conv.messages[*sequence as usize - 1].source {
                if let Ok(time) = DateTime::parse_from_rfc3339(source.occurred_at.trim()) {
                    message_times.insert(sequence.to_string(), Value::String(time.to_rfc3339()));
                }
                let actor = source.speaker_actor_id.trim();
                if !actor.is_empty() {
                    let next = speakers.len() + 1;
                    let n = *speakers.entry(actor).or_insert(next);
                    message_speakers.insert(sequence.to_string(), json!(n));
                }
            }
            if *is_user {
                user_turns.push(UserTurnSpan {
                    sequence: *sequence,
                    start,
                    end: buf.len(),
                });
            }
            end_idx += 1;
        }
        if end_idx <= i {
            end_idx = (i + 1).min(lines.len());
        }

        let seg_index = segments.len() as i32;
        let start_seq = lines[start_idx].0;
        let end_seq = lines[end_idx - 1].0;
        let content_hash = hex::encode(Sha256::digest(buf.as_bytes()));
        let mut metadata = HashMap::new();
        if let (Some(boundary), Some(previous)) = (prefix, segments.last_mut()) {
            previous
                .metadata
                .insert("overlap_suffix".into(), boundary.clone());
            metadata.insert("overlap_prefix".into(), boundary);
        }
        metadata.insert("start_sequence".into(), Value::Number(start_seq.into()));
        metadata.insert("end_sequence".into(), Value::Number(end_seq.into()));
        metadata.insert("source_turn".into(), Value::Bool(start_seq == end_seq));
        // Indexing and re-indexing can happen well after the conversation.
        if conv.created_at.timestamp() != 0 {
            metadata.insert(
                "session_started_at".into(),
                json!(conv.created_at.to_rfc3339()),
            );
        }
        if !message_times.is_empty() {
            metadata.insert("message_times".into(), Value::Object(message_times));
        }
        if !message_speakers.is_empty() {
            metadata.insert("message_speakers".into(), Value::Object(message_speakers));
        }
        if !user_turns.is_empty() {
            metadata.insert("user_turn_spans".into(), json!(user_turns));
        }

        segments.push(ConversationSegment {
            id: segment_id(&conv.conversation_id, seg_index),
            generation_id: generation_id.to_string(),
            user_id: conv.user_id.clone(),
            conversation_id: conv.conversation_id.clone(),
            segment_index: seg_index,
            start_sequence: start_seq,
            end_sequence: end_seq,
            message_count: (end_idx - start_idx) as i32,
            overlap_from_sequence: overlap_from_seq,
            overlap_message_count: overlap_count as i32,
            content: buf,
            content_hash,
            metadata,
            created_at: now,
            updated_at: now,
        });

        i = end_idx;
    }

    segments
}
