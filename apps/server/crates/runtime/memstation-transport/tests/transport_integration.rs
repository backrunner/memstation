use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use chrono::Utc;
use memstation_config::{
    ADMIN_SESSION_COOKIE_NAME, AdminSessionManager, Config, HealthRegistry, ModelRegistry,
    RateLimiter,
};
use memstation_domain::{
    CAPABILITY_MEMORY_READ, ContentBlock, ContentBlockType, DomainError, Integration,
    MemoryDocument, MemoryType, MessageRole, Provider, StreamEvent, StreamEventType,
    UnifiedMessage, UnifiedRequest, UnifiedResponse, UsageRecord, UserRecord, all_capabilities,
    personal_workspace_id,
};
use memstation_provider::ProviderAdapter;
use memstation_service::{CreateApiKeyOptions, ServiceDeps, Services};
use memstation_store::{InMemoryStore, InMemoryVectorStore, MemoryRepository, UserRepository};
use memstation_transport::pb::admin_service_server::AdminService as _;
use memstation_transport::pb::gateway_service_server::GatewayService as _;
use memstation_transport::pb::health_service_server::HealthService as _;
use memstation_transport::pb::memory_data_service_server::MemoryDataService as _;
use memstation_transport::pb::memory_service_server::MemoryService as _;
use memstation_transport::pb::workspace_admin_service_server::WorkspaceAdminService as _;
use memstation_transport::{
    AdminGrpc, AppState, GatewayGrpc, GraphqlRequestContext, HealthGrpc, MemoryDataGrpc,
    MemoryGrpc, WorkspaceAdminGrpc, build_grpc_router, build_router, build_schema, pb,
};
use memstation_worker::NoopQueueInspector;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tonic::Code;
use tonic::metadata::MetadataValue;
use tower::ServiceExt as _;

const ADMIN_TOKEN: &str = "test-admin-token-9f8e7d6c";

struct MockProviderAdapter {
    provider: Provider,
}

impl MockProviderAdapter {
    fn new(provider: Provider) -> Self {
        Self { provider }
    }
}

#[async_trait]
impl ProviderAdapter for MockProviderAdapter {
    fn name(&self) -> Provider {
        self.provider.clone()
    }

