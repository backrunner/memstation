//! Administrative plane service powering Dashboard, Users, Conversations, Memory inspection,
//! and dry-run Memory Preview across HTTP, GraphQL, and gRPC transports.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use memstation_config::ModelRegistry;
use memstation_domain::{
    Agent, ConversationListItem, ConversationRecord, Credential, DomainError, DomainResult,
    KeyMemory, MemoryDocument, MemoryType, TokenUsageStats, UserRecord, personal_workspace_id,
};
use memstation_store::{ConversationRepository, MemoryRepository};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::analysis::{AnalysisInput, AnalysisService, MemoryWritePolicy};
use crate::apikey::ApiKeyService;
use crate::audit::AuditService;
use crate::memorygen::MemoryGenerationService;
use crate::processing::ProcessingService;
use crate::settings::{SettingsService, UserSettingsSnapshot};
use crate::usage::UsageService;
use crate::user::UserService;

/// Top-level dashboard overview snapshot for a user.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminOverview {
    pub active_conversations: usize,
    pub conversation_count: usize,
    pub key_memory_count: usize,
    pub summary_count: usize,
    pub fact_count: usize,
    pub impression_count: usize,
    pub recent_audit_events: usize,
    pub token_usage: TokenUsageStats,
    pub models_count: usize,
    pub settings: Option<UserSettingsSnapshot>,
}

/// Summary row in the admin users list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminUserSummary {
    pub user_id: String,
    pub name: String,
    pub email: String,
    pub api_key_count: usize,
    pub conversation_count: usize,
    pub key_memory_count: usize,
    pub total_tokens: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_active_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// Detailed view of one user across agents, credentials, conversations, key memories, and usage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminUserDetail {
    pub user: UserRecord,
    pub settings: Option<UserSettingsSnapshot>,
    pub agents: Vec<Agent>,
    pub api_keys: Vec<Credential>,
    pub conversations: Vec<ConversationListItem>,
    pub key_memories: Vec<KeyMemory>,
    pub token_usage: TokenUsageStats,
    pub stats: HashMap<String, Value>,
}

/// Memories associated with a single conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationMemoryView {
    pub conversation_id: String,
    pub documents: Vec<MemoryDocument>,
    pub key_memories: Vec<KeyMemory>,
}

/// Dry-run preview of summary + fact/impression/item extraction for a conversation.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MemoryPreview {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conversation_id: String,
    pub summary_status: String,
    pub analysis_status: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facts: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impression: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generic_items: Vec<Value>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, Value>,
}

/// Administrative orchestration service.
pub struct AdminService {
    conversations: Arc<dyn ConversationRepository>,
    memories: Arc<dyn MemoryRepository>,
    settings: Option<Arc<SettingsService>>,
    audit: Option<Arc<AuditService>>,
    models: Option<Arc<ModelRegistry>>,
    users: Option<Arc<UserService>>,
    api_keys: Option<Arc<ApiKeyService>>,
    usage: Option<Arc<UsageService>>,
    analysis: Option<Arc<AnalysisService>>,
    processing: Option<Arc<ProcessingService>>,
    generations: Option<Arc<MemoryGenerationService>>,
}

impl AdminService {
    pub fn new(
        conversations: Arc<dyn ConversationRepository>,
        memories: Arc<dyn MemoryRepository>,
    ) -> Self {
        Self {
            conversations,
            memories,
            settings: None,
            audit: None,
            models: None,
            users: None,
            api_keys: None,
            usage: None,
            analysis: None,
            processing: None,
            generations: None,
        }
    }

    pub fn with_settings(mut self, settings: Arc<SettingsService>) -> Self {
        self.settings = Some(settings);
        self
    }

    pub fn with_audit(mut self, audit: Arc<AuditService>) -> Self {
        self.audit = Some(audit);
        self
    }

    pub fn with_models(mut self, models: Arc<ModelRegistry>) -> Self {
        self.models = Some(models);
        self
    }

    pub fn with_users(mut self, users: Arc<UserService>) -> Self {
        self.users = Some(users);
        self
    }

    pub fn with_api_keys(mut self, api_keys: Arc<ApiKeyService>) -> Self {
        self.api_keys = Some(api_keys);
        self
    }

    pub fn with_usage(mut self, usage: Arc<UsageService>) -> Self {
        self.usage = Some(usage);
        self
    }

    pub fn with_analysis(mut self, analysis: Arc<AnalysisService>) -> Self {
        self.analysis = Some(analysis);
        self
    }

    pub fn with_processing(mut self, processing: Arc<ProcessingService>) -> Self {
        self.processing = Some(processing);
        self
    }

    pub fn with_generations(mut self, generations: Arc<MemoryGenerationService>) -> Self {
        self.generations = Some(generations);
        self
    }

