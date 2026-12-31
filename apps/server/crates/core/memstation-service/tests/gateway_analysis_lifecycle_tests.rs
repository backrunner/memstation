//! Thorough tests for ProviderConfig/SystemConfig/ConnectionConfig/Settings,
//! Gateway proxy + multi-round ToolRuntime + Audit, Conversation finalization,
//! MemoryLLM + Analysis grounding/supersession/KV-prefix determinism,
//! Identity/APIKey auth & capability enforcement, Ingestion idempotency,
//! Lifecycle forget + DeletionJournal + probe, MemoryGeneration rebuild, Multimodal,
//! AdminService, AiUsageService, and full Services::build wiring.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use memstation_cache::JsonStore;
use memstation_config::{AesGcmEncryptor, Config, MultimodalConfig};
use memstation_domain::{
    AICall, AIUsageQuery, AccessContext, CAPABILITY_EVENTS_WRITE, CAPABILITY_GATEWAY,
    CAPABILITY_MEMORY_EDIT, CAPABILITY_MEMORY_FORGET, CAPABILITY_MEMORY_READ,
    CAPABILITY_SOURCES_RETRACT, CAPABILITY_USAGE_READ, CandidateInput, ContentBlock,
    ContentBlockType, ConversationRecord, DomainError, DomainResult, ForgetSelector, IngestBatch,
    Integration, MemoryDocument, MemoryType, MessageRole, Mode, Protocol, Provider, SourceEvent,
    SourcePart, SourceRef, SourceSpeaker, StreamEvent, TaskMessage, ToolCall, UnifiedMessage,
    UnifiedRequest, UnifiedResponse, UsageRecord, Workspace, WorkspaceGrant, all_capabilities,
    personal_workspace_id,
};
use memstation_provider::{InputPreparer, ProviderAdapter, ProviderRegistry};
use memstation_service::{
    AiUsageService, AnalysisInput, AnalysisService, ApiKeyService, AuditService,
    ConnectionConfigService, ConnectionUpdateInput, ConversationService, CreateApiKeyOptions,
    CreateRebuildInput, GatewayService, IdentityService, IngestionService, LifecycleService,
    MemoryEngine, MemoryGenerationService, MemoryLlmGenerator, MemoryLlmRequest, MemoryService,
    MemoryWritePolicy, MultimodalService, ProviderConfigService, ProviderConfigUpdate,
    ProviderScope, ServiceDeps, Services, SettingsService, SystemConfigHooks, SystemConfigPatch,
    SystemConfigService, TaskPublisher, ToolRuntime, UserSettingsUpdate,
    processing_policy_from_config,
};
use memstation_store::{
    AICallRepository, DeletionJournal, FileDeletionJournal, InMemoryStore, InMemoryVectorStore,
    LocalBlobStore, MemoryRepository, OutboxRepository, VectorStore, VectorUpsert,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// Test helpers: Recording TaskPublisher, Scripted ProviderAdapter, Scripted MemoryLlm
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RecordingPublisher {
    tasks: Mutex<Vec<TaskMessage>>,
}

#[async_trait]
impl TaskPublisher for RecordingPublisher {
    async fn publish(&self, task: TaskMessage) -> DomainResult<()> {
        self.tasks.lock().push(task);
        Ok(())
    }
}

struct ScriptedChatAdapter {
    provider: Provider,
    turn: AtomicUsize,
}

#[async_trait]
impl ProviderAdapter for ScriptedChatAdapter {
    fn name(&self) -> Provider {
        self.provider.clone()
    }

    async fn complete(&self, req: &UnifiedRequest) -> Result<UnifiedResponse, DomainError> {
        let step = self.turn.fetch_add(1, Ordering::SeqCst);
        if step == 0 {
            // Round 0: model invokes write_key_memory (whitelisted) + write_key_memory (blocked)
            return Ok(UnifiedResponse {
                response_id: "resp-1".into(),
                protocol: req.protocol.clone(),
                provider: self.provider.clone(),
                model: req.model.clone(),
                message: UnifiedMessage {
                    role: MessageRole::Assistant,
                    tool_calls: vec![
                        ToolCall {
                            id: "call_ok".into(),
                            name: "write_key_memory".into(),
                            arguments: json!({
                                "key": "recent_conversation",
                                "value": "Discussed Rust service migration",
                                "category": "work",
                                "topics": ["deployment", "testing"]
                            }),
                        },
                        ToolCall {
                            id: "call_denied".into(),
                            name: "write_key_memory".into(),
                            arguments: json!({
                                "key": "forbidden_secret_key",
                                "value": "should fail whitelist"
                            }),
                        },
                        ToolCall {
                            id: "call_get".into(),
                            name: "get_key_memory".into(),
                            arguments: json!({ "key": "recent_conversation" }),
                        },
                    ],
                    ..Default::default()
                },
                usage: UsageRecord {
                    input_tokens: 50,
                    output_tokens: 20,
                    total_tokens: 70,
                    ..Default::default()
                },
                finish_reason: "tool_calls".into(),
                created_at: Utc::now(),
                raw: HashMap::new(),
            });
        }

        // Round 1: verify tool results were appended cleanly and return final answer.
        let tool_msgs: Vec<&UnifiedMessage> = req
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::Tool)
            .collect();
        assert_eq!(tool_msgs.len(), 3);
        assert_eq!(tool_msgs[0].tool_results[0].output["ok"], Value::Bool(true));
        assert_eq!(
            tool_msgs[1].tool_results[0].output["ok"],
            Value::Bool(false)
        );
        assert_eq!(tool_msgs[2].tool_results[0].output["total"], json!(1));

        Ok(UnifiedResponse {
            response_id: "resp-2".into(),
            protocol: req.protocol.clone(),
            provider: self.provider.clone(),
            model: req.model.clone(),
            message: UnifiedMessage {
                role: MessageRole::Assistant,
                text: "Saved recent conversation context.".into(),
                ..Default::default()
            },
            usage: UsageRecord {
                input_tokens: 80,
                output_tokens: 30,
                total_tokens: 110,
                ..Default::default()
            },
            finish_reason: "stop".into(),
            created_at: Utc::now(),
            raw: HashMap::new(),
        })
    }

    async fn stream(
        &self,
        req: &UnifiedRequest,
        _tx: mpsc::Sender<StreamEvent>,
    ) -> Result<UnifiedResponse, DomainError> {
        self.complete(req).await
    }
}

struct ScriptedLlm {
    responses: Mutex<Vec<DomainResult<Value>>>,
    captured_inputs: Mutex<Vec<String>>,
}

