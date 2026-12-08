//! Token usage recording and aggregation service.

use std::sync::Arc;

use memstation_domain::{DomainResult, TokenUsageStats};
use memstation_store::{ConversationRepository, TokenUsageRecord};

/// Records and summarizes LLM token usage across conversations and workspaces.
pub struct UsageService {
    conversations: Arc<dyn ConversationRepository>,
}

impl UsageService {
    pub fn new(conversations: Arc<dyn ConversationRepository>) -> Self {
        Self { conversations }
    }

    pub async fn record(&self, record: TokenUsageRecord) -> DomainResult<()> {
        self.conversations.record_token_usage(record).await
    }

    pub async fn totals(&self, user_id: &str, workspace_id: &str) -> DomainResult<TokenUsageStats> {
        self.conversations
            .get_token_usage_stats(user_id, workspace_id)
            .await
    }

    pub async fn list(
        &self,
        user_id: &str,
        workspace_id: &str,
        limit: usize,
    ) -> DomainResult<Vec<TokenUsageRecord>> {
        let limit = if limit == 0 { 100 } else { limit.min(500) };
        self.conversations
            .list_token_usages(user_id, workspace_id, limit)
            .await
    }
}