    pub async fn overview(&self, user_id: &str, workspace_id: &str) -> DomainResult<AdminOverview> {
        let ws = effective_ws(user_id, workspace_id);
        let convs = self
            .conversations
            .list_conversations(user_id, &ws, 500)
            .await?;
        let active_conversations = convs
            .iter()
            .filter(|c| c.finalize_status == "active" || c.finalize_status.is_empty())
            .count();
        let key_memory_count = self.memories.count_key_memories(user_id, &ws).await?;
        let gen_id = self.active_generation_id(user_id, &ws).await?;

        let docs = self
            .memories
            .list_documents(user_id, &gen_id, &MemoryType::default_admin_types(), 1000)
            .await?;
        let mut summary_count = 0usize;
        let mut fact_count = 0usize;
        let mut impression_count = 0usize;
        for d in &docs {
            match d.memory_type {
                MemoryType::Summary => summary_count += 1,
                MemoryType::Fact => fact_count += 1,
                MemoryType::Impression => impression_count += 1,
                _ => {}
            }
        }

        let recent_audit_events = match &self.audit {
            Some(audit) => audit.list(10).await.map(|v| v.len()).unwrap_or(0),
            None => 0,
        };
        let token_usage = match &self.usage {
            Some(usage) => usage.totals(user_id, &ws).await?,
            None => {
                self.conversations
                    .get_token_usage_stats(user_id, &ws)
                    .await?
            }
        };
        let settings = match &self.settings {
            Some(s) => Some(s.get_for_user(user_id).await?),
            None => None,
        };
        let models_count = self.models.as_ref().map(|m| m.list().len()).unwrap_or(0);

        Ok(AdminOverview {
            active_conversations,
            conversation_count: convs.len(),
            key_memory_count,
            summary_count,
            fact_count,
            impression_count,
            recent_audit_events,
            token_usage,
            models_count,
            settings,
        })
    }

    pub async fn list_users(&self, limit: usize) -> DomainResult<Vec<AdminUserSummary>> {
        let users = self
            .users
            .as_ref()
            .ok_or_else(|| DomainError::Unavailable("user service is not configured".into()))?;
        let records = users.list(limit).await?;

        let mut summaries = Vec::with_capacity(records.len());
        for u in records {
            let ws = personal_workspace_id(&u.id);
            let convs = self
                .conversations
                .list_conversations(&u.id, &ws, 200)
                .await
                .unwrap_or_default();
            let recent_active_at = convs.iter().map(|c| c.updated_at).max();
            let key_memory_count = self
                .memories
                .count_key_memories(&u.id, &ws)
                .await
                .unwrap_or(0);
            let api_key_count = match &self.api_keys {
                Some(keys) => keys
                    .list_for_user(&u.id)
                    .await
                    .map(|k| k.len())
                    .unwrap_or(0),
                None => 0,
            };
            let totals = match &self.usage {
                Some(usage) => usage.totals(&u.id, &ws).await.unwrap_or_default(),
                None => self
                    .conversations
                    .get_token_usage_stats(&u.id, &ws)
                    .await
                    .unwrap_or_default(),
            };

            summaries.push(AdminUserSummary {
                user_id: u.id,
                name: u.name,
                email: u.email,
                api_key_count,
                conversation_count: convs.len(),
                key_memory_count,
                total_tokens: totals.total_tokens,
                recent_active_at,
                created_at: u.created_at,
            });
        }

        summaries.sort_by(|a, b| match (a.recent_active_at, b.recent_active_at) {
            (Some(la), Some(rb)) => rb.cmp(&la),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.created_at.cmp(&a.created_at),
        });
        Ok(summaries)
    }

    pub async fn get_user(&self, user_id: &str) -> DomainResult<AdminUserDetail> {
        let users = self
            .users
            .as_ref()
            .ok_or_else(|| DomainError::Unavailable("user service is not configured".into()))?;
        let user = users.get(user_id).await?;
        let ws = personal_workspace_id(user_id);

        let settings = match &self.settings {
            Some(s) => Some(s.get_for_user(user_id).await?),
            None => None,
        };
        let mut agents = Vec::new();
        let mut api_keys = Vec::new();
        if let Some(keys) = &self.api_keys {
            if let Ok(details) = keys.identities().list_agents(user_id, None).await {
                agents = details.into_iter().map(|d| d.agent).collect();
            }
            if let Ok(mut creds) = keys.list_for_user(user_id).await {
                creds.sort_by_key(|a| std::cmp::Reverse(a.created_at));
                api_keys = creds;
            }
        }
        let conversations = self.list_conversations(user_id, &ws, 12).await?;
        let key_memory_count = self.memories.count_key_memories(user_id, &ws).await?;
        let key_memories = self.memories.list_key_memories(user_id, &ws, 20).await?;
        let token_usage = match &self.usage {
            Some(usage) => usage.totals(user_id, &ws).await?,
            None => {
                self.conversations
                    .get_token_usage_stats(user_id, &ws)
                    .await?
            }
        };

        let mut stats = HashMap::new();
        stats.insert("conversation_count".into(), json!(conversations.len()));
        stats.insert("key_memory_count".into(), json!(key_memory_count));
        stats.insert("api_key_count".into(), json!(api_keys.len()));

        Ok(AdminUserDetail {
            user,
            settings,
            agents,
            api_keys,
            conversations,
            key_memories,
            token_usage,
            stats,
        })
    }

