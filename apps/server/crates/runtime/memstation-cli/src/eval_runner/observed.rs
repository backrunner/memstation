//! Verified replay against the real event API. Only raw session turns cross the write boundary.
use super::{
    identity::{Access, HISTORY, Scope},
    *,
};
use memstation_domain::{
    ConversationWindow, IngestBatch, IngestionReceipt, Integration, SourceEvent, SourcePart,
    SourceSpeaker,
};
use memstation_store::MemorySourceSnapshot;
use reqwest::Method;

mod neighbors;
mod proof;
pub(super) use neighbors::EvidenceDraft;

// Pin only evaluation settings. Credentials, provider URLs and unrelated
// administrative fields must never be carried into a pipeline manifest.
pub(super) async fn profile(
    server: &LoopbackHttpClient,
    owner: &str,
    args: &EvalLocomoPipelineArgs,
) -> Result<Value> {
    let path = format!("/api/admin/config?user_id={}", url_path_escape(owner));
    let (_, config) = server
        .request_json(Method::GET, &path, None, &[], true)
        .await?;
    let live = &config["runtime_live"];
    let policy: memstation_domain::ProcessingPolicy =
        serde_json::from_value(live["processing_policy"].clone())?;
    if config["user_id"] != owner
        || policy.identity.is_empty()
        || config["retain_source_materials"] != true
    {
        bail!("evaluation requires a verified account retaining its raw transcript");
    }
    if config["semantic_episodes_enabled"] != args.semantic_episodes {
        bail!("requested semantic episode policy differs from the evaluation service");
    }
    if args.rerank_candidate_selection != "balanced"
        || live["rerank_model"] != args.rerank_model
        || live["rerank_candidate_multiplier"] != args.rerank_candidate_multiplier
        || live["rerank_min_candidates"] != args.rerank_min_candidates
        || live["rerank_max_candidates"] != args.rerank_max_candidates
        || (!args.rerank_model.is_empty()
            && live["provider_timeout_seconds"] != args.rerank_timeout_secs)
    {
        bail!("requested reranking settings differ from the evaluation service");
    }
    let fields = [
        "default_provider",
        "internal_default_provider",
        "vector_store_backend",
        "provider_timeout_seconds",
        "rerank_model",
        "rerank_stage2_model",
        "rerank_cascade_top_k",
        "rerank_candidate_multiplier",
        "rerank_min_candidates",
        "rerank_max_candidates",
        "memory_relation_max_hops",
        "memory_relation_hop_decay_lambda",
        "memory_relation_hop_decay_exponent",
    ];
    let settings: Map<String, Value> = fields
        .into_iter()
        .map(|field| (field.to_owned(), live[field].clone()))
        .collect();
    Ok(
        json!({"contract":2,"target_sha256":sha256_hex(&serde_json::to_vec(&(&server.base_url,owner))?),
        "processing_policy":policy,"runtime":settings,"embedding_model":config["embedding_model"],
        "analysis_model":config["analysis_model"],"summary_model":config["summary_model"]}),
    )
}

#[cfg(test)]
mod tests;

/// Persist only identifiers and fingerprints. Reopening a run issues a new, scoped credential.
#[derive(Serialize, Deserialize)]
pub(super) struct History {
    scope: Scope,
    integration: Integration,
    input_sha256: String,
}

impl History {
    pub async fn open(
        server: &LoopbackHttpClient,
        owner: &str,
        root: &Path,
        manifest: &str,
        sessions: &[PipelineSession],
    ) -> Result<(Self, Access)> {
        let input_sha256 = sha256_hex(&serde_json::to_vec(&(
            manifest,
            owner,
            &server.base_url,
            sessions,
        ))?);
        let path = root.join("history.json");
        let history = if path.exists() {
            let saved: History = serde_json::from_slice(&fs::read(path)?)?;
            if saved.input_sha256 != input_sha256
                || saved.scope.user_id != owner
                || saved.integration.workspace_id != saved.scope.workspace_id
                || saved.integration.user_id != owner
                || saved.integration.agent_id != saved.scope.agent_id
                || saved.integration.id.is_empty()
                || saved.integration.external_space_id.is_empty()
            {
                bail!("history checkpoint identity mismatch");
            }
            saved
        } else {
            if root.exists() {
                bail!("missing history checkpoint");
            }
            let scope = server.new_scope(owner, HISTORY).await?;
            let integration = server.new_integration(&scope).await?;
            let history = History {
                scope,
                integration,
                input_sha256,
            };
            write_json_file(&path, &history, true)?;
            history
        };
        let access = server
            .issue(history.scope.clone(), "Observed history replay", HISTORY)
            .await?;
        Ok((history, access))
    }

