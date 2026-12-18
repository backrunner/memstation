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
            required_ids: primary.1.iter().map(|d| d.id.clone()).collect(),
            ..Default::default()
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
}