impl ScriptedLlm {
    fn new(responses: Vec<DomainResult<Value>>) -> Self {
        Self {
            responses: Mutex::new(responses),
            captured_inputs: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl MemoryLlmGenerator for ScriptedLlm {
    async fn generate(&self, request: &MemoryLlmRequest) -> DomainResult<Value> {
        self.captured_inputs.lock().push(request.input_json.clone());
        let mut queue = self.responses.lock();
        if queue.is_empty() {
            return Err(DomainError::Internal(
                "no scripted LLM response left".into(),
            ));
        }
        queue.remove(0)
    }

    fn generation_policy_id(&self) -> String {
        "scripted_v1".into()
    }
}

// ---------------------------------------------------------------------------
// 1. ProviderConfig, SystemConfig + reload hooks, ConnectionConfig, Settings
// ---------------------------------------------------------------------------

#[tokio::test]
async fn config_services_encrypted_overrides_and_live_reload_hooks() {
    let store = Arc::new(InMemoryStore::new());
    let cfg = Config::default();
    let enc = AesGcmEncryptor::new("test-master-key-123").unwrap();

    // ProviderConfigService: encrypted DB override + bootstrap reload + diagnostics
    let prov_svc = Arc::new(ProviderConfigService::from_config(
        &cfg,
        Some(Arc::clone(&store) as Arc<dyn memstation_store::ProviderConfigRepository>),
        Some(enc.clone()),
    ));
    let updated = prov_svc
        .update(
            ProviderScope::Gateway,
            Provider::OpenAICompatible,
            ProviderConfigUpdate {
                api_key: Some("sk-live-secret".into()),
                base_url: Some("https://proxy.example.com/v1".into()),
            },
        )
        .await
        .unwrap();
    assert!(updated.has_api_key);
    assert_eq!(updated.source, "override");

    // Re-bootstrap into a fresh instance and verify decryption matches.
    let prov_reloaded = Arc::new(ProviderConfigService::from_config(
        &cfg,
        Some(Arc::clone(&store) as Arc<dyn memstation_store::ProviderConfigRepository>),
        Some(enc.clone()),
    ));
    prov_reloaded.bootstrap().await.unwrap();
    let gw_resolver = prov_reloaded.resolver(ProviderScope::Gateway);
    let rt = gw_resolver
        .resolve(&Provider::OpenAICompatible)
        .await
        .unwrap();
    assert_eq!(rt.api_key, "sk-live-secret");
    assert_eq!(rt.base_url, "https://proxy.example.com/v1");

    let diags = prov_reloaded.diagnostics(
        &Provider::OpenAICompatible,
        &Provider::OpenAICompatible,
        60,
        60,
    );
    let openai_diag = diags
        .iter()
        .find(|d| d.scope == ProviderScope::Gateway && d.provider == Provider::OpenAICompatible)
        .unwrap();
    assert_eq!(openai_diag.status, "ready");

    // SystemConfigService: validation + persistence + atomic hooks
    let sys_svc = SystemConfigService::new(
        &cfg,
        processing_policy_from_config(&cfg.processing),
        Some(Arc::clone(&store) as Arc<dyn memstation_store::SystemConfigRepository>),
    );
    let hook_fired = Arc::new(Mutex::new(String::new()));
    let hook_ref = Arc::clone(&hook_fired);
    sys_svc.set_hooks(SystemConfigHooks {
        on_rerank_config: Some(Arc::new(move |m1, _m2, _k, _mult, _min, _max| {
            *hook_ref.lock() = m1;
        })),
        ..Default::default()
    });

    // Reject invalid rerank prefix
    assert!(
        sys_svc
            .update(SystemConfigPatch {
                rerank_model: Some("openai:gpt-4o".into()),
                ..Default::default()
            })
            .await
            .is_err()
    );

    // Valid rerank model updates snapshot and triggers hook atomically!
    let snap = sys_svc
        .update(SystemConfigPatch {
            rerank_model: Some("mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8".into()),
            memory_relation_max_hops: Some(3),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        snap.rerank_model,
        "mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8"
    );
    assert_eq!(snap.memory_relation_max_hops, 3);
    assert_eq!(
        *hook_fired.lock(),
        "mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8"
    );

    // ConnectionConfigService masks password cleanly
    let conn_svc =
        ConnectionConfigService::new("postgres://admin:supersecret@db.internal:5432/mem");
    let csnap = conn_svc.snapshot();
    assert!(csnap.database.configured);
    assert!(!csnap.database.display.contains("supersecret"));
    assert!(csnap.database.display.contains("****"));
    let cleared = conn_svc
        .update(ConnectionUpdateInput {
            url: Some("postgres://u:pw@localhost:5432/mem2".into()),
            clear: false,
        })
        .unwrap();
    assert_eq!(cleared.database.source, "override");
    assert!(!cleared.database.display.contains("pw"));

    // SettingsService: per-user encrypted embedding key + cache invalidation
    let set_svc = SettingsService::new(
        Arc::clone(&store) as Arc<dyn memstation_store::SettingsRepository>,
        &cfg,
        Some(enc),
        Some(JsonStore::in_memory(Duration::from_secs(60))),
    );
    let s1 = set_svc
        .update_for_user(
            "u1",
            UserSettingsUpdate {
                chat_model: Some("anthropic:claude-sonnet-4".into()),
                embedding_api_key: Some("sk-user-embed".into()),
                tool_write_enabled: Some(true),
                max_injection_tokens: Some(4096),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(s1.chat_model, "anthropic:claude-sonnet-4");
    assert!(s1.embedding_api_key_configured);
    let emb_rt = set_svc.resolve_embedding_runtime("u1").await.unwrap();
    assert_eq!(emb_rt.api_key, "sk-user-embed");
    assert!(emb_rt.has_user_api_key);
}

// ---------------------------------------------------------------------------
// 2. Gateway proxy + multi-round ToolRuntime (read + whitelisted write + audit)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn explicit_chat_prefix_survives_preflight_and_keeps_the_cloud_tag() {
    let store = Arc::new(InMemoryStore::new());
    let gateway = GatewayService::new(
        Arc::new(ProviderRegistry::new(Provider::Anthropic, vec![])),
        Arc::new(MemoryEngine::new(store.clone(), None, None)),
        Arc::new(ConversationService::new(store, 32, 64_000)),
        None,
        Provider::Anthropic,
    );
    let req = UnifiedRequest {
        protocol: Protocol::OpenAIChat,
        model: "openai_compatible:fixture-flash:revision-cloud".into(),
        reasoning_effort: "low".into(),
        ..Default::default()
    };
    let preflight = gateway.resolve_request_defaults(None, req).await.unwrap();
    let resolved = gateway
        .resolve_request_defaults(None, preflight)
        .await
        .unwrap();
    assert_eq!(resolved.provider, Provider::OpenAICompatible);
    assert_eq!(resolved.model, "fixture-flash:revision-cloud");
    assert_eq!(resolved.reasoning_effort, "low");
}

#[tokio::test]
async fn gateway_proxy_multi_round_tools_audit_and_finalization() {
    let store = Arc::new(InMemoryStore::new());
    let ws = personal_workspace_id("u1");

    let adapter = Arc::new(ScriptedChatAdapter {
        provider: Provider::OpenAICompatible,
        turn: AtomicUsize::new(0),
    });
    let providers = Arc::new(ProviderRegistry::new(
        Provider::OpenAICompatible,
        vec![adapter as Arc<dyn ProviderAdapter>],
    ));
    let engine = Arc::new(MemoryEngine::new(
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        None,
        None,
    ));
    let mem_svc = Arc::new(MemoryService::new(
        Arc::clone(&engine),
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
    ));
    let audit = Arc::new(AuditService::new(
        Arc::clone(&store) as Arc<dyn memstation_store::AuditRepository>
    ));
    let conv_svc = Arc::new(ConversationService::new(
        Arc::clone(&store) as Arc<dyn memstation_store::ConversationRepository>,
        32,
        64_000,
    ));
    let tool_rt = Arc::new(ToolRuntime::new(
        Arc::clone(&mem_svc),
        Some(Arc::clone(&audit)),
        vec!["recent_conversation".into()],
        3,
    ));
    let gw = GatewayService::new(
        providers,
        engine,
        conv_svc,
        None,
        Provider::OpenAICompatible,
    )
    .with_tool_runtime(tool_rt);

    // Access denied when missing gateway.invoke
    let bad_access = AccessContext {
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        capabilities: vec![CAPABILITY_MEMORY_READ.into()],
        ..Default::default()
    };
    assert!(matches!(
        gw.proxy(Some(&bad_access), UnifiedRequest::default()).await,
        Err(DomainError::AccessDenied)
    ));

    // Resolve the final provider before injecting memory or sending to an adapter.
    let invalid = UnifiedRequest {
        protocol: Protocol::OpenAIChat,
        provider: Provider::Anthropic,
        reasoning_effort: "low".into(),
        ..Default::default()
    };
    assert!(matches!(
        gw.proxy(Some(&bad_access), invalid.clone()).await,
        Err(DomainError::AccessDenied)
    ));
    assert!(matches!(
        gw.proxy(None, invalid).await,
        Err(DomainError::Validation(_))
    ));

    // Full authorized proxy request with Mode::Inject, tools, write enabled, and end_conversation!
    let access = AccessContext {
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        agent_id: "agent-1".into(),
        capabilities: vec![
            CAPABILITY_GATEWAY.into(),
            CAPABILITY_MEMORY_READ.into(),
            CAPABILITY_MEMORY_EDIT.into(),
        ],
        ..Default::default()
    };
    let req = UnifiedRequest {
        conversation_id: "conv-tools".into(),
        protocol: Protocol::OpenAIChat,
        provider: Provider::OpenAICompatible,
        mode: Mode::Inject,
        model: "gpt-4o-mini".into(),
        inject_context: true,
        inject_tools: true,
        tool_write_enabled: true,
        end_conversation: true,
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: "Please remember our Rust migration".into(),
            ..Default::default()
        }],
        ..Default::default()
    };

    let (resp, _inj) = gw.proxy(Some(&access), req).await.unwrap();
    assert_eq!(resp.message.text, "Saved recent conversation context.");
    // Usage accumulated across both tool rounds (70 + 110 = 180)!
    assert_eq!(resp.usage.total_tokens, 180);

    // Whitelisted key was written & audited; non-whitelisted key was NOT written.
    let saved = mem_svc
        .get_key_memory("u1", &ws, "recent_conversation")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.value, "Discussed Rust service migration");
    assert!(
        mem_svc
            .get_key_memory("u1", &ws, "forbidden_secret_key")
            .await
            .unwrap()
            .is_none()
    );
    let audits = audit.list(10).await.unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].action, "tool_write_key_memory");

    // Conversation finalized and outbox event enqueued!
    let pending = store
        .pending(Utc::now() + chrono::Duration::seconds(5), 10)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].event_type, "conversation.finalized");
}

// ---------------------------------------------------------------------------
// 3. MemoryLLM + AnalysisService: 2-attempt correction, KV-prefix order, grounding, supersession
// ---------------------------------------------------------------------------