    fn batches(&self, n: usize, session: &PipelineSession) -> Result<Vec<IngestBatch>> {
        let space = &self.integration.external_space_id;
        let thread = sha256_str(&format!("{space}/{n}"));
        let empty = IngestBatch {
            workspace_id: self.scope.workspace_id.clone(),
            integration_id: self.integration.id.clone(),
            external_space_id: space.clone(),
            thread_id: thread.clone(),
            ..Default::default()
        };
        let mut batches = Vec::new();
        let mut batch = empty.clone();
        let mut bytes = 0;
        let mut encoded = serde_json::to_vec(&empty)?.len();
        for (i, turn) in session.turns.iter().enumerate() {
            let kind = match turn.role.as_str() {
                "user" => "human",
                "assistant" => "bot",
                _ => bail!("unsupported history role"),
            };
            let event_id = sha256_str(&format!("{thread}/{i}"));
            let text = &turn.rendered_text;
            let mut event = SourceEvent {
                event_type: "message.created".into(),
                event_id: event_id.clone(),
                source_message_id: event_id.clone(),
                source_revision: 1,
                occurred_at: session.at.to_rfc3339(),
                speaker: Some(SourceSpeaker {
                    kind: kind.into(),
                    display_name: turn.speaker.clone(),
                    external_id: sha256_str(&format!("{space}/{kind}/{}", turn.speaker)),
                    ..Default::default()
                }),
                parts: vec![SourcePart {
                    part_type: "text".into(),
                    text: text.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            // Only recorded replies in an imported, delivered transcript qualify. Never use generated output here.
            if kind == "bot" {
                event.delivery_status = "confirmed".into();
                event.delivery_receipt = sha256_str(&format!("transcript/{event_id}/{text}"));
            }
            let size = serde_json::to_vec(&event)?.len() + 1;
            if !batch.events.is_empty()
                && (batch.events.len() == 100
                    || bytes + text.len() > 1 << 20
                    || encoded + size > 2 << 20)
            {
                batches.push(std::mem::replace(&mut batch, empty.clone()));
                bytes = 0;
                encoded = serde_json::to_vec(&empty)?.len();
            }
            encoded += size;
            if encoded > 2 << 20 {
                bail!("history event exceeds request size limit");
            }
            bytes += text.len();
            batch.events.push(event);
        }
        if batch.events.is_empty() {
            bail!("empty history session");
        }
        batches.push(batch);
        for (i, batch) in batches.iter().enumerate() {
            memstation_service::validate_batch(batch, &batch_key(batch, i))?;
        }
        Ok(batches)
    }
}

fn batch_key(batch: &IngestBatch, index: usize) -> String {
    sha256_str(&format!("batch/{}/{index}", batch.thread_id))
}

pub(super) struct Replay<'a> {
    pub history: &'a History,
    pub access: &'a Access,
    pub server: &'a LoopbackHttpClient,
}

impl Replay<'_> {
    async fn data<T: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        key: Option<&str>,
    ) -> Result<T> {
        let auth = format!("Bearer {}", self.access.api_key);
        let mut headers = vec![
            ("Authorization", auth.as_str()),
            (
                "X-MemStation-Workspace",
                self.access.scope.workspace_id.as_str(),
            ),
        ];
        if let Some(k) = key {
            headers.push(("Idempotency-Key", k));
        }
        let (_, v) = self
            .server
            .request_json(method, path, body.as_ref(), &headers, false)
            .await?;
        serde_json::from_value(v).context("invalid evaluation data response")
    }
    async fn admin<T: serde::de::DeserializeOwned>(&self, window: &str, suffix: &str) -> Result<T> {
        let scope = &self.access.scope;
        let path = format!(
            "/api/admin/workspaces/{}/conversations/{}{}?user_id={}",
            url_path_escape(&scope.workspace_id),
            url_path_escape(window),
            suffix,
            url_path_escape(&scope.user_id)
        );
        let (_, value) = self
            .server
            .request_json(Method::GET, &path, None, &[], true)
            .await?;
        serde_json::from_value(value).context("invalid evaluation readback")
    }
    async fn receipt(&self, id: &str) -> Result<IngestionReceipt> {
        let receipt: IngestionReceipt = self
            .data(
                Method::GET,
                &format!("/api/v1/ingestions/{}", url_path_escape(id)),
                None,
                None,
            )
            .await?;
        if receipt.id != id {
            bail!("receipt id mismatch");
        }
        Ok(receipt)
    }