    async fn complete(&self, req: &UnifiedRequest) -> Result<UnifiedResponse, DomainError> {
        let user_prompt = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == MessageRole::User)
            .map(|m| m.text.clone())
            .unwrap_or_default();
        let reply = format!("mock-reply({}): {user_prompt}", self.provider.as_str());
        Ok(UnifiedResponse {
            response_id: format!("resp-{}", req.request_id),
            protocol: req.protocol.clone(),
            provider: self.provider.clone(),
            model: if req.model.is_empty() {
                "gpt-4o-mini".into()
            } else {
                req.model.clone()
            },
            message: UnifiedMessage {
                role: MessageRole::Assistant,
                text: reply.clone(),
                blocks: vec![ContentBlock {
                    block_type: ContentBlockType::Text,
                    text: reply,
                    ..Default::default()
                }],
                ..Default::default()
            },
            usage: UsageRecord {
                input_tokens: 12,
                output_tokens: 8,
                total_tokens: 20,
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
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<UnifiedResponse, DomainError> {
        let now = Utc::now();
        let model = if req.model.is_empty() {
            "gpt-4o-mini".into()
        } else {
            req.model.clone()
        };
        let resp_id = format!("resp-stream-{}", req.request_id);
        let _ = tx
            .send(StreamEvent {
                event_type: StreamEventType::ResponseStart,
                response_id: resp_id.clone(),
                provider: self.provider.clone(),
                model: model.clone(),
                role: MessageRole::Assistant,
                delta: String::new(),
                usage: None,
                created_at: now,
            })
            .await;
        for chunk in ["Hello ", "from ", "MemStation"] {
            let _ = tx
                .send(StreamEvent {
                    event_type: StreamEventType::TextDelta,
                    response_id: resp_id.clone(),
                    provider: self.provider.clone(),
                    model: model.clone(),
                    role: MessageRole::Assistant,
                    delta: chunk.into(),
                    usage: None,
                    created_at: now,
                })
                .await;
        }
        let usage = UsageRecord {
            input_tokens: 10,
            output_tokens: 6,
            total_tokens: 16,
            ..Default::default()
        };
        let _ = tx
            .send(StreamEvent {
                event_type: StreamEventType::Usage,
                response_id: resp_id.clone(),
                provider: self.provider.clone(),
                model: model.clone(),
                role: MessageRole::Assistant,
                delta: String::new(),
                usage: Some(usage.clone()),
                created_at: now,
            })
            .await;
        Ok(UnifiedResponse {
            response_id: resp_id,
            protocol: req.protocol.clone(),
            provider: self.provider.clone(),
            model,
            message: UnifiedMessage {
                role: MessageRole::Assistant,
                text: "Hello from MemStation".into(),
                ..Default::default()
            },
            usage,
            finish_reason: "stop".into(),
            created_at: now,
            raw: HashMap::new(),
        })
    }

    fn set_timeout(&self, _timeout: Duration) {}
}

struct TestEnv {
    state: Arc<AppState>,
    store: Arc<InMemoryStore>,
    router: axum::Router,
    full_api_key: String,
    readonly_api_key: String,
    workspace_id: String,
    integration_id: String,
    seeded_doc_id: String,
}

async fn setup_env() -> TestEnv {
    let store = Arc::new(InMemoryStore::new());
    let vector_store = Arc::new(InMemoryVectorStore::new());

    let cfg = Config {
        version: "1.0.0-test".into(),
        admin_token: ADMIN_TOKEN.into(),
        master_key: "test-master-key-must-be-32-bytes-long!".into(),
        default_provider: Provider::OpenAICompatible,
        openai_api_key: "test-openai-key".into(),
        anthropic_api_key: "test-anthropic-key".into(),
        ..Default::default()
    };

    let models = Arc::new(ModelRegistry::default_registry());
    let rate_limiter = Arc::new(RateLimiter::new(1000.0, 1000));
    let health = Arc::new(HealthRegistry::new());
    health.register("postgres", || async { Ok(()) });
    let session = Arc::new(AdminSessionManager::new(
        "test-session-secret-key",
        Duration::from_secs(3600),
    ));

    let deps = ServiceDeps {
        config: cfg.clone(),
        memory_repo: store.clone(),
        conversation_repo: store.clone(),
        vector_store: Some(vector_store),
        api_key_repo: store.clone(),
        user_repo: store.clone(),
        settings_repo: store.clone(),
        audit_repo: store.clone(),
        ingestion_repo: store.clone(),
        lifecycle_repo: store.clone(),
        identity_repo: store.clone(),
        generation_repo: store.clone(),
        ai_call_repo: store.clone(),
        media_repo: store.clone(),
        system_config_repo: Some(store.clone()),
        provider_config_repo: Some(store.clone()),
        blob_store: None,
        deletion_journal: None,
        cache: None,
        local_runtime: None,
        span_extractor: None,
        task_publisher: None,
        model_registry: Some(models.clone()),
        rate_limiter: Some(rate_limiter.clone()),
    };

    let services = Arc::new(Services::build(deps).expect("build services"));
    services
        .providers
        .register(Arc::new(MockProviderAdapter::new(
            Provider::OpenAICompatible,
        )));
    services
        .providers
        .register(Arc::new(MockProviderAdapter::new(
            Provider::OpenAIResponses,
        )));
    services
        .providers
        .register(Arc::new(MockProviderAdapter::new(Provider::Anthropic)));

    // Seed admin user, personal workspace, full-access agent + key, readonly agent + key.
    let now = Utc::now();
    store
        .upsert_user(
            UserRecord {
                id: "admin".into(),
                email: "admin@memstation.local".into(),
                name: "Admin".into(),
                created_at: now,
                updated_at: now,
            },
            true,
        )
        .await
        .expect("seed user");

    let ws = services
        .identity
        .ensure_personal_workspace("admin", "Admin")
        .await
        .expect("ensure personal workspace");
    let ws = services
        .identity
        .update_workspace(
            memstation_domain::Workspace {
                capabilities: all_capabilities(),
                ..ws.clone()
            },
            ws.policy_version,
        )
        .await
        .expect("enable all workspace capabilities");
    let workspace_id = ws.id.clone();

    let full_agent = services
        .identity
        .create_agent(
            "admin",
            "full-agent",
            Some(&workspace_id),
            Some(all_capabilities()),
        )
        .await
        .expect("create full agent");
    let (_, full_plaintext) = services
        .api_keys
        .create(
            "admin",
            CreateApiKeyOptions {
                workspace_id: workspace_id.clone(),
                agent_id: full_agent.agent.id.clone(),
                name: "full-key".into(),
                capabilities: Some(all_capabilities()),
                expires_at: None,
            },
        )
        .await
        .expect("create full api key");

    let ro_agent = services
        .identity
        .create_agent(
            "admin",
            "ro-agent",
            Some(&workspace_id),
            Some(vec![CAPABILITY_MEMORY_READ.into()]),
        )
        .await
        .expect("create readonly agent");
    let (_, ro_plaintext) = services
        .api_keys
        .create(
            "admin",
            CreateApiKeyOptions {
                workspace_id: workspace_id.clone(),
                agent_id: ro_agent.agent.id.clone(),
                name: "ro-key".into(),
                capabilities: Some(vec![CAPABILITY_MEMORY_READ.into()]),
                expires_at: None,
            },
        )
        .await
        .expect("create readonly api key");

    let integration = services
        .identity
        .create_integration(Integration {
            id: "integ-chat".into(),
            user_id: "admin".into(),
            workspace_id: workspace_id.clone(),
            name: "Chat Integration".into(),
            kind: "webhook".into(),
            external_space_id: "space-1".into(),
            agent_id: full_agent.agent.id.clone(),
            allowed_event_types: vec!["message.created".into()],
            revision: 0,
        })
        .await
        .expect("create integration");

    let active_gen = services
        .generations
        .ensure_active("admin", &workspace_id)
        .await
        .expect("ensure active generation");

    let seeded_doc_id = "fact-seed-1".to_string();
    store
        .store_document(MemoryDocument {
            id: seeded_doc_id.clone(),
            node_id: "node:fact:seed-1".into(),
            generation_id: active_gen.generation_id,
            user_id: "admin".into(),
            workspace_id: workspace_id.clone(),
            conversation_id: "conv-seed-1".into(),
            memory_type: MemoryType::Fact,
            content: "Alice prefers Rust and lives in Kyoto".into(),
            importance: 1.5,
            decay_factor: 1.0,
            status: "active".into(),
            created_at: now,
            updated_at: now,
            ..Default::default()
        })
        .await
        .expect("seed memory document");

    let state = Arc::new(AppState::new(
        services,
        Arc::new(NoopQueueInspector),
        health,
        models,
        rate_limiter,
        session,
        cfg,
    ));
    let router = build_router(state.clone());

    TestEnv {
        state,
        store,
        router,
        full_api_key: full_plaintext,
        readonly_api_key: ro_plaintext,
        workspace_id,
        integration_id: integration.id,
        seeded_doc_id,
    }
}

async fn send_json(
    router: &axum::Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let req = match body {
        Some(val) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(val.to_string()))
            .expect("build json request"),
        None => builder.body(Body::empty()).expect("build empty request"),
    };
    let resp = router.clone().oneshot(req).await.expect("oneshot request");
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("collect body");
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, resp_headers, json)
}

async fn send_raw(
    router: &axum::Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let req = match body {
        Some(val) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(val.to_string()))
            .expect("build json request"),
        None => builder.body(Body::empty()).expect("build empty request"),
    };
    let resp = router.clone().oneshot(req).await.expect("oneshot request");
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("collect body");
    (
        status,
        resp_headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

#[tokio::test]
async fn http_health_live_and_ready() {
    let env = setup_env().await;

    let (status, _, live) = send_json(&env.router, Method::GET, "/health/live", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(live["status"], "live");
    assert_eq!(live["version"], "1.0.0-test");
    assert_eq!(live["mode"], "gateway");

    let (status, _, ready) = send_json(&env.router, Method::GET, "/health/ready", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["services"]["postgres"], "ok");

    // Simulate a degraded dependency.
    env.state
        .health
        .register("redis", || async { Err("connection refused".into()) });
    let (status, _, degraded) =
        send_json(&env.router, Method::GET, "/health/ready", &[], None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(degraded["status"], "degraded");
    assert_eq!(degraded["services"]["redis"], "error");
}

#[tokio::test]
async fn http_admin_cookie_lifecycle_config_queues_and_cors() {
    let env = setup_env().await;

    // 1. Unauthenticated admin access fails with 401 standard error envelope.
    let (status, _, err_body) =
        send_json(&env.router, Method::GET, "/api/admin/overview", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(err_body["error"]["code"], "unauthorized");

    // 2. Wrong admin token fails login.
    let (status, _, _) = send_json(
        &env.router,
        Method::POST,
        "/api/admin/login",
        &[],
        Some(json!({ "token": "wrong-token" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // 3. Valid admin login issues HttpOnly memstation_admin_session cookie matching Manager format.
    let (status, headers, login_body) = send_json(
        &env.router,
        Method::POST,
        "/api/admin/login",
        &[],
        Some(json!({ "token": ADMIN_TOKEN })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(login_body["authenticated"], true);
    let set_cookie = headers
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("Set-Cookie header present");
    assert!(set_cookie.starts_with(&format!("{ADMIN_SESSION_COOKIE_NAME}=")));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("Max-Age="));

    let cookie_pair = set_cookie.split(';').next().expect("cookie key=value");
    let cookie_val = cookie_pair
        .strip_prefix(&format!("{ADMIN_SESSION_COOKIE_NAME}="))
        .expect("cookie value");
    assert!(
        !cookie_val.is_empty()
            && cookie_val
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '~' | '-')),
        "cookie value must match Manager regex: {cookie_val}"
    );

    // 4. Session check with cookie succeeds.
    let (status, _, session_body) = send_json(
        &env.router,
        Method::GET,
        "/api/admin/session",
        &[("cookie", cookie_pair)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session_body["authenticated"], true);

    // 5. Overview, Config GET/PUT, Queues, Cache, and Audit with cookie all succeed.
    let (status, _, overview) = send_json(
        &env.router,
        Method::GET,
        "/api/admin/overview",
        &[("cookie", cookie_pair)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(overview["memory_count"].as_u64().is_some_and(|n| n >= 1));
    assert!(overview["models"].as_array().is_some_and(|a| !a.is_empty()));

    let (status, _, cfg_before) = send_json(
        &env.router,
        Method::GET,
        "/api/admin/config",
        &[("cookie", cookie_pair)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(cfg_before.is_object());
    assert_eq!(
        cfg_before["semantic_episodes_enabled"],
        env.state.services.analysis.semantic_episodes_enabled()
    );

    let (status, _, cfg_after) = send_json(
        &env.router,
        Method::PUT,
        "/api/admin/config",
        &[("cookie", cookie_pair)],
        Some(json!({
            "runtime": {
                "cors_allowed_origins": ["https://console.memstation.test"]
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(cfg_after.is_object());

    let (status, _, queues) = send_json(
        &env.router,
        Method::GET,
        "/api/admin/queues",
        &[("cookie", cookie_pair)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(queues["queues"].as_array().map(Vec::len), Some(4));

    // 6. CORS preflight & admin CSRF Origin enforcement.
    let (status, cors_headers, _) = send_json(
        &env.router,
        Method::OPTIONS,
        "/api/admin/overview",
        &[("origin", "https://console.memstation.test")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        cors_headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(&HeaderValue::from_static("https://console.memstation.test"))
    );

    let (status, _, _) = send_json(
        &env.router,
        Method::GET,
        "/api/admin/overview",
        &[
            ("cookie", cookie_pair),
            ("origin", "https://evil.attacker.test"),
        ],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 7. Logout clears cookie, and subsequent unauthenticated session reports false.
    let (status, logout_headers, logout_body) = send_json(
        &env.router,
        Method::POST,
        "/api/admin/logout",
        &[
            ("cookie", cookie_pair),
            ("origin", "https://console.memstation.test"),
        ],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(logout_body["authenticated"], false);
    let cleared = logout_headers
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("logout Set-Cookie");
    assert!(cleared.contains("Max-Age=0"));

    let (status, _, session_after) = send_json(
        &env.router,
        Method::GET,
        "/api/admin/session",
        &[("origin", "https://console.memstation.test")],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session_after["authenticated"], false);
}

#[test]
fn openai_effort_controls_follow_the_resolved_provider() {
    use memstation_provider::{
        build_chat_payload, build_responses_payload, openai::validate_reasoning_controls,
    };
    use memstation_transport::http::protocol::{
        normalize_chat_completion, normalize_responses, parse_header_options,
    };

    for stream in [false, true] {
        let chat = normalize_chat_completion(
            serde_json::from_value(json!({
                "stream":stream, "reasoning_effort":"low", "thinking":{"type":"enabled"},
                "messages":[{"role":"assistant","content":"answer","reasoning_content":"private"}]
            }))
            .unwrap(),
            parse_header_options(&Default::default()),
        );
        validate_reasoning_controls(&chat, &Provider::OpenAICompatible).unwrap();
        let body = build_chat_payload(&chat, stream);
        assert_eq!(body["reasoning_effort"], "low");
        assert_eq!(body["thinking"], json!({"type":"enabled"}));
        assert!(!serde_json::to_string(&chat).unwrap().contains("private"));
        assert_eq!(chat.provider_metadata.len(), 1);
        let responses = normalize_responses(
            serde_json::from_value(json!({"stream":stream,"reasoning":{"effort":"max"}})).unwrap(),
            parse_header_options(&Default::default()),
        );
        validate_reasoning_controls(&responses, &Provider::OpenAIResponses).unwrap();
        let body = build_responses_payload(&responses, stream);
        assert_eq!(body["reasoning"], json!({"effort":"max"}));
        assert!(body.get("thinking").is_none());
        assert_eq!(
            build_chat_payload(&responses, stream)["reasoning_effort"],
            "max"
        );
        assert!(validate_reasoning_controls(&responses, &Provider::Gemini).is_err());
        let plain = normalize_chat_completion(
            serde_json::from_value(json!({})).unwrap(),
            parse_header_options(&Default::default()),
        );
        assert!(plain.reasoning_effort.is_empty());
        assert!(plain.provider_metadata.is_empty());
    }
}

#[tokio::test]
async fn http_reasoning_errors_precede_streaming_and_dispatch() {
    let env = setup_env().await;
    let auth = format!("Bearer {}", env.full_api_key);
    let chat = "/v1/chat/completions";
    let responses = "/v1/responses";
    for (path, provider, mut input) in [
        (chat, "openai_compatible", json!({"thinking":null})),
        (
            chat,
            "openai_compatible",
            json!({"thinking":{"type":"auto"}}),
        ),
        (
            chat,
            "openai_compatible",
            json!({"thinking":{"type":"disabled","other":1}}),
        ),
        (
            chat,
            "openai_compatible",
            json!({"thinking":{"type":"disabled"},"reasoning_effort":"low"}),
        ),
        (
            chat,
            "openai_compatible",
            json!({"thinking":{"type":"enabled"},"reasoning_effort":"none"}),
        ),
        (chat, "openai_compatible", json!({"reasoning_effort":"  "})),
        (chat, "openai_compatible", json!({"reasoning_effort":false})),
        (
            chat,
            "openai_compatible",
            json!({"reasoning":{"effort":"high"}}),
        ),
        (
            chat,
            "openai_responses",
            json!({"thinking":{"type":"disabled"}}),
        ),
        (chat, "anthropic", json!({"reasoning_effort":"high"})),
        (
            responses,
            "openai_responses",
            json!({"thinking":{"type":"disabled"}}),
        ),
        (
            responses,
            "openai_responses",
            json!({"reasoning_effort":"high"}),
        ),
        (
            responses,
            "openai_responses",
            json!({"reasoning":{"effort":""}}),
        ),
        (
            responses,
            "openai_responses",
            json!({"reasoning":{"effort":1}}),
        ),
        (responses, "openai_responses", json!({"reasoning":"high"})),
    ] {
        input["stream"] = json!(true);
        input["model"] = json!("fixture");
        let (status, _, body) = send_json(
            &env.router,
            Method::POST,
            path,
            &[
                ("authorization", &auth),
                ("x-memstation-provider", provider),
            ],
            Some(input),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "invalid_request");
    }
}

#[tokio::test]
async fn http_gateway_protocols_sync_sse_and_capabilities() {
    let env = setup_env().await;
    let full_auth = format!("Bearer {}", env.full_api_key);
    let ro_auth = format!("Bearer {}", env.readonly_api_key);

    // Unauthenticated & missing-capability checks.
    let (status, _, _) = send_json(&env.router, Method::GET, "/v1/models", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, _) = send_json(
        &env.router,
        Method::GET,
        "/v1/models",
        &[("authorization", &ro_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // GET /v1/models
    let (status, _, models_body) = send_json(
        &env.router,
        Method::GET,
        "/v1/models",
        &[("authorization", &full_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        models_body["data"]
            .as_array()
            .is_some_and(|arr| !arr.is_empty())
    );

    // POST /v1/chat/completions (sync)
    let (status, headers, chat_resp) = send_json(
        &env.router,
        Method::POST,
        "/v1/chat/completions",
        &[("authorization", &full_auth)],
        Some(json!({
            "model": "gpt-4o-mini",
            "messages": [{"role": "user", "content": "ping chat"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(chat_resp["object"], "chat.completion");
    assert!(
        chat_resp["choices"][0]["message"]["content"]
            .as_str()
            .is_some_and(|s| s.contains("ping chat"))
    );
    assert_eq!(chat_resp["usage"]["total_tokens"], 20);
    assert!(headers.get("x-memstation-conversation-id").is_some());

    // POST /v1/chat/completions (SSE stream)
    let (status, headers, sse_body) = send_raw(
        &env.router,
        Method::POST,
        "/v1/chat/completions",
        &[("authorization", &full_auth)],
        Some(json!({
            "model": "gpt-4o-mini",
            "stream": true,
            "messages": [{"role": "user", "content": "stream chat"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("text/event-stream"))
    );
    assert!(sse_body.contains("chat.completion.chunk"));
    assert!(sse_body.contains("MemStation"));
    assert!(sse_body.contains("data: [DONE]\n\n"));

    // POST /v1/responses (sync + SSE)
    let (status, _, responses_body) = send_json(
        &env.router,
        Method::POST,
        "/v1/responses",
        &[
            ("authorization", &full_auth),
            ("x-memstation-provider", "openai_responses"),
        ],
        Some(json!({
            "model": "gpt-4o-mini",
            "input": "ping responses"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(responses_body["object"], "response");
    assert!(
        responses_body["output"][0]["content"][0]["text"]
            .as_str()
            .is_some_and(|s| s.contains("ping responses"))
    );

    let (status, _, responses_sse) = send_raw(
        &env.router,
        Method::POST,
        "/v1/responses",
        &[
            ("authorization", &full_auth),
            ("x-memstation-provider", "openai_responses"),
        ],
        Some(json!({
            "model": "gpt-4o-mini",
            "stream": true,
            "input": "stream responses"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(responses_sse.contains("\"type\":\"response.created\""));
    assert!(responses_sse.contains("\"type\":\"response.output_text.delta\""));
    assert!(responses_sse.contains("\"type\":\"response.completed\""));

    // POST /v1/messages (Anthropic sync + SSE)
    let (status, _, anthropic_body) = send_json(
        &env.router,
        Method::POST,
        "/v1/messages",
        &[
            ("authorization", &full_auth),
            ("x-memstation-provider", "anthropic"),
        ],
        Some(json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 128,
            "messages": [{"role": "user", "content": "ping claude"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(anthropic_body["type"], "message");
    assert_eq!(anthropic_body["role"], "assistant");
    assert!(
        anthropic_body["content"][0]["text"]
            .as_str()
            .is_some_and(|s| s.contains("ping claude"))
    );

    let (status, _, anthropic_sse) = send_raw(
        &env.router,
        Method::POST,
        "/v1/messages",
        &[
            ("authorization", &full_auth),
            ("x-memstation-provider", "anthropic"),
        ],
        Some(json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 128,
            "stream": true,
            "messages": [{"role": "user", "content": "stream claude"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(anthropic_sse.contains("event: message_start"));
    assert!(anthropic_sse.contains("event: content_block_delta"));
    assert!(anthropic_sse.contains("event: message_stop"));
}

async fn source_access_env() -> (TestEnv, Value) {
    let env = setup_env().await;
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../tests/eval/testdata/source_access.json"
    ))
    .unwrap();
    let generation = env
        .state
        .services
        .generations
        .ensure_active("admin", &env.workspace_id)
        .await
        .unwrap()
        .generation_id;
    for (id, kind) in [("derived", MemoryType::Fact), ("raw", MemoryType::Segment)] {
        let quote = fixture["raw"].as_str().unwrap().to_owned();
        env.store
            .store_document(MemoryDocument {
                id: id.into(),
                node_id: format!("node:{id}"),
                generation_id: generation.clone(),
                user_id: "admin".into(),
                workspace_id: env.workspace_id.clone(),
                conversation_id: "workshop".into(),
                memory_type: kind,
                content: fixture[id].as_str().unwrap().to_owned(),
                metadata: [("excerpt".to_string(), json!(quote))].into(),
                evidences: vec![memstation_domain::MemoryEvidence {
                    excerpt_text: quote,
                    ..Default::default()
                }],
                status: "active".into(),
                importance: 1.0,
                decay_factor: 1.0,
                ..Default::default()
            })
            .await
            .unwrap();
    }
    (env, fixture)
}

#[tokio::test]
async fn source_access_is_checked_for_search_and_inspection() {
    let (env, fixture) = source_access_env().await;
    let ro = format!("Bearer {}", env.readonly_api_key);
    let full = format!("Bearer {}", env.full_api_key);
    for body in [
        json!({"query":fixture["query"],"include_segments":true}),
        json!({"query":fixture["query"],"memory_types":["segment"]}),
    ] {
        let (status, _, _) = send_json(
            &env.router,
            Method::POST,
            "/api/v1/memory/search",
            &[("authorization", &ro)],
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (status, _, hidden) = send_json(
        &env.router,
        Method::GET,
        "/api/v1/memory/records/raw",
        &[("authorization", &ro)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        !hidden
            .to_string()
            .contains(fixture["hidden"].as_str().unwrap())
    );
    for (key, has_sources) in [(&ro, false), (&full, true)] {
        let (status, _, doc) = send_json(
            &env.router,
            Method::GET,
            "/api/v1/memory/records/derived",
            &[("authorization", key)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(doc["content"], fixture["derived"]);
        assert_eq!(
            doc.to_string()
                .contains(fixture["hidden"].as_str().unwrap()),
            has_sources
        );
        let (status, _, result) = send_json(
            &env.router,
            Method::POST,
            "/api/v1/memory/search",
            &[("authorization", key)],
            Some(json!({"query":fixture["query"],"include_segments":has_sources})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            result["memories"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == "derived")
        );
        assert_eq!(
            result
                .to_string()
                .contains(fixture["hidden"].as_str().unwrap()),
            has_sources
        );
    }
    let service = MemoryGrpc::new(env.state.clone());
    let req = pb::SearchRequest {
        query: fixture["query"].as_str().unwrap().into(),
        include_segments: true,
        ..Default::default()
    };
    let err = service
        .search(with_bearer(req, &env.readonly_api_key))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    let inspect = MemoryDataGrpc::new(env.state.clone());
    let err = inspect
        .inspect(with_bearer(
            pb::RecordRequest {
                id: "raw".into(),
                ..Default::default()
            },
            &env.readonly_api_key,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
}

#[tokio::test]
async fn source_access_follows_the_gateway_and_managed_recall_tool() {
    let (env, fixture) = source_access_env().await;
    let services = &env.state.services;
    let full = services
        .api_keys
        .authenticate_raw(&env.full_api_key)
        .await
        .unwrap();
    let mut narrow = full.clone();
    narrow
        .capabilities
        .retain(|s| s != memstation_domain::CAPABILITY_SOURCES_READ);
    let call = UnifiedMessage {
        role: MessageRole::Assistant,
        tool_calls: vec![memstation_domain::ToolCall {
            id: "recall".into(),
            name: "recall_memory".into(),
            arguments: json!({"query":fixture["query"]}),
        }],
        ..Default::default()
    };
    for (principal, allowed) in [(&narrow, false), (&full, true)] {
        let req = UnifiedRequest {
            user_id: principal.user_id.clone(),
            workspace_id: env.workspace_id.clone(),
            agent_id: principal.agent_id.clone(),
            mode: memstation_domain::Mode::Inject,
            inject_context: true,
            model: "gpt-4o-mini".into(),
            memory_persist: Some(false),
            source_retain: Some(false),
            messages: vec![UnifiedMessage {
                role: MessageRole::User,
                text: fixture["query"].as_str().unwrap().into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let result = services
            .tool_runtime
            .execute(Some(principal), &req, &call)
            .await
            .unwrap();
        assert!(result[0].text.contains("registration"));
        assert_eq!(
            result[0].text.contains(fixture["hidden"].as_str().unwrap()),
            allowed
        );
        let (_, injection) = services.gateway.proxy(Some(principal), req).await.unwrap();
        assert!(
            injection
                .search
                .memories
                .iter()
                .any(|doc| doc.id == "derived")
        );
        assert_eq!(
            serde_json::to_string(&injection.search)
                .unwrap()
                .contains(fixture["hidden"].as_str().unwrap()),
            allowed
        );
    }
}

#[tokio::test]
async fn http_memory_data_plane_ingestion_lifecycle_and_workspace_admin() {
    let env = setup_env().await;
    let full_auth = format!("Bearer {}", env.full_api_key);
    let ro_auth = format!("Bearer {}", env.readonly_api_key);

    // Identity, capabilities, workspace discovery
    let (status, _, ident) = send_json(
        &env.router,
        Method::GET,
        "/api/v1/identity",
        &[("authorization", &full_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ident["access"]["user_id"], "admin");
    assert_eq!(ident["access"]["workspace_id"], env.workspace_id);
    assert_eq!(ident["contract_version"], "1.0");

    let (status, _, caps) = send_json(
        &env.router,
        Method::GET,
        "/api/v1/capabilities",
        &[("authorization", &full_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(caps["status"], "ready");

    let (status, _, ws_list) = send_json(
        &env.router,
        Method::GET,
        "/api/v1/workspaces",
        &[("authorization", &full_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(ws_list["items"].as_array().is_some_and(|a| !a.is_empty()));

    // Key memory CRUD + capability enforcement
    let (status, _, _) = send_json(
        &env.router,
        Method::PUT,
        "/api/v1/memory/keys/theme",
        &[("authorization", &ro_auth)],
        Some(json!({ "value": "light" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, saved_key) = send_json(
        &env.router,
        Method::PUT,
        "/api/v1/memory/keys/theme",
        &[("authorization", &full_auth)],
        Some(json!({ "value": "light", "category": "preferences" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved_key["key"], "theme");
    assert_eq!(saved_key["value"], "light");

    let (status, _, listed_keys) = send_json(
        &env.router,
        Method::GET,
        "/api/v1/memory/keys",
        &[("authorization", &ro_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        listed_keys["items"]
            .as_array()
            .is_some_and(|a| a.iter().any(|k| k["key"] == "theme"))
    );

    // Memory search + record inspect
    let (status, _, search_res) = send_json(
        &env.router,
        Method::POST,
        "/api/v1/memory/search",
        &[("authorization", &ro_auth)],
        Some(json!({ "query": "Kyoto Rust", "top_n": 5 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(search_res["memories"].is_array());

    let (status, _, inspected) = send_json(
        &env.router,
        Method::GET,
        &format!("/api/v1/memory/records/{}", env.seeded_doc_id),
        &[("authorization", &ro_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(inspected["id"], env.seeded_doc_id);

    // Delete key memory
    let (status, _, deleted) = send_json(
        &env.router,
        Method::DELETE,
        "/api/v1/memory/keys/theme",
        &[("authorization", &full_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted["deleted"], true);

    // Ingestion: open conversation window -> observe event batch -> progress -> finalize
    let (status, _, win) = send_json(
        &env.router,
        Method::POST,
        "/api/v1/conversations",
        &[("authorization", &full_auth)],
        Some(json!({
            "workspace_id": env.workspace_id,
            "integration_id": env.integration_id,
            "external_space_id": "space-1",
            "thread_id": "thread-42"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let window_id = win["id"].as_str().expect("window id").to_string();

    let (status, _, got_win) = send_json(
        &env.router,
        Method::GET,
        &format!("/api/v1/conversations/{window_id}"),
        &[("authorization", &full_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got_win["id"], window_id);

    let (status, _, receipt) = send_json(
        &env.router,
        Method::POST,
        "/api/v1/events/batch",
        &[
            ("authorization", &full_auth),
            ("idempotency-key", "idem-batch-1"),
        ],
        Some(json!({
            "workspace_id": env.workspace_id,
            "integration_id": env.integration_id,
            "external_space_id": "space-1",
            "thread_id": "thread-42",
            "events": [{
                "event_id": "ev-1",
                "type": "message.created",
                "source_message_id": "msg-1",
                "source_revision": 1,
                "speaker": {
                    "external_id": "ext-alice",
                    "display_name": "Alice",
                    "kind": "human"
                },
                "parts": [{ "type": "text", "text": "We shipped Rust transport layer!" }],
                "occurred_at": Utc::now().to_rfc3339()
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let receipt_id = receipt["id"].as_str().expect("receipt id").to_string();

    let (status, _, progress) = send_json(
        &env.router,
        Method::GET,
        &format!("/api/v1/ingestions/{receipt_id}"),
        &[("authorization", &full_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(progress["id"], receipt_id);
    assert_ne!(progress["status"], "complete");

    let (status, _, updated) = send_json(
        &env.router,
        Method::GET,
        &format!("/api/v1/conversations/{window_id}"),
        &[("authorization", &full_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["stream_id"], receipt["stream_id"]);
    assert_eq!(receipt["events"][0]["conversation_id"], window_id);
    let revision = updated["revision"].as_i64().unwrap();
    let (status, _, _) = send_json(
        &env.router,
        Method::POST,
        &format!("/api/v1/conversations/{window_id}/finalize"),
        &[("authorization", &full_auth)],
        Some(json!({ "expected_revision": revision })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let pending = memstation_store::OutboxRepository::pending(
        env.store.as_ref(),
        Utc::now() + chrono::Duration::seconds(1),
        100,
    )
    .await
    .unwrap();
    assert_eq!(
        pending
            .iter()
            .filter(|e| e.aggregate_id == window_id
                && e.event_type == memstation_worker::EVENT_CONVERSATION_FINALIZED)
            .count(),
        1,
        "accepted event windows must reach the real Worker outbox"
    );
    assert!(revision > got_win["revision"].as_i64().unwrap());
    let (status, _, _) = send_json(
        &env.router,
        Method::POST,
        &format!("/api/v1/conversations/{window_id}/finalize"),
        &[("authorization", &full_auth)],
        Some(json!({ "expected_revision": got_win["revision"] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _, _) = send_json(
        &env.router,
        Method::POST,
        &format!("/api/v1/conversations/{window_id}/finalize"),
        &[("authorization", &full_auth)],
        Some(json!({ "expected_revision": revision })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // Lifecycle: candidates, forget, export, operation
    let (status, _, cand) = send_json(
        &env.router,
        Method::POST,
        "/api/v1/memory/candidates",
        &[("authorization", &full_auth)],
        Some(json!({
            "kind": "fact",
            "content": "Alice likes pour-over coffee"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let cand_id = cand["id"].as_str().expect("candidate id").to_string();

    let (status, _, cands) = send_json(
        &env.router,
        Method::GET,
        "/api/v1/memory/candidates",
        &[("authorization", &full_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        cands["items"]
            .as_array()
            .is_some_and(|a| a.iter().any(|c| c["id"] == cand_id))
    );

    let (status, _, export_op) = send_json(
        &env.router,
        Method::POST,
        "/api/v1/exports",
        &[
            ("authorization", &full_auth),
            ("idempotency-key", "idem-export-1"),
        ],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let op_id = export_op["id"].as_str().expect("operation id").to_string();

    let (status, _, op_status) = send_json(
        &env.router,
        Method::GET,
        &format!("/api/v1/operations/{op_id}"),
        &[("authorization", &full_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(op_status["id"], op_id);

    // Admin workspace lifecycle endpoints
    let (status, _, ws_caps) = send_json(
        &env.router,
        Method::GET,
        &format!(
            "/api/admin/workspaces/{}/lifecycle/capabilities",
            env.workspace_id
        ),
        &[("x-admin-token", ADMIN_TOKEN)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ws_caps["status"], "ready");
}

#[tokio::test]
async fn graphql_queries_and_mutations_direct_and_http() {
    let env = setup_env().await;
    let schema = build_schema(env.state.clone());

    let gql_ctx = GraphqlRequestContext {
        user_id: "admin".into(),
        is_admin: true,
    };

    // 1. Direct systemOverview
    let resp = schema
        .execute(
            async_graphql::Request::new(
                r#"{ systemOverview { activeConversations keyMemoryCount recentAuditEvents } }"#,
            )
            .data(gql_ctx.clone()),
        )
        .await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let data = resp.data.into_json().expect("json");
    assert!(data["systemOverview"]["activeConversations"].is_number());
    assert!(data["systemOverview"]["keyMemoryCount"].is_number());

    // 2. Direct createKeyMemory + keyMemories
    let resp = schema
        .execute(
            async_graphql::Request::new(
                r#"mutation {
                    createKeyMemory(key: "editor", value: "neovim", category: "tools") {
                        id
                        key
                        value
                    }
                }"#,
            )
            .data(gql_ctx.clone()),
        )
        .await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let created = resp.data.into_json().expect("json");
    assert_eq!(created["createKeyMemory"]["key"], "editor");
    assert_eq!(created["createKeyMemory"]["value"], "neovim");

    let resp = schema
        .execute(
            async_graphql::Request::new(r#"{ keyMemories { id key value } }"#)
                .data(gql_ctx.clone()),
        )
        .await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let listed = resp.data.into_json().expect("json");
    assert!(
        listed["keyMemories"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|k| k["key"] == "editor"))
    );

    // 3. Direct workspaceDirectory (memory_admin.graphqls snake_case contract)
    let resp = schema
        .execute(
            async_graphql::Request::new(
                r#"{ workspaceDirectory { workspace_mode items { id name } } }"#,
            )
            .data(gql_ctx),
        )
        .await;
    assert!(resp.errors.is_empty(), "errors: {:?}", resp.errors);
    let dir = resp.data.into_json().expect("json");
    assert!(
        dir["workspaceDirectory"]["items"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|w| w["id"] == env.workspace_id))
    );

    // 4. HTTP POST /graphql requires admin auth and executes cleanly with x-admin-token
    let (status, _, _) = send_json(
        &env.router,
        Method::POST,
        "/graphql",
        &[],
        Some(json!({ "query": "{ systemOverview { activeConversations keyMemoryCount } }" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, http_gql) = send_json(
        &env.router,
        Method::POST,
        "/graphql",
        &[("x-admin-token", ADMIN_TOKEN)],
        Some(json!({ "query": "{ systemOverview { activeConversations keyMemoryCount } }" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(http_gql["data"]["systemOverview"]["keyMemoryCount"].is_number());
}

fn with_bearer<T>(body: T, api_key: &str) -> tonic::Request<T> {
    let mut req = tonic::Request::new(body);
    let val = MetadataValue::try_from(format!("Bearer {api_key}")).expect("metadata value");
    req.metadata_mut().insert("authorization", val);
    req
}

fn with_admin_token<T>(body: T) -> tonic::Request<T> {
    let mut req = tonic::Request::new(body);
    let val = MetadataValue::try_from(ADMIN_TOKEN).expect("admin metadata value");
    req.metadata_mut().insert("x-admin-token", val);
    req
}

#[tokio::test]
async fn grpc_all_six_services_and_auth() {
    let env = setup_env().await;

    // Verify all 6 services mount cleanly into tonic::service::Routes.
    let _grpc_routes = build_grpc_router(env.state.clone());

    // 1. HealthService::get_status
    let health_svc = HealthGrpc::new(env.state.clone());
    let status_resp = health_svc
        .get_status(tonic::Request::new(()))
        .await
        .expect("health get_status")
        .into_inner();
    assert_eq!(status_resp.status, "ready");
    assert_eq!(status_resp.version, "1.0.0-test");
    assert!(!status_resp.components.is_empty());

    // 2. GatewayService::list_models & complete + auth checks
    let gw_svc = GatewayGrpc::new(env.state.clone());
    let err = gw_svc
        .list_models(tonic::Request::new(()))
        .await
        .expect_err("unauthenticated must fail");
    assert_eq!(err.code(), Code::Unauthenticated);

    let err = gw_svc
        .list_models(with_bearer((), &env.readonly_api_key))
        .await
        .expect_err("readonly lacks gateway capability");
    assert_eq!(err.code(), Code::PermissionDenied);

    let models_resp = gw_svc
        .list_models(with_bearer((), &env.full_api_key))
        .await
        .expect("list_models")
        .into_inner();
    assert!(!models_resp.items.is_empty());

    let complete_resp = gw_svc
        .complete(with_bearer(
            pb::CompleteRequest {
                request: Some(pb::UnifiedRequest {
                    model: "gpt-4o-mini".into(),
                    messages: vec![pb::UnifiedMessage {
                        role: "user".into(),
                        text: "hello grpc gateway".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            },
            &env.full_api_key,
        ))
        .await
        .expect("complete")
        .into_inner();
    assert!(
        complete_resp
            .response
            .as_ref()
            .and_then(|r| r.message.as_ref())
            .is_some_and(|m| m.text.contains("hello grpc gateway"))
    );

    // 3. MemoryService::upsert_key_memory, list_key_memories, search, delete_key_memory
    let mem_svc = MemoryGrpc::new(env.state.clone());
    let err = mem_svc
        .upsert_key_memory(with_bearer(
            pb::UpsertKeyMemoryRequest {
                key: "lang".into(),
                value: "Rust".into(),
                ..Default::default()
            },
            &env.readonly_api_key,
        ))
        .await
        .expect_err("readonly lacks memory.edit");
    assert_eq!(err.code(), Code::PermissionDenied);

    let upserted = mem_svc
        .upsert_key_memory(with_bearer(
            pb::UpsertKeyMemoryRequest {
                key: "lang".into(),
                value: "Rust".into(),
                category: "tech".into(),
                ..Default::default()
            },
            &env.full_api_key,
        ))
        .await
        .expect("upsert_key_memory")
        .into_inner();
    assert_eq!(upserted.key, "lang");
    assert_eq!(upserted.value, "Rust");

    let listed = mem_svc
        .list_key_memories(with_bearer(
            pb::ListKeyMemoriesRequest {
                top_k: 10,
                ..Default::default()
            },
            &env.readonly_api_key,
        ))
        .await
        .expect("list_key_memories")
        .into_inner();
    assert!(listed.items.iter().any(|k| k.key == "lang"));

    let search = mem_svc
        .search(with_bearer(
            pb::SearchRequest {
                query: "Kyoto".into(),
                top_n: 5,
                ..Default::default()
            },
            &env.readonly_api_key,
        ))
        .await
        .expect("search")
        .into_inner();
    assert_eq!(search.total as usize, search.memories.len());

    let deleted = mem_svc
        .delete_key_memory(with_bearer(
            pb::DeleteKeyMemoryRequest { key: "lang".into() },
            &env.full_api_key,
        ))
        .await
        .expect("delete_key_memory")
        .into_inner();
    assert!(deleted.deleted);

    // 4. AdminService::overview + auth
    let admin_svc = AdminGrpc::new(env.state.clone());
    let err = admin_svc
        .overview(tonic::Request::new(pb::OverviewRequest::default()))
        .await
        .expect_err("admin requires token");
    assert_eq!(err.code(), Code::Unauthenticated);

    let overview = admin_svc
        .overview(with_admin_token(pb::OverviewRequest {
            user_id: "admin".into(),
        }))
        .await
        .expect("admin overview")
        .into_inner();
    assert!(overview.overview.is_some());

    // 5. MemoryDataService::probe
    let data_svc = MemoryDataGrpc::new(env.state.clone());
    let probe = data_svc
        .probe(with_bearer((), &env.full_api_key))
        .await
        .expect("data probe")
        .into_inner();
    assert_eq!(probe.status, "ready");

    // 6. WorkspaceAdminService::workspaces & capabilities
    let ws_admin_svc = WorkspaceAdminGrpc::new(env.state.clone());
    let ws_resp = ws_admin_svc
        .workspaces(with_admin_token(pb::WorkspaceListRequest {
            user_id: "admin".into(),
            limit: 20,
            ..Default::default()
        }))
        .await
        .expect("workspace list")
        .into_inner();
    assert!(
        ws_resp
            .items
            .iter()
            .any(|w| w.id == personal_workspace_id("admin"))
    );

    let caps = ws_admin_svc
        .capabilities(with_admin_token(pb::AdminWorkspaceScope {
            user_id: "admin".into(),
            workspace_id: env.workspace_id.clone(),
            ..Default::default()
        }))
        .await
        .expect("workspace capabilities")
        .into_inner();
    assert_eq!(caps.status, "ready");

    // Verify MemoryDataService window + candidate + export + operation lifecycle via gRPC.
    let win = data_svc
        .open_window(with_bearer(
            pb::OpenWindowRequest {
                window: Some(pb::WindowInput {
                    workspace_id: env.workspace_id.clone(),
                    integration_id: env.integration_id.clone(),
                    external_space_id: "space-1".into(),
                    thread_id: "grpc-thread-1".into(),
                    partition_id: String::new(),
                }),
                idempotency_key: "grpc-win-1".into(),
            },
            &env.full_api_key,
        ))
        .await
        .expect("grpc open_window")
        .into_inner();
    assert!(!win.id.is_empty());

    let got_win = data_svc
        .get_window(with_bearer(
            pb::RecordRequest {
                id: win.id.clone(),
                after: String::new(),
            },
            &env.full_api_key,
        ))
        .await
        .expect("grpc get_window")
        .into_inner();
    assert_eq!(got_win.id, win.id);

    let finalized = data_svc
        .finalize(with_bearer(
            pb::FinalizeWindowRequest {
                id: win.id.clone(),
                expected_revision: got_win.revision,
            },
            &env.full_api_key,
        ))
        .await
        .expect("grpc finalize")
        .into_inner();
    assert_eq!(finalized.id, win.id);

    let cand = data_svc
        .propose(with_bearer(
            pb::CandidateInput {
                kind: "fact".into(),
                content: "gRPC proposed memory fact".into(),
                ..Default::default()
            },
            &env.full_api_key,
        ))
        .await
        .expect("grpc propose")
        .into_inner();
    assert_eq!(cand.kind, "fact");

    let cands = data_svc
        .candidates(with_bearer(pb::RecordRequest::default(), &env.full_api_key))
        .await
        .expect("grpc candidates")
        .into_inner();
    assert!(cands.items.iter().any(|c| c.id == cand.id));

    let export_op = data_svc
        .export(with_bearer(
            pb::ExportRequest {
                idempotency_key: "grpc-export-1".into(),
            },
            &env.full_api_key,
        ))
        .await
        .expect("grpc export")
        .into_inner();
    assert!(!export_op.id.is_empty());

    let op = data_svc
        .operation(with_bearer(
            pb::RecordRequest {
                id: export_op.id.clone(),
                after: String::new(),
            },
            &env.full_api_key,
        ))
        .await
        .expect("grpc operation")
        .into_inner();
    assert_eq!(op.id, export_op.id);

    // Verify WorkspaceAdminService control & generations.
    let control = ws_admin_svc
        .control(with_admin_token(pb::MemoryControlRequest {
            scope: Some(pb::AdminWorkspaceScope {
                user_id: "admin".into(),
                workspace_id: env.workspace_id.clone(),
                ..Default::default()
            }),
            after: String::new(),
            limit: 20,
        }))
        .await
        .expect("grpc control")
        .into_inner();
    assert!(!control.operations.is_empty());

    let gens = ws_admin_svc
        .generations(with_admin_token(pb::AdminWorkspaceScope {
            user_id: "admin".into(),
            workspace_id: env.workspace_id.clone(),
            ..Default::default()
        }))
        .await
        .expect("grpc generations")
        .into_inner();
    assert!(!gens.items.is_empty());
}

#[tokio::test]
async fn http_recovery_barrier_and_broker_loop_guards() {
    let env = setup_env().await;
    let full_auth = format!("Bearer {}", env.full_api_key);

    // 1. Internal broker loop protection returns 409 on gateway protocol endpoints.
    let (status, _, body) = send_json(
        &env.router,
        Method::POST,
        "/v1/chat/completions",
        &[
            ("authorization", &full_auth),
            ("x-memstation-internal-call", "1"),
        ],
        Some(json!({
            "model": "gpt-4o-mini",
            "messages": [{"role": "user", "content": "loop"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "broker_loop");

    // 2. Data-ready barrier blocks memory/data routes with 503 while exempting health/config/capabilities.
    let blocked_state = Arc::new(
        AppState::new(
            env.state.services.clone(),
            env.state.inspector.clone(),
            env.state.health.clone(),
            env.state.models.clone(),
            env.state.rate_limiter.clone(),
            env.state.session.clone(),
            env.state.config.clone(),
        )
        .with_data_ready(Arc::new(|| Err("recovery in progress".into()))),
    );
    let blocked_router = build_router(blocked_state);

    let (status, _, body) = send_json(
        &blocked_router,
        Method::POST,
        "/api/v1/memory/search",
        &[("authorization", &full_auth)],
        Some(json!({ "query": "test" })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "memory_recovery_pending");

    // Exempt paths still succeed while barrier is active.
    let (status, _, _) = send_json(&blocked_router, Method::GET, "/health/live", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send_json(
        &blocked_router,
        Method::GET,
        "/api/v1/capabilities",
        &[("authorization", &full_auth)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn admin_cache_observability_clear_flush_and_token_cache_hit_rate() {
    let env = setup_env().await;

    // 1. GET /api/admin/cache exposes inference_kv, rerank_score_cache, and embedding_cache.
    let (status, _, body) = send_json(
        &env.router,
        Method::GET,
        "/api/admin/cache",
        &[("x-admin-token", ADMIN_TOKEN)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["inference_kv"].is_object());
    assert!(body["rerank_score_cache"]["l1_capacity"].is_number());
    assert!(body["rerank_score_cache"]["hit_rate"].is_number());
    assert!(body["embedding_cache"]["l1_capacity"].is_number());
    assert!(body["embedding_cache"]["hit_rate"].is_number());

    // 2. POST /api/admin/cache/clear supports explicit scopes and rejects invalid scopes / malformed JSON.
    let (status, _, cleared) = send_json(
        &env.router,
        Method::POST,
        "/api/admin/cache/clear",
        &[("x-admin-token", ADMIN_TOKEN)],
        Some(json!({ "scope": "all" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cleared["cleared"], true);

    let (status, _, _) = send_json(
        &env.router,
        Method::POST,
        "/api/admin/cache/clear",
        &[("x-admin-token", ADMIN_TOKEN)],
        Some(json!({ "scope": "invalid_scope" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 3. POST /api/admin/cache/flush returns cleanly with files_written count.
    let (status, _, flushed) = send_json(
        &env.router,
        Method::POST,
        "/api/admin/cache/flush",
        &[("x-admin-token", ADMIN_TOKEN)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(flushed["flushed"].is_boolean());
    assert!(flushed["files_written"].is_number());

    // 4. GET /api/admin/stats/tokens exposes prompt cache fields including cache_hit_rate.
    let (status, _, stats) = send_json(
        &env.router,
        Method::GET,
        "/api/admin/stats/tokens",
        &[("x-admin-token", ADMIN_TOKEN)],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let item = &stats["items"][0];
    assert!(item["cached_input_tokens"].is_number());
    assert!(item["cache_creation_tokens"].is_number());
    assert!(item["cache_hit_rate"].is_number());
}
