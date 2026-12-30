//! Query work shared only by the retrieval views of one request.
use super::*;
use memstation_domain::{EmbeddingResult, EntityAlias};
use std::borrow::Cow;
use tokio::sync::OnceCell;

pub(super) enum SearchView {
    Primary,
    KeyMemory,
    Segments,
}

/// Own the normalized request and pinned generation. Only the type filter
/// and the result count can differ between views. Never cache a result list.
pub(super) struct PreparedSearch {
    pub input: SearchInput,
    pub variant: SearchVariant,
    pub visibility: SourceAccess,
    pub started: Instant,
    pub scope_millis: f64,
    pub embedding_version: i32,
    pub embedding_model: String,
    pub embedding: OnceCell<DomainResult<EmbeddingResult>>,
    pub entities: OnceCell<DomainResult<EntityRecallOutput>>,
    pub aliases: OnceCell<DomainResult<Vec<EntityAlias>>>,
}

impl PreparedSearch {
    // Attach usage only at the request boundary. All search views share this
    // result, even when the store fails after embedding or no document wins.
    pub(super) fn embedding_tokens(&self) -> i32 {
        match self.embedding.get() {
            Some(Ok(receipt)) => receipt.tokens.max(0),
            _ => 0,
        }
    }

    pub fn view(&self, view: SearchView) -> DomainResult<Cow<'_, SearchInput>> {
        let (memory_type, top_n) = match view {
            SearchView::Primary => return Ok(Cow::Borrowed(&self.input)),
            SearchView::KeyMemory => (MemoryType::KeyMemory, 3),
            SearchView::Segments if self.visibility.granted() => {
                (MemoryType::Segment, self.input.top_n)
            }
            SearchView::Segments => return Err(DomainError::AccessDenied),
        };
        Ok(Cow::Owned(SearchInput {
            top_n,
            memory_types: vec![memory_type],
            ..self.input.clone()
        }))
    }
}

impl MemoryEngine {
    pub(super) async fn prepare_search(
        &self,
        mut input: SearchInput,
        variant: SearchVariant,
        visibility: SourceAccess,
    ) -> DomainResult<PreparedSearch> {
        if !visibility.granted()
            && (input.include_segments || input.memory_types.contains(&MemoryType::Segment))
        {
            return Err(DomainError::AccessDenied);
        }
        let started = Instant::now();

        validate_relation_mode(&input.relation_mode)?;
        if input.workspace_id.trim().is_empty() && !input.user_id.trim().is_empty() {
            input.workspace_id = personal_workspace_id(&input.user_id);
        }
        input.top_n = if input.top_n == 0 {
            10
        } else {
            input.top_n.min(100)
        };

        let mut embedding_version = 1_i32;
        let mut embedding_model = String::new();
        if let Some(gens) = &self.generations
            && !input.user_id.trim().is_empty()
        {
            let generation = gens
                .resolve_generation(&input.user_id, &input.workspace_id, &input.generation_id)
                .await?;
            input.generation_id = generation.generation_id;
            if generation.embedding_version > 0 {
                embedding_version = generation.embedding_version;
            }
            embedding_model = generation.embedding_model;
        } else if input.generation_id.trim().is_empty() && !input.user_id.trim().is_empty() {
            input.generation_id =
                MemoryGenerationService::current_generation_id(&input.workspace_id);
        }

        let scope_millis = started.elapsed().as_secs_f64() * 1000.0;
        if input.as_of.is_none() && input.known_at.is_none() {
            self.prewarm_rerank_query(input.query.trim());
        }
        Ok(PreparedSearch {
            input,
            variant,
            visibility,
            started,
            scope_millis,
            embedding_version,
            embedding_model,
            embedding: OnceCell::new(),
            entities: OnceCell::new(),
            aliases: OnceCell::new(),
        })
    }
}