    async fn seal(&self, stage: &PipelineStage, id: &str, existing: bool) -> Result<()> {
        let path = format!("/api/v1/conversations/{}", url_path_escape(id));
        let window: ConversationWindow = self.data(Method::GET, &path, None, None).await?;
        if window.id != id
            || window.workspace_id != stage.workspace_id
            || window.stream_id != stage.stream_id
            || !window.partition_id.is_empty()
            || window.revision < 1
        {
            bail!("observed window identity mismatch");
        }
        match window.status.as_str() {
            "active" if !existing => {
                let ack: Value = self
                    .data(
                        Method::POST,
                        &format!("{path}/finalize"),
                        Some(json!({"expected_revision":window.revision})),
                        None,
                    )
                    .await?;
                if ack["status"] != "accepted" {
                    bail!("finalization not accepted");
                }
            }
            "ended" | "timeout" => {}
            _ => bail!("unexpected observed window status"),
        }
        Ok(())
    }

    async fn verify_session(
        &self,
        session: &PipelineSession,
        batches: &[IngestBatch],
        saved: Option<&PipelineStage>,
        stage: &mut PipelineStage,
        sources: &mut Sources,
    ) -> Result<()> {
        let mut accepted = Vec::new();
        for (i, batch) in batches.iter().enumerate() {
            let receipt = if let Some(old) = saved {
                self.receipt(old.receipt_ids.get(i).context("missing batch receipt")?)
                    .await?
            } else {
                self.data(
                    Method::POST,
                    "/api/v1/events/batch",
                    Some(serde_json::to_value(batch)?),
                    Some(&batch_key(batch, i)),
                )
                .await?
            };
            proof::accept(batch, receipt, stage, &mut accepted)?;
        }
        for id in &stage.window_ids {
            self.seal(stage, id, saved.is_some()).await?;
        }

        // A partial stream or a successful last job alone does not certify every batch.
        let finish = async {
            let mut offset = 0;
            for id in &stage.receipt_ids {
                loop {
                    let r = self.receipt(id).await?;
                    let end = offset + r.events.len();
                    if r.events.is_empty()
                        || accepted.get(offset..end) != Some(&r.events[..])
                        || r.accepted_sequence != end as i64
                        || r.stream_id != stage.stream_id
                        || r.workspace_id != stage.workspace_id
                        || !r.partition_id.is_empty()
                        || r.dead_letter
                        || r.indexed_sequence < 0
                        || r.indexed_sequence > accepted.len() as i64
                    {
                        bail!("failed or inconsistent ingestion receipt");
                    }
                    if r.status == "complete" {
                        if r.stage != "indexed"
                            || r.indexed_sequence < r.accepted_sequence
                            || !r.failure_code.is_empty()
                            || r.generation_id.is_empty()
                            || (!stage.generation_id.is_empty()
                                && stage.generation_id != r.generation_id)
                        {
                            bail!("inconsistent indexed history");
                        }
                        stage.generation_id = r.generation_id;
                        offset = end;
                        break;
                    }
                    if saved.is_some() || !matches!(r.status.as_str(), "processing" | "accepted") {
                        bail!("ingestion incomplete");
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
            if offset != session.turns.len() {
                bail!("missing history events");
            }
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(300), finish)
            .await
            .context("history indexing timeout")??;
        if !sources.generation.is_empty() && sources.generation != stage.generation_id {
            bail!("generation changed during ingestion");
        }
        sources.generation = stage.generation_id.clone();

        let mut offset = 0;
        let mut verified = Vec::new();
        let mut states = BTreeSet::new();
        for id in &stage.window_ids {
            let conv: ConversationRecord = self.admin(id, "").await?;
            let snapshot: proof::Snapshot = self.admin(id, "/sources").await?;
            let view: proof::View = self.admin(id, "/memory").await?;
            let count = accepted[offset..]
                .iter()
                .take_while(|a| &a.conversation_id == id)
                .count();
            let expected = proof::Expected {
                window: id,
                scope: &self.access.scope,
                stage,
                session,
                accepted: &accepted[offset..offset + count],
            };
            verified.push(expected.verify(&conv, &snapshot.latest_snapshot, &view, sources)?);
            states.insert(conv.analysis_status);
            offset += count;
            stage.documents.extend(view.documents);
        }
        if offset != accepted.len() {
            bail!("incomplete window coverage");
        }
        stage.semantic_status = states.into_iter().collect::<Vec<_>>().join(",");
        stage.source_index_status = "stored".into();
        stage.verified_sha256 = sha256_hex(&serde_json::to_vec(&(
            &stage.input_sha256,
            &stage.receipt_ids,
            &stage.stream_id,
            &stage.window_ids,
            &stage.generation_id,
            verified,
        ))?);
        if let Some(old) = saved
            && old.verified_sha256 != stage.verified_sha256
        {
            bail!("verified history changed");
        }
        Ok(())
    }

    pub async fn ingest(
        &self,
        root: &Path,
        sessions: &[PipelineSession],
        report: &mut LocomoPipelineReport,
        sources: &mut Sources,
    ) -> Result<()> {
        for (i, session) in sessions.iter().enumerate() {
            let path = root.join(format!("session-{i:05}.json"));
            let now = Instant::now();
            let mut stage = PipelineStage {
                processing_policy_id:
                    report.manifest["observed_history"]["processing_policy"]["identity"]
                        .as_str()
                        .context("missing confirmed processing policy")?
                        .to_owned(),
                workspace_id: self.access.scope.workspace_id.clone(),
                session_id: session.id.clone(),
                input_sha256: sha256_hex(&serde_json::to_vec(&(
                    &self.history.input_sha256,
                    &self.history.integration,
                    i,
                    session,
                ))?),
                error: "interrupted history attempt".into(),
                ..Default::default()
            };
            let existing = path.exists();
            if !existing {
                write_json_file(&path, &stage, true)?;
            }
            let result = async {
                let old = if existing {
                    let old: PipelineStage = serde_json::from_slice(&fs::read(&path)?)?;
                    if old.input_sha256 != stage.input_sha256
                        || old.processing_policy_id != stage.processing_policy_id
                        || old.session_id != session.id
                        || old.workspace_id != stage.workspace_id
                        || !old.error.is_empty()
                    {
                        bail!("invalid or previously failed history checkpoint");
                    }
                    Some(old)
                } else {
                    None
                };
                let batches = self.history.batches(i, session)?;
                self.verify_session(session, &batches, old.as_ref(), &mut stage, sources)
                    .await
            }
            .await;
            stage.seconds = now.elapsed().as_secs_f64();
            stage.error = result
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_default();
            if !existing {
                write_json_file(&path, &stage, true)?;
            }
            report.stages.push(stage);
            result?;
            report.completed_sessions += 1;
        }
        Ok(())
    }

    pub async fn search(&self, sources: &Sources, body: &Value) -> Result<SearchResult> {
        let mut request = body.clone();
        request["workspace_id"] = json!(self.access.scope.workspace_id);
        request["generation_id"] = json!(sources.generation);
        let result: SearchResult = self
            .data(Method::POST, "/api/v1/memory/search", Some(request), None)
            .await?;
        sources.check(&self.access.scope, &result.memories)?;
        Ok(result)
    }
}

#[derive(Default)]
pub(super) struct Sources {
    generation: String,
    speakers: HashMap<(String, String), String>,
    scope: Option<Scope>,
    windows: HashMap<String, Vec<memstation_service::SourceContextTurn>>,
    documents: HashMap<String, String>,
    references: HashMap<String, String>,
}

impl Sources {
    fn check(&self, scope: &Scope, docs: &[MemoryDocument]) -> Result<()> {
        if self.scope.as_ref() != Some(scope) {
            bail!("retrieval session scope changed");
        }
        for doc in docs {
            if self.generation.is_empty()
                || doc.user_id != scope.user_id
                || doc.workspace_id != scope.workspace_id
                || !doc.partition_id.is_empty()
                || doc.id.is_empty()
                || !matches!(doc.status.as_str(), "active" | "current")
                || (doc.memory_type != MemoryType::KeyMemory
                    && (doc.generation_id != self.generation
                        || !self.windows.contains_key(&doc.conversation_id)))
                || doc
                    .source_refs
                    .iter()
                    .any(|r| r.workspace_id != scope.workspace_id)
            {
                bail!("unverified retrieval scope");
            }
            if doc.memory_type != MemoryType::KeyMemory
                && self.documents.get(&doc.id) != Some(&proof::fingerprint(doc)?)
            {
                bail!("retrieved document differs from verified history");
            }
        }
        Ok(())
    }

    // Called only after context admission. Neither annotations nor reference IDs participate in retrieval.
    pub fn rendered_refs(&self, selected: &[MemoryDocument]) -> Vec<String> {
        let mut seen = HashSet::new();
        selected
            .iter()
            .filter(|doc| doc.memory_type == MemoryType::Segment)
            .flat_map(|doc| &doc.source_refs)
            .filter_map(|r| self.references.get(&r.message_id))
            .filter(|id| seen.insert(*id))
            .cloned()
            .collect()
    }
}