#[tokio::test]
async fn canonical_entities_keep_their_workspace_and_observed_provenance() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/observed_entities.json"
    ))
    .unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    let responses = cases.iter().map(|c| Ok(json!({
        "items":[{
            "key":"cedar", "type":"entity", "title":fixture["quote"],
            "status":"active", "entity_kind":c["kind"], "canonical_name":fixture["quote"],
            "content":fixture["statement"], "importance":1.0, "decay_factor":1.0, "confidence":0.9,
            "quotes":[{"source_id":"msg-1","text":fixture["quote"]}]
        }]
    }))).collect();
    let service = AnalysisService::new(Arc::new(ScriptedLlm::new(responses)), false);
    let mut identities = Vec::new();
    for case in cases {
        let workspace = case["workspace"].as_str().unwrap();
        let id = case["conversation"].as_str().unwrap();
        let result = service
            .analyze_conversation(&AnalysisInput {
                conversation: ConversationRecord {
                    workspace_id: workspace.into(),
                    user_id: "owner".into(),
                    conversation_id: id.into(),
                    messages: vec![UnifiedMessage {
                        role: MessageRole::User,
                        text: fixture["statement"].as_str().unwrap().into(),
                        source: case["observed"].as_bool().unwrap().then(|| {
                            memstation_domain::MessageSource {
                                message_id: format!("message-{id}"),
                                speaker_actor_id: "participant".into(),
                                occurred_at: "2026-02-07T10:00:00Z".into(),
                            }
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                generation_id: memstation_domain::MemoryGeneration::initial_id(workspace),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(result.generic_items.len(), 1);
        let doc = &result.generic_items[0];
        assert_eq!(doc.conversation_id, id);
        assert_eq!(doc.workspace_id, workspace);
        assert_eq!(doc.metadata["canonical_name"], fixture["quote"]);
        identities.push((doc.id.clone(), doc.node_id.clone()));
    }
    for (left, lhs) in cases.iter().enumerate() {
        for (right, rhs) in cases.iter().enumerate() {
            let merge = lhs["identity"] == rhs["identity"];
            assert_eq!(
                identities[left].0 == identities[right].0,
                merge,
                "{} vs {}",
                lhs["name"],
                rhs["name"]
            );
            assert_eq!(
                identities[left].1 == identities[right].1,
                merge,
                "{} vs {}",
                lhs["name"],
                rhs["name"]
            );
        }
    }
}

#[tokio::test]
async fn analysis_service_grounding_correction_supersession_and_kv_prefix_order() {
    let existing_fact = MemoryDocument {
        id: "fact-prev-city".into(),
        node_id: "node:fact:prev".into(),
        memory_type: MemoryType::Fact,
        content: "User lives in Seattle".into(),
        metadata: HashMap::from([
            ("fact_key".into(), Value::String("user.city".into())),
            ("subject".into(), Value::String("user".into())),
        ]),
        ..Default::default()
    };

    // Attempt 0 returns an ungrounded quote (fails validation) -> Attempt 1 corrects it!
    let llm = Arc::new(ScriptedLlm::new(vec![
        Ok(json!({
            "facts": [{
                "key": "user.city",
                "category": "location",
                "content": "User moved to Tokyo",
                "subject": "user",
                "importance": 1.4,
                "decay_factor": 1.0,
                "confidence": 0.95,
                "supersedes": ["fact-prev-city"],
                "quotes": [{ "source_id": "msg-1", "text": "HALLUCINATED QUOTE" }]
            }],
            "impression": null,
            "items": [],
            "episodes": [],
            "relations": []
        })),
        Ok(json!({
            "facts": [{
                "key": "user.city",
                "category": "location",
                "content": "User moved to Tokyo",
                "subject": "user",
                "importance": 1.4,
                "decay_factor": 1.0,
                "confidence": 0.95,
                "supersedes": ["fact-prev-city"],
                "quotes": [{ "source_id": "msg-1", "text": "I just moved to Tokyo last week" }]
            }],
            "impression": {
                "content": "Enthusiastic about Tokyo",
                "subject": "user",
                "importance": 1.1,
                "decay_factor": 1.0,
                "confidence": 0.85,
                "quotes": [{ "source_id": "msg-1", "text": "I just moved to Tokyo last week" }]
            },
            "items": [],
            "episodes": [],
            "relations": []
        })),
    ]));

    let svc = AnalysisService::new(Arc::clone(&llm) as Arc<dyn MemoryLlmGenerator>, false);
    let conv = ConversationRecord {
        conversation_id: "c-analysis".into(),
        user_id: "u1".into(),
        messages: vec![
            UnifiedMessage {
                role: MessageRole::User,
                text: "I just moved to Tokyo last week.".into(),
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::Assistant,
                text: "Congrats on moving to Tokyo!".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let res = svc
        .analyze_conversation(&AnalysisInput {
            user_id: "u1".into(),
            conversation_id: "c-analysis".into(),
            conversation: conv,
            summary: Some(MemoryDocument {
                content: "User relocated to Tokyo.".into(),
                ..Default::default()
            }),
            existing_facts: vec![existing_fact],
            write_policy: MemoryWritePolicy::default(),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(res.facts.len(), 1);
    assert_eq!(res.facts[0].content, "User moved to Tokyo");
    assert!(res.impression.is_some());

    // Verify static KV-prefix field order: `"summary"` and `"existing_facts"` precede `"evidence_source_ids"` and `"sources"`!
    let captured = llm.captured_inputs.lock();
    assert_eq!(captured.len(), 2);
    let payload = &captured[0];
    let p_sum = payload.find("\"summary\"").unwrap();
    let p_ext = payload.find("\"existing_facts\"").unwrap();
    let p_ev = payload.find("\"evidence_source_ids\"").unwrap();
    let p_src = payload.find("\"sources\"").unwrap();
    assert!(p_sum < p_ext && p_ext < p_ev && p_src > p_ev);
}

#[tokio::test]
async fn analysis_service_passes_session_timestamps_and_preserves_recording_vs_event_dates() {
    let llm = Arc::new(ScriptedLlm::new(vec![Ok(json!({
        "facts": [{
            "key": "kiln.firing.jan26",
            "category": "finance",
            "content": "User personally paid $52 for stoneware kiln firing on January 26, 2025.",
            "subject": "user",
            "subject_scope": "personal",
            "valid_from": "2025-01-26T00:00:00Z",
            "importance": 1.5,
            "decay_factor": 1.2,
            "confidence": 0.95,
            "quotes": [{ "source_id": "msg-1", "text": "$52 stoneware kiln firing fee I paid ten days ago on January 26" }]
        }],
        "impression": null,
        "items": [{
            "key": "kiln.refund.pending",
            "type": "event",
            "title": "Pending return claim",
            "status": "pending",
            "content": "Submitted $35 return claim pending inspection; no refund credited.",
            "subject": "user",
            "subject_scope": "personal",
            "importance": 1.2,
            "decay_factor": 1.0,
            "confidence": 0.92,
            "quotes": [{ "source_id": "msg-1", "text": "$35 return claim is still pending inspection" }]
        }],
        "episodes": [],
        "relations": []
    }))]));

    let svc = AnalysisService::new(Arc::clone(&llm) as Arc<dyn MemoryLlmGenerator>, false);
    let session_dt: chrono::DateTime<chrono::Utc> = "2025-02-05T14:00:00Z".parse().unwrap();
    let conv = ConversationRecord {
        conversation_id: "conv-dated".into(),
        user_id: "u1".into(),
        created_at: session_dt,
        updated_at: session_dt,
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: "Received the delayed receipt today for the $52 stoneware kiln firing fee I paid ten days ago on January 26; my $35 return claim is still pending inspection.".into(),
            source: Some(memstation_domain::MessageSource {
                message_id: "m1".into(),
                speaker_actor_id: "u1".into(),
                occurred_at: "2025-02-05T14:05:00Z".into(),
            }),
            ..Default::default()
        }],
        ..Default::default()
    };

    let res = svc
        .analyze_conversation(&AnalysisInput {
            user_id: "u1".into(),
            conversation_id: "conv-dated".into(),
            conversation: conv,
            ..Default::default()
        })
        .await
        .unwrap();

    let captured = llm.captured_inputs.lock();
    assert_eq!(captured.len(), 1);
    let payload = &captured[0];
    let p_sum = payload.find("\"summary\"").unwrap();
    let p_ext = payload.find("\"existing_facts\"").unwrap();
    let p_ses = payload
        .find("\"session_time\":\"2025-02-05T14:00:00+00:00\"")
        .unwrap();
    let p_ev = payload.find("\"evidence_source_ids\"").unwrap();
    let p_occ = payload
        .find("\"occurred_at\":\"2025-02-05T14:05:00+00:00\"")
        .unwrap();
    assert!(p_sum < p_ext && p_ext < p_ses && p_ses < p_ev && p_ev < p_occ);

    assert_eq!(res.facts.len(), 1);
    let fact = &res.facts[0];
    assert_eq!(fact.metadata["source_session_time"], json!("2025-02-05"));
    assert_eq!(fact.metadata["subject_scope"], json!("personal"));
    assert_eq!(
        fact.created_at,
        "2025-02-05T14:05:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap()
    );
    assert_eq!(
        fact.activity_at,
        Some("2025-01-26T00:00:00Z".parse().unwrap())
    );

    assert_eq!(res.generic_items.len(), 1);
    let ev = &res.generic_items[0];
    assert_eq!(ev.metadata["source_session_time"], json!("2025-02-05"));
    assert_eq!(ev.metadata["status"], json!("pending"));
    assert_eq!(
        ev.activity_at,
        Some("2025-02-05T14:05:00Z".parse().unwrap())
    );
}

// ---------------------------------------------------------------------------
// 4. Identity + API Key auth & dynamic capability intersection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn identity_and_api_key_auth_capability_intersection_and_revocation() {
    let store = Arc::new(InMemoryStore::new());
    let identity = Arc::new(IdentityService::new(
        Arc::clone(&store) as Arc<dyn memstation_store::IdentityRepository>
    ));
    let keys = ApiKeyService::new(
        Arc::clone(&store) as Arc<dyn memstation_store::APIKeyRepository>,
        Arc::clone(&identity),
    );

    let ws = identity
        .create_workspace(Workspace {
            user_id: "u1".into(),
            name: "Core".into(),
            kind: "project".into(),
            capabilities: all_capabilities(),
            ..Default::default()
        })
        .await
        .unwrap();

    let agent = identity
        .create_agent(
            "u1",
            "Assistant",
            Some(&ws.id),
            Some(vec![
                CAPABILITY_GATEWAY.into(),
                CAPABILITY_MEMORY_READ.into(),
                CAPABILITY_MEMORY_EDIT.into(),
            ]),
        )
        .await
        .unwrap();

    // Cannot mint a credential exceeding the agent's grant!
    assert!(matches!(
        keys.create(
            "u1",
            CreateApiKeyOptions {
                workspace_id: ws.id.clone(),
                agent_id: agent.agent.id.clone(),
                name: "TooWide".into(),
                capabilities: Some(vec![CAPABILITY_MEMORY_FORGET.into()]),
                expires_at: None,
            }
        )
        .await,
        Err(DomainError::AccessDenied)
    ));

    let (cred, raw_secret) = keys
        .create(
            "u1",
            CreateApiKeyOptions {
                workspace_id: ws.id.clone(),
                agent_id: agent.agent.id.clone(),
                name: "Primary".into(),
                capabilities: Some(vec![
                    CAPABILITY_GATEWAY.into(),
                    CAPABILITY_MEMORY_READ.into(),
                ]),
                expires_at: None,
            },
        )
        .await
        .unwrap();

    let ctx = keys.authenticate_raw(&raw_secret).await.unwrap();
    assert_eq!(ctx.user_id, "u1");
    assert!(ctx.allows(CAPABILITY_GATEWAY));
    assert!(ctx.allows(CAPABILITY_MEMORY_READ));
    assert!(!ctx.allows(CAPABILITY_MEMORY_EDIT));

    // Narrowing agent grant dynamically narrows live authentication!
    identity
        .set_grant(WorkspaceGrant {
            user_id: "u1".into(),
            workspace_id: ws.id.clone(),
            agent_id: agent.agent.id.clone(),
            capabilities: vec![CAPABILITY_MEMORY_READ.into()],
            revision: 1,
        })
        .await
        .unwrap();
    let narrowed = keys.authenticate_raw(&raw_secret).await.unwrap();
    assert!(!narrowed.allows(CAPABILITY_GATEWAY));
    assert!(narrowed.allows(CAPABILITY_MEMORY_READ));

    // Revocation immediately blocks auth!
    keys.revoke("u1", &cred.id).await.unwrap();
    assert!(matches!(
        keys.authenticate_raw(&raw_secret).await,
        Err(DomainError::Unauthorized(_))
    ));
}

// ---------------------------------------------------------------------------
// 5. Ingestion idempotency, Lifecycle forget + DeletionJournal, MemoryGen rebuild, Multimodal
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ingestion_lifecycle_deletion_journal_memorygen_and_multimodal() {
    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let publisher = Arc::new(RecordingPublisher::default());

    let tmp_dir =
        std::env::temp_dir().join(format!("memstation-svc-test-{}", uuid::Uuid::new_v4()));
    let journal_path = tmp_dir.join("deletion-journal.jsonl");
    let journal = Arc::new(FileDeletionJournal::new(&journal_path, "journal-secret-key").unwrap());
    let dep_id = journal.initialize(None).await.unwrap();
    assert!(!dep_id.is_empty());

    let identity =
        IdentityService::new(Arc::clone(&store) as Arc<dyn memstation_store::IdentityRepository>);
    let ws = identity
        .ensure_personal_workspace("u1", "Alice")
        .await
        .unwrap();
    let integ = identity
        .create_integration(Integration {
            user_id: "u1".into(),
            workspace_id: ws.id.clone(),
            name: "Chat".into(),
            kind: "slack".into(),
            external_space_id: "C-1".into(),
            agent_id: "a-1".into(),
            allowed_event_types: vec!["message.created".into()],
            ..Default::default()
        })
        .await
        .unwrap();

    let access = AccessContext {
        user_id: "u1".into(),
        workspace_id: ws.id.clone(),
        agent_id: "a-1".into(),
        capabilities: vec![
            CAPABILITY_EVENTS_WRITE.into(),
            CAPABILITY_MEMORY_READ.into(),
            CAPABILITY_MEMORY_FORGET.into(),
            CAPABILITY_SOURCES_RETRACT.into(),
            CAPABILITY_USAGE_READ.into(),
        ],
        is_admin: true,
        ..Default::default()
    };

    // Ingestion idempotency
    let ingest = IngestionService::new(
        Arc::clone(&store) as Arc<dyn memstation_store::IngestionRepository>,
        Some(Arc::clone(&store) as Arc<dyn memstation_store::MediaRepository>),
        8192,
    );
    let batch = IngestBatch {
        workspace_id: ws.id.clone(),
        integration_id: integ.id.clone(),
        external_space_id: "C-1".into(),
        events: vec![SourceEvent {
            event_id: "e-1".into(),
            event_type: "message.created".into(),
            source_message_id: "m-1".into(),
            source_revision: 1,
            speaker: Some(SourceSpeaker {
                external_id: "ext-u1".into(),
                kind: "human".into(),
                display_name: "Alice".into(),
                ..Default::default()
            }),
            parts: vec![SourcePart {
                part_type: "text".into(),
                text: "Hello workspace".into(),
                ..Default::default()
            }],
            occurred_at: Utc::now().to_rfc3339(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let r1 = ingest
        .observe(&access, "idem-key-1", batch.clone())
        .await
        .unwrap();
    let r2 = ingest.observe(&access, "idem-key-1", batch).await.unwrap();
    assert_eq!(r1.id, r2.id);

    // Lifecycle candidate propose -> approve -> forget with DeletionJournal + vector/doc removal!
    let lifecycle = LifecycleService::new(
        Arc::clone(&store) as Arc<dyn memstation_store::LifecycleRepository>,
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        Some(Arc::clone(&vectors) as Arc<dyn VectorStore>),
        Some(Arc::clone(&journal) as Arc<dyn DeletionJournal>),
        Some(Arc::clone(&publisher) as Arc<dyn TaskPublisher>),
    );

    let cand = lifecycle
        .propose(
            &access,
            CandidateInput {
                kind: "fact".into(),
                content: "Sensitive token note".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let approved = lifecycle
        .decide(&access, &cand.id, cand.revision, "approve")
        .await
        .unwrap();
    assert_eq!(approved.status, "approved");
    assert!(!approved.result_node_id.is_empty());

    vectors
        .upsert_embedding(VectorUpsert {
            user_id: "u1".into(),
            workspace_id: ws.id.clone(),
            node_id: approved.result_node_id.clone(),
            node_type: MemoryType::Fact,
            vector: vec![1.0, 0.0],
            ..Default::default()
        })
        .await
        .unwrap();

    let op = lifecycle
        .forget(
            &access,
            ForgetSelector {
                node_ids: vec![approved.result_node_id.clone()],
                ..Default::default()
            },
            "forget-key-1",
        )
        .await
        .unwrap();
    assert!(op.journal_persisted);
    assert!(op.read_blocked);
    assert!(op.online_cleaned);
    assert_eq!(op.status, "completed");

    // Journal chain verifies cleanly with 1 recorded deletion intent!
    assert_eq!(journal.verify_chain().await.unwrap(), dep_id);
    assert_eq!(journal.list_entries().await.unwrap().len(), 1);

    // Retract validates source_refs-only constraint
    let retract_op = lifecycle
        .retract(
            &access,
            ForgetSelector {
                source_refs: vec![SourceRef {
                    workspace_id: ws.id.clone(),
                    message_id: "m-1".into(),
                    revision: 1,
                    part_index: 0,
                    span: None,
                }],
                ..Default::default()
            },
            "retract-key-1",
        )
        .await
        .unwrap();
    assert!(retract_op.journal_persisted);
    assert_eq!(retract_op.status, "pending");
    assert!(!retract_op.online_cleaned);

    for (n, workspace, partition) in [
        ("a", &ws.id[..], ""),
        ("b", "other", ""),
        ("c", &ws.id[..], "private"),
    ] {
        store
            .store_document(MemoryDocument {
                id: format!("export-{n}"),
                user_id: "u1".into(),
                workspace_id: workspace.into(),
                partition_id: partition.into(),
                content: n.into(),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let result = lifecycle
        .export(&access, "export-1")
        .await
        .unwrap()
        .result
        .unwrap();
    let exported = result["documents"].as_array().unwrap();
    assert_eq!(exported.len(), 1);
    assert_eq!(exported[0]["id"], "export-a");
    assert!(matches!(
        lifecycle
            .forget(
                &access,
                ForgetSelector {
                    node_ids: vec!["node:fact:export-b".into()],
                    ..Default::default()
                },
                "other-scope"
            )
            .await,
        Err(DomainError::AccessNotFound)
    ));
    assert!(
        store
            .get_document("u1", "export-b", MemoryType::Fact)
            .await
            .is_ok()
    );

    // Probe reports ready capabilities & switches to memory-disabled when barrier fails!
    let caps_ok = lifecycle.probe(&access, "1.0.0");
    assert_eq!(caps_ok.status, "ready");
    assert_eq!(caps_ok.capabilities.get("forget"), Some(&true));
    lifecycle.set_ready_check(Arc::new(|| false));
    let caps_down = lifecycle.probe(&access, "1.0.0");
    assert_eq!(caps_down.status, "memory-disabled");
    assert_eq!(caps_down.capabilities.get("forget"), Some(&false));

    // MemoryGenerationService: snapshot capture + rebuild + activation
    let gen_svc = MemoryGenerationService::new(
        Arc::clone(&store) as Arc<dyn memstation_store::MemoryGenerationRepository>,
        "mlx:embed-0.6B",
        Some(Arc::clone(&publisher) as Arc<dyn TaskPublisher>),
    );
    let active1 = gen_svc.ensure_active("u1", &ws.id).await.unwrap();
    assert!(active1.is_active);

    let conv = ConversationRecord {
        conversation_id: "conv-snap".into(),
        user_id: "u1".into(),
        workspace_id: ws.id.clone(),
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: "Snapshot me".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (snap1, created1) = gen_svc.capture_source_snapshot(&conv).await.unwrap();
    let (snap2, created2) = gen_svc.capture_source_snapshot(&conv).await.unwrap();
    assert!(created1);
    assert!(!created2);
    assert_eq!(snap1.snapshot_id, snap2.snapshot_id);

    let (rebuilt, sources) = gen_svc
        .create_rebuild(CreateRebuildInput {
            user_id: "u1".into(),
            workspace_id: ws.id.clone(),
            scope: "conversation".into(),
            conversation_id: "conv-snap".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(sources.len(), 1);
    assert!(!rebuilt.is_active);
    assert!(matches!(
        gen_svc
            .activate_generation("u1", &ws.id, &rebuilt.generation_id)
            .await,
        Err(memstation_domain::DomainError::Conflict(_))
    ));
    assert_eq!(
        gen_svc
            .ensure_active("u1", &ws.id)
            .await
            .unwrap()
            .generation_id,
        active1.generation_id
    );
    assert!(
        publisher
            .tasks
            .lock()
            .iter()
            .any(|t| t.task_type == "memory.generation.rebuild")
    );

    // MultimodalService upload + InputPreparer base64 hydration
    let blob_store = Arc::new(LocalBlobStore::new(tmp_dir.join("blobs")).unwrap());
    let mm = MultimodalService::new(
        Arc::clone(&store) as Arc<dyn memstation_store::MediaRepository>,
        Some(blob_store),
        MultimodalConfig::default(),
    );
    let blob = mm
        .save_upload(
            "u1",
            &ws.id,
            "note.png",
            "image/png",
            b"fake-png-bytes",
            HashMap::new(),
        )
        .await
        .unwrap();
    let hydrated = mm
        .prepare(UnifiedRequest {
            user_id: "u1".into(),
            workspace_id: ws.id.clone(),
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                blocks: vec![ContentBlock {
                    block_type: ContentBlockType::Image,
                    blob_id: blob.blob_id.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        hydrated.messages[0].blocks[0]
            .source_url
            .starts_with("data:image/png;base64,")
    );

    // AiUsageService report aggregation
    let ai_call = AICall {
        id: "call-1".into(),
        user_id: "u1".into(),
        workspace_id: ws.id.clone(),
        role: "rerank".into(),
        stage: "rerank".into(),
        model_alias: "qwen3-reranker".into(),
        status: "complete".into(),
        input_tokens: 100,
        output_tokens: 0,
        duration_ms: 15,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        ..Default::default()
    };
    store.start_ai_call(ai_call.clone()).await.unwrap();
    store.finish_ai_call(ai_call).await.unwrap();
    let usage_svc = AiUsageService::new(Arc::clone(&store) as Arc<dyn AICallRepository>, None);
    let report = usage_svc
        .report(&access, AIUsageQuery::default())
        .await
        .unwrap();
    assert_eq!(report.total_calls, 1);
    assert_eq!(report.complete_calls, 1);
    assert_eq!(report.input_tokens, 100);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

// ---------------------------------------------------------------------------
// 6. Full Services::build wiring + AdminService smoke test
// ---------------------------------------------------------------------------

#[tokio::test]
async fn services_bundle_wiring_and_admin_overview() {
    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());

    let services = Services::build(ServiceDeps {
        config: Config::default(),
        memory_repo: Arc::clone(&store) as Arc<dyn MemoryRepository>,
        conversation_repo: Arc::clone(&store) as Arc<dyn memstation_store::ConversationRepository>,
        vector_store: Some(vectors),
        api_key_repo: Arc::clone(&store) as Arc<dyn memstation_store::APIKeyRepository>,
        user_repo: Arc::clone(&store) as Arc<dyn memstation_store::UserRepository>,
        settings_repo: Arc::clone(&store) as Arc<dyn memstation_store::SettingsRepository>,
        audit_repo: Arc::clone(&store) as Arc<dyn memstation_store::AuditRepository>,
        ingestion_repo: Arc::clone(&store) as Arc<dyn memstation_store::IngestionRepository>,
        lifecycle_repo: Arc::clone(&store) as Arc<dyn memstation_store::LifecycleRepository>,
        identity_repo: Arc::clone(&store) as Arc<dyn memstation_store::IdentityRepository>,
        generation_repo: Arc::clone(&store)
            as Arc<dyn memstation_store::MemoryGenerationRepository>,
        ai_call_repo: Arc::clone(&store) as Arc<dyn AICallRepository>,
        media_repo: Arc::clone(&store) as Arc<dyn memstation_store::MediaRepository>,
        system_config_repo: Some(
            Arc::clone(&store) as Arc<dyn memstation_store::SystemConfigRepository>
        ),
        provider_config_repo: Some(
            Arc::clone(&store) as Arc<dyn memstation_store::ProviderConfigRepository>
        ),
        blob_store: None,
        deletion_journal: None,
        cache: Some(JsonStore::in_memory(Duration::from_secs(120))),
        local_runtime: None,
        span_extractor: None,
        task_publisher: None,
        model_registry: None,
        rate_limiter: None,
    })
    .unwrap();

    services.bootstrap().await.unwrap();
    let admin_user = services.users.ensure_default_admin("Admin").await.unwrap();
    assert_eq!(admin_user.id, "admin");

    // Updating SystemConfig live-updates MemoryEngine rerank config via hook!
    services
        .system_config
        .update(SystemConfigPatch {
            rerank_model: Some("mlx:Qwen3-Reranker-0.6B".into()),
            memory_relation_max_hops: Some(4),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        services.memory_engine.rerank_config().model,
        "mlx:Qwen3-Reranker-0.6B"
    );
    assert_eq!(services.memory_engine.relation_recall_config().max_hops, 4);

    let overview = services.admin.overview("admin", "").await.unwrap();
    assert!(overview.models_count >= 3);
    let detail = services.admin.get_user("admin").await.unwrap();
    assert_eq!(detail.user.id, "admin");
}

#[tokio::test]
async fn gateway_proxy_stream_emits_events_for_managed_tool_rounds() {
    let store = Arc::new(InMemoryStore::new());
    let ws = personal_workspace_id("u1");

    let adapter = Arc::new(ScriptedChatAdapter {
        provider: Provider::OpenAICompatible,
        turn: AtomicUsize::new(0),
    });
    let providers = Arc::new(ProviderRegistry::new(
        Provider::OpenAICompatible,
        vec![adapter as Arc<dyn ProviderAdapter>],
    ));
    let engine = Arc::new(MemoryEngine::new(
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        None,
        None,
    ));
    let mem_svc = Arc::new(MemoryService::new(
        Arc::clone(&engine),
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
    ));
    let conv_svc = Arc::new(ConversationService::new(
        Arc::clone(&store) as Arc<dyn memstation_store::ConversationRepository>,
        32,
        64_000,
    ));
    let tool_rt = Arc::new(ToolRuntime::new(
        mem_svc,
        None,
        vec!["recent_conversation".into()],
        3,
    ));
    let gw = GatewayService::new(
        providers,
        engine,
        conv_svc,
        None,
        Provider::OpenAICompatible,
    )
    .with_tool_runtime(tool_rt);

    let access = AccessContext {
        user_id: "u1".into(),
        workspace_id: ws,
        agent_id: "a1".into(),
        capabilities: vec![
            CAPABILITY_GATEWAY.into(),
            CAPABILITY_MEMORY_READ.into(),
            CAPABILITY_MEMORY_EDIT.into(),
        ],
        ..Default::default()
    };

    let (tx, mut rx) = mpsc::channel(16);
    let req = UnifiedRequest {
        conversation_id: "conv-stream".into(),
        mode: Mode::Inject,
        inject_tools: true,
        tool_write_enabled: true,
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: "Stream with tools".into(),
            ..Default::default()
        }],
        ..Default::default()
    };

    let (resp, _) = gw.proxy_stream(Some(&access), req, tx).await.unwrap();
    assert_eq!(resp.message.text, "Saved recent conversation context.");

    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.push(ev);
    }
    assert_eq!(events.len(), 3);
    assert_eq!(events[1].delta, "Saved recent conversation context.");
    assert_eq!(events[2].usage.as_ref().unwrap().total_tokens, 180);
}

#[tokio::test]
async fn analysis_chunked_summary_score_memory_and_assistant_quote_rejection() {
    // 1. Multi-chunk summarization + merge
    let long_text = "alpha beta gamma ".repeat(1200); // > 16 KiB to force >= 2 chunks
    let sum_llm = Arc::new(ScriptedLlm::new(vec![
        Ok(json!({
            "summary": "Chunk 1 summary",
            "topic_label": "architecture",
            "keywords": ["rust", "chunk1"],
            "importance": 1.2,
            "decay_factor": 1.0
        })),
        Ok(json!({
            "summary": "Chunk 2 summary",
            "topic_label": "architecture",
            "keywords": ["storage", "chunk2"],
            "importance": 1.3,
            "decay_factor": 1.1
        })),
        Ok(json!({
            "summary": "Merged conversation summary",
            "topic_label": "architecture",
            "keywords": ["rust", "storage"],
            "importance": 1.4,
            "decay_factor": 1.2
        })),
        Ok(json!({
            "importance": 1.5,
            "decay_factor": 1.8
        })),
    ]));
    let sum_svc = AnalysisService::new(sum_llm, false);
    let conv = ConversationRecord {
        conversation_id: "c-long".into(),
        user_id: "u1".into(),
        messages: vec![
            UnifiedMessage {
                role: MessageRole::User,
                text: long_text.clone(),
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::User,
                text: long_text,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let merged = sum_svc.summarize_conversation("u1", &conv).await.unwrap();
    assert_eq!(merged.summary, "Merged conversation summary");
    assert_eq!(merged.chunk_count, 2);

    let score = sum_svc
        .score_memory("u1", &MemoryType::Fact, "User prefers Rust")
        .await
        .unwrap();
    assert!((score.importance - 1.5).abs() < 1e-9);
    assert!((score.decay_factor - 1.8).abs() < 1e-9);

    // 2. Reject citing assistant message (context_only) on both attempts!
    let bad_quote = json!({
        "facts": [{
            "key": "user.pref",
            "category": "preference",
            "content": "Assistant invented fact",
            "subject": "user",
            "importance": 1.0,
            "decay_factor": 1.0,
            "confidence": 0.9,
            "quotes": [{ "source_id": "msg-2", "text": "I assume you like Go" }]
        }],
        "impression": null,
        "items": [],
        "episodes": [],
        "relations": []
    });
    let bad_llm = Arc::new(ScriptedLlm::new(vec![Ok(bad_quote.clone()), Ok(bad_quote)]));
    let bad_svc = AnalysisService::new(bad_llm, false);
    let conv_asst = ConversationRecord {
        conversation_id: "c-asst".into(),
        user_id: "u1".into(),
        messages: vec![
            UnifiedMessage {
                role: MessageRole::User,
                text: "Hello there".into(),
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::Assistant,
                text: "I assume you like Go".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let err = bad_svc
        .analyze_conversation(&AnalysisInput {
            user_id: "u1".into(),
            conversation_id: "c-asst".into(),
            conversation: conv_asst,
            ..Default::default()
        })
        .await;
    assert!(err.is_err());
}

#[tokio::test]
async fn memory_control_service_admin_enforcement_and_job_replay() {
    use memstation_domain::MemoryJob;
    use memstation_service::MemoryControlService;
    use memstation_store::IngestionRepository;

    let store = Arc::new(InMemoryStore::new());
    let publisher = Arc::new(RecordingPublisher::default());
    let ws = personal_workspace_id("u1");

    let job = store
        .upsert_memory_job(MemoryJob {
            user_id: "u1".into(),
            workspace_id: ws.clone(),
            conversation_id: "c1".into(),
            task_type: "analysis.extract".into(),
            status: "failed".into(),
            attempt: 1,
            failure_code: "timeout".into(),
            generation_id: "gen-1".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    let ctrl = MemoryControlService::new(
        Arc::clone(&store) as Arc<dyn memstation_store::LifecycleRepository>,
        Arc::clone(&store) as Arc<dyn IngestionRepository>,
        Some(Arc::clone(&publisher) as Arc<dyn TaskPublisher>),
    );

    let non_admin = AccessContext {
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        is_admin: false,
        ..Default::default()
    };
    assert!(matches!(
        ctrl.overview(&non_admin, 20).await,
        Err(DomainError::AccessDenied)
    ));
    assert!(matches!(
        ctrl.replay_job(&non_admin, &job.id).await,
        Err(DomainError::AccessDenied)
    ));

    let admin = AccessContext {
        user_id: "u1".into(),
        workspace_id: ws.clone(),
        is_admin: true,
        ..Default::default()
    };
    let ov = ctrl.overview(&admin, 20).await.unwrap();
    assert_eq!(ov.jobs.len(), 1);

    ctrl.replay_job(&admin, &job.id).await.unwrap();
    assert_eq!(publisher.tasks.lock().len(), 1);
    assert_eq!(publisher.tasks.lock()[0].task_type, "analysis.extract");
    let jobs = store
        .list_memory_jobs("u1", &ws, Some("queued"), 10)
        .await
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].attempt, 2);
}

struct CapturingAdapter {
    provider: Provider,
    captured: Mutex<Vec<UnifiedRequest>>,
    responses: Mutex<Vec<UnifiedResponse>>,
}

#[async_trait]
impl ProviderAdapter for CapturingAdapter {
    fn name(&self) -> Provider {
        self.provider.clone()
    }

    async fn complete(&self, req: &UnifiedRequest) -> Result<UnifiedResponse, DomainError> {
        self.captured.lock().push(req.clone());
        let mut q = self.responses.lock();
        if q.is_empty() {
            return Ok(UnifiedResponse {
                response_id: "resp-default".into(),
                protocol: req.protocol.clone(),
                provider: self.provider.clone(),
                model: req.model.clone(),
                message: UnifiedMessage {
                    role: MessageRole::Assistant,
                    text: "ok".into(),
                    ..Default::default()
                },
                usage: UsageRecord {
                    input_tokens: 120,
                    output_tokens: 20,
                    total_tokens: 140,
                    cached_input_tokens: 90,
                    cache_creation_tokens: 10,
                },
                finish_reason: "stop".into(),
                created_at: Utc::now(),
                raw: HashMap::new(),
            });
        }
        Ok(q.remove(0))
    }

    async fn stream(
        &self,
        req: &UnifiedRequest,
        _tx: mpsc::Sender<StreamEvent>,
    ) -> Result<UnifiedResponse, DomainError> {
        self.complete(req).await
    }
}

#[tokio::test]
async fn gateway_trailing_memory_injection_preserves_prefix_and_persists_cached_tokens() {
    use memstation_domain::MEMORY_CONTEXT_BLOCK_METADATA_KEY;
    use memstation_store::ConversationRepository;

    let store = Arc::new(InMemoryStore::new());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let ws = personal_workspace_id("u-kv");

    // Seed two searchable memories in the active generation so Turn 1 and Turn 2 retrieve different context.
    let gen_id = MemoryGenerationService::current_generation_id(&ws);
    let mut fact1 = MemoryDocument {
        id: "f-rust".into(),
        node_id: "n-rust".into(),
        generation_id: gen_id.clone(),
        user_id: "u-kv".into(),
        workspace_id: ws.clone(),
        memory_type: MemoryType::Fact,
        content: "User prefers Rust and Metal 4 for local inference.".into(),
        importance: 1.5,
        decay_factor: 1.0,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        ..Default::default()
    };
    fact1
        .metadata
        .insert("embedding_status".into(), json!("ready"));
    store.store_document(fact1).await.unwrap();

    let mut fact2 = MemoryDocument {
        id: "f-coffee".into(),
        node_id: "n-coffee".into(),
        generation_id: gen_id,
        user_id: "u-kv".into(),
        workspace_id: ws.clone(),
        memory_type: MemoryType::Fact,
        content: "User drinks pour-over Ethiopian coffee every morning.".into(),
        importance: 1.5,
        decay_factor: 1.0,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        ..Default::default()
    };
    fact2
        .metadata
        .insert("embedding_status".into(), json!("ready"));
    store.store_document(fact2).await.unwrap();

    let adapter = Arc::new(CapturingAdapter {
        provider: Provider::OpenAICompatible,
        captured: Mutex::new(Vec::new()),
        responses: Mutex::new(Vec::new()),
    });
    let providers = Arc::new(ProviderRegistry::new(
        Provider::OpenAICompatible,
        vec![Arc::clone(&adapter) as Arc<dyn ProviderAdapter>],
    ));
    let engine = Arc::new(MemoryEngine::new(
        Arc::clone(&store) as Arc<dyn MemoryRepository>,
        Some(Arc::clone(&vectors) as Arc<dyn VectorStore>),
        None,
    ));
    let conv_svc = Arc::new(ConversationService::new(
        Arc::clone(&store) as Arc<dyn ConversationRepository>,
        10,
        10_000,
    ));
    let gw = GatewayService::new(
        providers,
        engine,
        Arc::clone(&conv_svc),
        None,
        Provider::OpenAICompatible,
    );

    let system_msg = UnifiedMessage {
        role: MessageRole::System,
        text: "You are a concise personal engineering assistant.".into(),
        blocks: vec![ContentBlock::text(
            "You are a concise personal engineering assistant.",
        )],
        ..Default::default()
    };

    // Turn 1
    let req1 = UnifiedRequest {
        user_id: "u-kv".into(),
        workspace_id: ws.clone(),
        conversation_id: "conv-kv-1".into(),
        provider: Provider::OpenAICompatible,
        model: "gpt-4o".into(),
        mode: Mode::Inject,
        inject_context: true,
        messages: vec![
            system_msg.clone(),
            UnifiedMessage {
                role: MessageRole::User,
                text: "What inference stack do I prefer in Rust?".into(),
                blocks: vec![ContentBlock::text(
                    "What inference stack do I prefer in Rust?",
                )],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let (resp1, inj1) = gw.proxy(None, req1).await.unwrap();
    assert!(!inj1.search.memories.is_empty());
    assert_eq!(resp1.usage.cached_input_tokens, 90);

    // Turn 2 appends history + new user turn about coffee
    let req2 = UnifiedRequest {
        user_id: "u-kv".into(),
        workspace_id: ws.clone(),
        conversation_id: "conv-kv-1".into(),
        provider: Provider::OpenAICompatible,
        model: "gpt-4o".into(),
        mode: Mode::Inject,
        inject_context: true,
        messages: vec![
            system_msg.clone(),
            UnifiedMessage {
                role: MessageRole::User,
                text: "What inference stack do I prefer in Rust?".into(),
                blocks: vec![ContentBlock::text(
                    "What inference stack do I prefer in Rust?",
                )],
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::Assistant,
                text: "You prefer Rust with Metal 4.".into(),
                blocks: vec![ContentBlock::text("You prefer Rust with Metal 4.")],
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::User,
                text: "What coffee do I drink in the morning?".into(),
                blocks: vec![ContentBlock::text("What coffee do I drink in the morning?")],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let _ = gw.proxy(None, req2).await.unwrap();

    let captured = adapter.captured.lock().clone();
    assert_eq!(captured.len(), 2);

    // 1) messages[0] MUST remain the caller's original System prompt (NEVER overwritten by [Memory Context]!)
    assert_eq!(captured[0].messages[0], system_msg);
    assert_eq!(captured[1].messages[0], system_msg);
    // 2) Turn 2's historical prefix (system + turn1 user + turn1 assistant) stays 100% clean & untouched!
    assert_eq!(
        captured[1].messages[1].text,
        "What inference stack do I prefer in Rust?"
    );
    assert_eq!(
        captured[1].messages[2].text,
        "You prefer Rust with Metal 4."
    );
    // 3) Dynamic [Memory Context] is attached ONLY to the trailing User message as a tagged block!
    let last_msg = captured[1].messages.last().unwrap();
    assert_eq!(last_msg.role, MessageRole::User);
    assert_eq!(last_msg.blocks.len(), 2);
    assert_eq!(
        last_msg.blocks[0]
            .metadata
            .get(MEMORY_CONTEXT_BLOCK_METADATA_KEY),
        Some(&json!(true))
    );
    assert!(last_msg.blocks[0].text.contains("[Memory Context]"));
    assert_eq!(
        last_msg.blocks[1].text,
        "What coffee do I drink in the morning?"
    );
    // 4) Both turns share the exact same deterministic prompt_cache_key (provider-scoped:
    // OpenAI gets prompt_cache_key + _auto_prompt_cache_key, NOT Anthropic cache_control).
    assert_eq!(
        captured[0].provider_metadata.get("prompt_cache_key"),
        captured[1].provider_metadata.get("prompt_cache_key")
    );
    assert!(
        captured[0]
            .provider_metadata
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("ms:gw:"))
    );
    assert_eq!(
        captured[0].provider_metadata.get("_auto_prompt_cache_key"),
        Some(&json!(true))
    );
    assert_eq!(captured[0].provider_metadata.get("cache_control"), None);

    // 5) Persisted conversation strips injected [Memory Context] cleanly so history stays pure!
    let saved_conv = store.get_conversation("u-kv", "conv-kv-1").await.unwrap();
    for msg in &saved_conv.messages {
        assert!(
            !msg.text.contains("[Memory Context]"),
            "injected memory context must not pollute persisted conversation messages: {:?}",
            msg.text
        );
    }

    // 6) Cached token metrics persist and aggregate cleanly in TokenUsageStats!
    let stats = store.get_token_usage_stats("u-kv", &ws).await.unwrap();
    assert_eq!(stats.cached_input_tokens, 180);
    assert_eq!(stats.cache_creation_tokens, 20);
}

#[tokio::test]
async fn memory_llm_retry_preserves_static_prefix_and_records_cached_tokens() {
    use memstation_service::{
        MemoryLlmClient, MemoryLlmOptions, MemoryLlmRole, generate_validated,
    };

    let adapter = Arc::new(CapturingAdapter {
        provider: Provider::OpenAICompatible,
        captured: Mutex::new(Vec::new()),
        responses: Mutex::new(vec![
            UnifiedResponse {
                response_id: "r1".into(),
                protocol: Protocol::OpenAIChat,
                provider: Provider::OpenAICompatible,
                model: "gpt-4o-mini".into(),
                message: UnifiedMessage {
                    role: MessageRole::Assistant,
                    text: "not valid json".into(),
                    ..Default::default()
                },
                usage: UsageRecord {
                    input_tokens: 500,
                    output_tokens: 10,
                    total_tokens: 510,
                    cached_input_tokens: 0,
                    cache_creation_tokens: 500,
                },
                finish_reason: "stop".into(),
                created_at: Utc::now(),
                raw: HashMap::new(),
            },
            UnifiedResponse {
                response_id: "r2".into(),
                protocol: Protocol::OpenAIChat,
                provider: Provider::OpenAICompatible,
                model: "gpt-4o-mini".into(),
                message: UnifiedMessage {
                    role: MessageRole::Assistant,
                    text: r#"{"ok":true}"#.into(),
                    ..Default::default()
                },
                usage: UsageRecord {
                    input_tokens: 550,
                    output_tokens: 12,
                    total_tokens: 562,
                    cached_input_tokens: 500,
                    cache_creation_tokens: 0,
                },
                finish_reason: "stop".into(),
                created_at: Utc::now(),
                raw: HashMap::new(),
            },
        ]),
    });

    let store = Arc::new(InMemoryStore::new());
    let providers = Arc::new(ProviderRegistry::new(
        Provider::OpenAICompatible,
        vec![Arc::clone(&adapter) as Arc<dyn ProviderAdapter>],
    ));
    let client = MemoryLlmClient::new(
        providers,
        None,
        MemoryLlmOptions {
            default_provider: Provider::OpenAICompatible,
            default_analysis_model: "gpt-4o-mini".into(),
            ..Default::default()
        },
    )
    .with_ledger(Arc::clone(&store) as Arc<dyn AICallRepository>);

    #[derive(serde::Serialize)]
    struct InputPayload {
        summary: &'static str,
        sources: Vec<&'static str>,
    }
    #[derive(serde::Deserialize)]
    struct OutputPayload {
        ok: bool,
    }

    let req = MemoryLlmRequest::from_struct(
        "u-retry",
        MemoryLlmRole::AnalysisModel,
        "analysis.batch.1",
        "Extract structured JSON only.",
        &InputPayload {
            summary: "Static session summary prefix",
            sources: vec!["Source 1"],
        },
        1024,
    )
    .unwrap();

    let out: OutputPayload = generate_validated(
        &client,
        req,
        "Return {\"ok\":true}.",
        |o: &OutputPayload| {
            if o.ok {
                Ok(())
            } else {
                Err(DomainError::Validation("ok must be true".into()))
            }
        },
    )
    .await
    .unwrap();
    assert!(out.ok);

    let captured = adapter.captured.lock().clone();
    assert_eq!(captured.len(), 2);
    // Attempt 0 has [System, User]; Attempt 1 keeps EXACT byte-identical [System, User]
    // prefix and appends [Assistant, User(correction)] at the tail!
    assert_eq!(captured[0].messages.len(), 2);
    assert_eq!(captured[1].messages.len(), 4);
    assert_eq!(captured[0].messages[0], captured[1].messages[0]);
    assert_eq!(captured[0].messages[1], captured[1].messages[1]);
    assert_eq!(captured[1].messages[2].role, MessageRole::Assistant);
    assert_eq!(captured[1].messages[3].role, MessageRole::User);
    assert!(
        captured[1].messages[3]
            .text
            .contains("not a valid JSON object")
    );
    assert_eq!(
        captured[0].provider_metadata.get("prompt_cache_key"),
        captured[1].provider_metadata.get("prompt_cache_key")
    );
    assert_eq!(
        captured[0].provider_metadata.get("cache_control"),
        Some(&json!({ "type": "ephemeral" }))
    );

    // Ledger records cached_input_tokens and cache_creation_tokens accurately!
    let ws = personal_workspace_id("u-retry");
    let calls = store
        .list_ai_calls(
            "u-retry",
            AIUsageQuery {
                workspace_id: ws,
                ..Default::default()
            },
            "",
            10,
        )
        .await
        .unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls.iter().map(|c| c.cached_input_tokens).sum::<i32>(),
        500
    );
    assert_eq!(
        calls.iter().map(|c| c.cache_creation_tokens).sum::<i32>(),
        500
    );
}

#[tokio::test]
async fn memory_engine_inject_and_strip_preserves_multimodal_and_trailing_tool_turns() {
    use memstation_domain::{
        ContentBlock, ContentBlockType, MEMORY_CONTEXT_BLOCK_METADATA_KEY,
        MEMORY_SYNTHETIC_TURN_METADATA_KEY, ToolResult, strip_injected_memory_context,
    };

    let store = Arc::new(InMemoryStore::new());
    let vec_store = Arc::new(InMemoryVectorStore::new());
    let user_id = "u-mm";
    let ws = personal_workspace_id(user_id);
    let gen_id = MemoryGenerationService::current_generation_id(&ws);
    let mut fact = MemoryDocument {
        id: "f-mm-coffee".into(),
        node_id: "n-mm-coffee".into(),
        generation_id: gen_id,
        user_id: user_id.into(),
        workspace_id: ws.clone(),
        memory_type: MemoryType::Fact,
        content: "User prefers dark roast pour-over coffee in the morning.".into(),
        importance: 1.5,
        decay_factor: 1.0,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        ..Default::default()
    };
    fact.metadata
        .insert("embedding_status".into(), json!("ready"));
    store.store_document(fact).await.unwrap();

    let memory = MemoryEngine::new(store.clone(), Some(vec_store.clone()), None);

    // Case 1: Multimodal user turn with image block + text field (no text block yet).
    let req_mm = UnifiedRequest {
        user_id: user_id.into(),
        workspace_id: ws.clone(),
        mode: Mode::Inject,
        inject_context: true,
        max_injection_tokens: 1024,
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: "What coffee matches this mug?".into(),
            blocks: vec![ContentBlock {
                block_type: ContentBlockType::Image,
                mime_type: "image/png".into(),
                source_url: "https://example.com/mug.png".into(),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    let (injected_mm, _) = memory.inject(req_mm).await.unwrap();
    let last_mm = injected_mm.messages.last().unwrap();
    assert_eq!(last_mm.blocks.len(), 3);
    assert_eq!(
        last_mm.blocks[0]
            .metadata
            .get(MEMORY_CONTEXT_BLOCK_METADATA_KEY),
        Some(&json!(true))
    );
    assert_eq!(last_mm.blocks[1].block_type, ContentBlockType::Image);
    assert_eq!(last_mm.blocks[2].text, "What coffee matches this mug?");

    let stripped_mm = strip_injected_memory_context(&injected_mm.messages);
    assert_eq!(stripped_mm.len(), 1);
    assert!(!stripped_mm[0].text.contains("[Memory Context]"));
    assert!(
        stripped_mm[0]
            .text
            .contains("What coffee matches this mug?")
    );
    assert_eq!(stripped_mm[0].blocks.len(), 2);

    // Case 2: Trailing Tool turn must NOT mutate earlier User turn; appends synthetic turn instead.
    let req_tool = UnifiedRequest {
        user_id: user_id.into(),
        workspace_id: ws.clone(),
        mode: Mode::Inject,
        inject_context: true,
        max_injection_tokens: 1024,
        messages: vec![
            UnifiedMessage {
                role: MessageRole::User,
                text: "Check my coffee preference".into(),
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::Assistant,
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "tc-1".into(),
                    name: "get_time".into(),
                    arguments: json!({}),
                }],
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::Tool,
                tool_results: vec![ToolResult {
                    tool_call_id: "tc-1".into(),
                    name: "get_time".into(),
                    output: json!("08:00"),
                }],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let (injected_tool, _) = memory.inject(req_tool).await.unwrap();
    assert_eq!(injected_tool.messages.len(), 4);
    assert_eq!(injected_tool.messages[0].text, "Check my coffee preference");
    assert_eq!(
        injected_tool.messages[3]
            .metadata
            .get(MEMORY_SYNTHETIC_TURN_METADATA_KEY),
        Some(&json!(true))
    );

    let stripped_tool = strip_injected_memory_context(&injected_tool.messages);
    assert_eq!(stripped_tool.len(), 3);
    assert_eq!(stripped_tool[0].text, "Check my coffee preference");
    assert_eq!(stripped_tool[2].role, MessageRole::Tool);

    // Case 3: Image-only real user turn (empty text) is NOT dropped when stripping.
    let image_only = UnifiedMessage {
        role: MessageRole::User,
        text: String::new(),
        blocks: vec![ContentBlock {
            block_type: ContentBlockType::Image,
            mime_type: "image/jpeg".into(),
            source_url: "https://example.com/only.jpg".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let stripped_img = strip_injected_memory_context(&[image_only]);
    assert_eq!(stripped_img.len(), 1);
    assert_eq!(stripped_img[0].blocks.len(), 1);
}

#[tokio::test]
async fn failed_forget_publish_is_not_reported_as_cleaned() {
    struct UnavailableQueue;
    #[async_trait]
    impl TaskPublisher for UnavailableQueue {
        async fn publish(&self, _: TaskMessage) -> DomainResult<()> {
            Err(DomainError::Unavailable("queue unavailable".into()))
        }
    }
    let store = Arc::new(InMemoryStore::new());
    let lifecycle = LifecycleService::new(
        store.clone(),
        store.clone(),
        None,
        None,
        Some(Arc::new(UnavailableQueue)),
    );
    let access = AccessContext {
        user_id: "test".into(),
        is_admin: true,
        ..Default::default()
    };
    let result = lifecycle
        .forget(
            &access,
            ForgetSelector {
                workspace: true,
                ..Default::default()
            },
            "failed-publish",
        )
        .await;
    assert!(matches!(result, Err(DomainError::Unavailable(_))));
    let operations = lifecycle.list_operations(&access, 1).await.unwrap();
    assert_eq!(operations[0].status, "failed");
    assert_eq!(operations[0].failure_code, "publish_failed");
    assert!(!operations[0].online_cleaned);
}

#[tokio::test]
async fn analysis_service_normalizes_point_in_time_intervals_and_typographic_verbatim_spans() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        // Batch 1 succeeds directly with:
        // - uppercase key slug (`Pottery.Workshop`),
        // - single-day point-in-time `valid_from == valid_to` (`2025-06-15`),
        // - ASCII apostrophe/quotes/single-space matching typographic source `’` / `“` / `”` / `\n`.
        Ok(json!({
            "facts": [{
                "key": "Pottery.Workshop",
                "category": "event",
                "content": "Melanie attended the \"Clay & Kiln\" workshop on June 15, 2025.",
                "subject": "Melanie",
                "subject_scope": "personal",
                "valid_from": "2025-06-15",
                "valid_to": "2025-06-15T00:00:00Z",
                "importance": 1.4,
                "decay_factor": 1.1,
                "confidence": 0.94,
                "quotes": [{
                    "source_id": "msg-1",
                    "text": "I can't stop smiling after today's \"Clay & Kiln\" workshop - June 15"
                }]
            }],
            "impression": null,
            "items": [{
                "key": "Event.Pottery_June15",
                "type": "event",
                "title": "Clay & Kiln workshop",
                "status": "completed",
                "content": "Single-day pottery workshop completed on June 15, 2025.",
                "valid_from": "2025-06-15T00:00:00Z",
                "valid_to": "2025-06-15T00:00:00Z",
                "importance": 1.3,
                "decay_factor": 1.0,
                "confidence": 0.91,
                "quotes": [{
                    "source_id": "msg-1",
                    "text": "today's \"Clay & Kiln\" workshop - June 15"
                }]
            }],
            "episodes": [],
            "relations": [{
                "source_key": "Pottery.Workshop",
                "target_key": "event.pottery_june15",
                "type": "supports",
                "weight": 0.9
            }]
        })),
        // Second call: ellipsis-stitched quote must STILL be rejected on attempt 0,
        // receive static allowlisted quote guidance (never echoing untrusted text), and recover on attempt 1!
        Ok(json!({
            "facts": [{
                "key": "stitched.bad",
                "category": "general",
                "content": "Melanie smiled on June 15.",
                "importance": 1.1,
                "decay_factor": 1.0,
                "confidence": 0.8,
                "quotes": [{
                    "source_id": "msg-1",
                    "text": "I can't stop smiling ... June 15"
                }]
            }],
            "impression": null,
            "items": [],
            "episodes": [],
            "relations": []
        })),
        Ok(json!({
            "facts": [{
                "key": "stitched.fixed",
                "category": "general",
                "content": "Melanie could not stop smiling after the workshop.",
                "importance": 1.1,
                "decay_factor": 1.0,
                "confidence": 0.9,
                "quotes": [{
                    "source_id": "msg-1",
                    "text": "I can't stop smiling after today's"
                }]
            }],
            "impression": null,
            "items": [],
            "episodes": [],
            "relations": []
        })),
        // Third call: strictly inverted `valid_to < valid_from` must still fail validation!
        Ok(json!({
            "facts": [],
            "impression": null,
            "items": [{
                "key": "inverted.event",
                "type": "event",
                "title": "Inverted",
                "status": "planned",
                "content": "Inverted dates",
                "valid_from": "2025-06-15T00:00:00Z",
                "valid_to": "2025-06-10T00:00:00Z",
                "importance": 1.0,
                "decay_factor": 1.0,
                "confidence": 0.8,
                "quotes": [{ "source_id": "msg-1", "text": "June 15" }]
            }],
            "episodes": [],
            "relations": []
        })),
        Ok(json!({
            "facts": [],
            "impression": null,
            "items": [{
                "key": "inverted.event",
                "type": "event",
                "title": "Inverted",
                "status": "planned",
                "content": "Inverted dates",
                "valid_from": "2025-06-15T00:00:00Z",
                "valid_to": "2025-06-10T00:00:00Z",
                "importance": 1.0,
                "decay_factor": 1.0,
                "confidence": 0.8,
                "quotes": [{ "source_id": "msg-1", "text": "June 15" }]
            }],
            "episodes": [],
            "relations": []
        })),
    ]));

    let svc = AnalysisService::new(Arc::clone(&llm) as Arc<dyn MemoryLlmGenerator>, false);
    let src_msg =
        "I can’t stop smiling after today’s\n  “Clay & Kiln” workshop — June 15 was unforgettable!";
    let conv = ConversationRecord {
        conversation_id: "conv-typographic".into(),
        user_id: "u-typo".into(),
        created_at: "2025-06-15T19:00:00Z".parse().unwrap(),
        updated_at: "2025-06-15T19:00:00Z".parse().unwrap(),
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: src_msg.into(),
            ..Default::default()
        }],
        ..Default::default()
    };

    // 1. Typographic + point-in-time single-day extraction succeeds on attempt 0
    let res = svc
        .analyze_conversation(&AnalysisInput {
            user_id: "u-typo".into(),
            conversation_id: "conv-typographic".into(),
            conversation: conv.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(res.facts.len(), 1);
    assert_eq!(res.generic_items.len(), 1);
    assert_eq!(res.relations.len(), 1);

    let fact = &res.facts[0];
    assert_eq!(fact.metadata["fact_key"], json!("pottery.workshop"));
    assert_eq!(
        fact.valid_from,
        Some("2025-06-15T00:00:00Z".parse().unwrap())
    );
    assert_eq!(
        fact.valid_to, None,
        "point-in-time valid_to == valid_from must normalize to None so historical facts stay active"
    );
    let q_meta = &fact.metadata["source_quotes"][0];
    let sb = q_meta["start_byte"].as_u64().unwrap() as usize;
    let eb = q_meta["end_byte"].as_u64().unwrap() as usize;
    assert_eq!(q_meta["quote"].as_str().unwrap(), &src_msg[sb..eb]);
    assert_eq!(
        &src_msg[sb..eb],
        "I can’t stop smiling after today’s\n  “Clay & Kiln” workshop — June 15"
    );

    let ev = &res.generic_items[0];
    assert_eq!(ev.valid_from, Some("2025-06-15T00:00:00Z".parse().unwrap()));
    assert_eq!(ev.valid_to, None);

    // 2. Ellipsis-stitched quote fails attempt 0 and recovers on attempt 1
    let res2 = svc
        .analyze_conversation(&AnalysisInput {
            user_id: "u-typo".into(),
            conversation_id: "conv-typographic".into(),
            conversation: conv.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(res2.facts.len(), 1);
    assert_eq!(res2.facts[0].metadata["fact_key"], json!("stitched.fixed"));

    // 3. Inverted valid_to < valid_from still fails validation after correction
    let err = svc
        .analyze_conversation(&AnalysisInput {
            user_id: "u-typo".into(),
            conversation_id: "conv-typographic".into(),
            conversation: conv,
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("valid_to must be after valid_from"),
        "unexpected error: {err}"
    );
}

#[test]
fn conversation_session_time_prefers_observed_message_occurred_at_over_ingestion_wall_clock() {
    use memstation_domain::MessageSource;
    use memstation_service::conversation_session_time;

    let wall_clock: chrono::DateTime<Utc> = "2026-12-20T04:00:00Z".parse().unwrap();
    let observed_conv = ConversationRecord {
        conversation_id: "conv-hist-2023".into(),
        user_id: "u-hist".into(),
        created_at: wall_clock,
        updated_at: wall_clock,
        messages: vec![
            UnifiedMessage {
                role: MessageRole::User,
                text: "Hey! Long time no talk.".into(),
                source: Some(MessageSource {
                    occurred_at: "2023-06-27T10:37:00Z".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            UnifiedMessage {
                role: MessageRole::User,
                text: "How was your trip last Friday?".into(),
                source: Some(MessageSource {
                    occurred_at: "2023-06-27T10:39:00Z".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    assert_eq!(
        conversation_session_time(&observed_conv),
        Some("2023-06-27T10:37:00Z".parse().unwrap()),
        "observed message timestamp must take precedence over DB ingestion wall-clock created_at"
    );

    let live_conv = ConversationRecord {
        conversation_id: "conv-live".into(),
        user_id: "u-hist".into(),
        created_at: wall_clock,
        updated_at: wall_clock,
        messages: vec![UnifiedMessage {
            role: MessageRole::User,
            text: "Live gateway chat without external source".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert_eq!(conversation_session_time(&live_conv), Some(wall_clock));
}