    pub async fn list_conversations(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<ConversationListItem>> {
        let ws = effective_ws(user_id, workspace_id);
        let limit = if limit == 0 { 50 } else { limit.min(500) };
        self.conversations
            .list_conversations(user_id, &ws, limit)
            .await
    }

    pub async fn get_conversation(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> DomainResult<ConversationRecord> {
        self.conversations
            .get_conversation(user_id, conversation_id)
            .await
    }

    pub async fn get_conversation_memory(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation_id: &str,
        include_segments: bool,
    ) -> DomainResult<ConversationMemoryView> {
        let ws = effective_ws(user_id, workspace_id);
        let gen_id = self.active_generation_id(user_id, &ws).await?;
        let documents = self
            .memories
            .list_documents_by_conversation(user_id, &gen_id, conversation_id, include_segments)
            .await?;
        let key_memories = self.memories.list_key_memories(user_id, &ws, 50).await?;
        Ok(ConversationMemoryView {
            conversation_id: conversation_id.to_string(),
            documents,
            key_memories,
        })
    }

    /// Runs a non-persisting preview of summarization and analysis on a conversation.
    pub async fn memory_preview(
        &self,
        user_id: &str,
        workspace_id: &str,
        conversation: ConversationRecord,
    ) -> DomainResult<MemoryPreview> {
        let analysis = self
            .analysis
            .as_ref()
            .ok_or_else(|| DomainError::Unavailable("analysis service is not configured".into()))?;
        let ws = effective_ws(user_id, workspace_id);
        let gen_id = self.active_generation_id(user_id, &ws).await?;

        let summary_out = analysis
            .summarize_conversation(user_id, &conversation)
            .await?;
        let mut summary_meta = HashMap::new();
        if let Some(dt) = crate::analysis::conversation_session_time(&conversation) {
            summary_meta.insert(
                "source_session_time".into(),
                Value::String(dt.format("%Y-%m-%d").to_string()),
            );
        }
        let summary_doc = MemoryDocument {
            id: format!("preview-summary:{}", conversation.conversation_id),
            node_id: format!("node:summary:preview:{}", conversation.conversation_id),
            generation_id: gen_id.clone(),
            user_id: user_id.to_string(),
            workspace_id: ws.clone(),
            conversation_id: conversation.conversation_id.clone(),
            memory_type: MemoryType::Summary,
            content: summary_out.summary.clone(),
            importance: summary_out.importance,
            decay_factor: summary_out.decay_factor,
            activity_at: Some(conversation.updated_at),
            metadata: summary_meta,
            ..Default::default()
        };

        let existing_facts = self
            .memories
            .list_documents(user_id, &gen_id, &[MemoryType::Fact], 100)
            .await
            .unwrap_or_default();

        let analysis_out = analysis
            .analyze_conversation(&AnalysisInput {
                user_id: user_id.to_string(),
                workspace_id: ws,
                generation_id: gen_id,
                conversation_id: conversation.conversation_id.clone(),
                conversation: conversation.clone(),
                summary: Some(summary_doc),
                existing_facts,
                write_policy: MemoryWritePolicy {
                    enable_semantic_episodes: analysis.semantic_episodes_enabled(),
                    enable_generic_items: true,
                    max_generic_items: 12,
                },
            })
            .await?;

        let mut metadata = HashMap::new();
        if let Some(proc_svc) = &self.processing {
            metadata.insert(
                "processing_policy".into(),
                serde_json::to_value(proc_svc.policy()).unwrap_or(Value::Null),
            );
        }

        Ok(MemoryPreview {
            conversation_id: conversation.conversation_id,
            summary_status: "completed".into(),
            analysis_status: "completed".into(),
            keywords: summary_out.keywords.clone(),
            summary: serde_json::to_value(&summary_out).ok(),
            fact: analysis_out
                .fact
                .as_ref()
                .and_then(|f| serde_json::to_value(f).ok()),
            facts: analysis_out
                .facts
                .iter()
                .filter_map(|f| serde_json::to_value(f).ok())
                .collect(),
            impression: analysis_out
                .impression
                .as_ref()
                .and_then(|i| serde_json::to_value(i).ok()),
            generic_items: analysis_out
                .generic_items
                .iter()
                .filter_map(|g| serde_json::to_value(g).ok())
                .collect(),
            metadata,
        })
    }

    async fn active_generation_id(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<String> {
        if user_id.trim().is_empty() {
            return Ok(String::new());
        }
        if let Some(gens) = &self.generations {
            return Ok(gens
                .ensure_active(user_id, workspace_id)
                .await?
                .generation_id);
        }
        Ok(MemoryGenerationService::current_generation_id(workspace_id))
    }
}

fn effective_ws(user_id: &str, workspace_id: &str) -> String {
    let ws = workspace_id.trim();
    if !ws.is_empty() {
        ws.to_string()
    } else if !user_id.trim().is_empty() {
        personal_workspace_id(user_id.trim())
    } else {
        String::new()
    }
}
