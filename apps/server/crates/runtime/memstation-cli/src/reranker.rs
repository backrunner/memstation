//! Standalone loopback HTTP inference server backed directly by `memstation-metal`
//! (`LocalRuntimeManager`).
//!
//! Routes:
//! - `GET  /health`
//! - `POST /admin/load`
//! - `POST /rerank` and `POST /v1/rerank`
//! - `POST /rerank/cascade` and `POST /v1/rerank/cascade`
//! - `POST /rerank/prepare` and `POST /v1/rerank/prepare`
//! - `POST /embeddings` and `POST /v1/embeddings`

use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use axum::extract::State;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Args;
use memstation_config::constant_time_eq;
use memstation_metal::{
    EmbedInputType, LocalRuntimeConfig, LocalRuntimeManager, MetalError, RuntimeMode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::bootstrap::shutdown_signal;

#[derive(Debug, Clone, Args)]
pub struct RerankerArgs {
    /// Bind host (loopback recommended).
    #[arg(long, env = "MEMSTATION_RERANK_HOST", default_value = "127.0.0.1")]
    pub host: String,

    /// Bind port.
    #[arg(long, env = "MEMSTATION_RERANK_PORT", default_value_t = 18082)]
    pub port: u16,

    /// Local backend mode: auto, metal, or llama.
    #[arg(long, env = "MEMSTATION_RERANK_BACKEND", default_value = "auto")]
    pub backend: String,

    /// Optional primary reranker Hugging Face repo ID, local directory, or .gguf file.
    #[arg(long, env = "MEMSTATION_RERANK_LOCAL_MODEL", default_value = "")]
    pub model: String,

    /// Optional extra co-resident reranker model (at most 1 extra; max 2 total).
    #[arg(long = "extra-model")]
    pub extra_models: Vec<String>,

    /// Optional causal embedding Hugging Face repo ID or local directory.
    #[arg(long, env = "MEMSTATION_EMBEDDING_LOCAL_MODEL", default_value = "")]
    pub embed_model: String,

    /// Optional Matryoshka truncation dimensions (0 = native model hidden_size).
    #[arg(long, env = "MEMSTATION_EMBEDDING_DIMENSIONS", default_value_t = 0)]
    pub embed_dimensions: usize,

    /// Public alias exposed in rerank responses for the primary model.
    #[arg(long, env = "MEMSTATION_RERANK_ALIAS", default_value = "local-ranker")]
    pub alias: String,

    /// Reranker prompt profile (auto, qwen3_reranker, mxbai_rerank_v2, bge_reranker_gemma, generic_causal).
    #[arg(long, env = "MEMSTATION_RERANK_PROFILE", default_value = "auto")]
    pub profile: String,

    /// Optional bearer API key required on mutating and inference endpoints.
    #[arg(long, env = "MEMSTATION_RERANK_LOCAL_API_KEY", default_value = "")]
    pub api_key: String,

    #[arg(
        long,
        env = "MEMSTATION_RERANK_LOCAL_MAX_BATCH_DOCS",
        default_value_t = 64
    )]
    pub max_batch_docs: usize,

    #[arg(
        long,
        env = "MEMSTATION_RERANK_LOCAL_MAX_BATCH_TOKENS",
        default_value_t = 16384
    )]
    pub max_batch_tokens: usize,

    #[arg(
        long,
        env = "MEMSTATION_RERANK_LOCAL_MAX_DOC_TOKENS",
        default_value_t = 24576
    )]
    pub max_doc_tokens: usize,

    #[arg(
        long,
        env = "MEMSTATION_RERANK_LOCAL_CACHE_LIMIT_MB",
        default_value_t = 2048
    )]
    pub cache_limit_mb: usize,

    /// Disable query-prefix KV caching.
    #[arg(long, default_value_t = false)]
    pub no_prefix_cache: bool,
}

#[derive(Clone)]
pub struct RerankerHttpState {
    pub manager: Arc<LocalRuntimeManager>,
    pub api_key: String,
    pub max_batch_docs: usize,
    pub max_batch_tokens: usize,
}

pub async fn run_reranker(args: RerankerArgs) -> Result<()> {
    let mode_raw = args.backend.trim();
    let mode = RuntimeMode::from_str(mode_raw)
        .map_err(|e| anyhow!("invalid --backend {mode_raw:?}: {e}"))?;
    if !mode.is_enabled() {
        return Err(anyhow!("reranker backend cannot be 'off'"));
    }

    let primary = args.model.trim().to_string();
    let embed = args.embed_model.trim().to_string();
    if primary.is_empty() && args.extra_models.is_empty() && embed.is_empty() {
        return Err(anyhow!(
            "at least one of --model (MEMSTATION_RERANK_LOCAL_MODEL) or --embed-model (MEMSTATION_EMBEDDING_LOCAL_MODEL) is required"
        ));
    }

    let cfg = LocalRuntimeConfig {
        mode,
        model: primary,
        extra_models: args.extra_models.clone(),
        embed_model: embed,
        embed_dimensions: args.embed_dimensions,
        alias: args.alias.clone(),
        profile: args.profile.clone(),
        api_key: args.api_key.clone(),
        max_batch_docs: args.max_batch_docs,
        max_batch_tokens: args.max_batch_tokens,
        max_doc_tokens: args.max_doc_tokens,
        cache_limit_mb: args.cache_limit_mb,
        use_prefix_cache: !args.no_prefix_cache,
        startup_timeout: Duration::from_secs(120),
        ..LocalRuntimeConfig::default()
    }
    .normalized();
    cfg.validate()
        .map_err(|e| anyhow!("invalid reranker configuration: {e}"))?;

    let manager = Arc::new(LocalRuntimeManager::new(cfg.clone()));
    let health = manager
        .start()
        .await
        .map_err(|e| anyhow!("start local inference runtime: {e}"))?;

    let addr: SocketAddr = format!("{}:{}", args.host.trim(), args.port)
        .parse()
        .with_context(|| format!("invalid bind address {}:{}", args.host, args.port))?;
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind reranker HTTP listener on {addr}"))?;

    tracing::info!(
        addr = %listener.local_addr()?,
        backend = ?health.backend,
        models = ?health.active_models,
        embed_model = ?health.active_embed_model,
        device = %health.device,
        "starting memstation local reranker HTTP server"
    );

    let state = RerankerHttpState {
        manager: Arc::clone(&manager),
        api_key: args.api_key.trim().to_string(),
        max_batch_docs: cfg.max_batch_docs,
        max_batch_tokens: cfg.max_batch_tokens,
    };

    let serve_result = axum::serve(listener, build_reranker_router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await;

    manager.close();
    serve_result.context("reranker HTTP server exited with error")
}

pub fn build_reranker_router(state: RerankerHttpState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/admin/load", post(admin_load_handler))
        .route("/rerank", post(rerank_handler))
        .route("/v1/rerank", post(rerank_handler))
        .route("/rerank/cascade", post(rerank_cascade_handler))
        .route("/v1/rerank/cascade", post(rerank_cascade_handler))
        .route("/rerank/prepare", post(rerank_prepare_handler))
        .route("/v1/rerank/prepare", post(rerank_prepare_handler))
        .route("/embeddings", post(embeddings_handler))
        .route("/v1/embeddings", post(embeddings_handler))
        .with_state(state)
}

fn check_auth(headers: &HeaderMap, expected_key: &str) -> bool {
    if expected_key.is_empty() {
        return true;
    }
    let Some(raw) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let trimmed = raw.trim();
    let token = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
        trimmed[7..].trim()
    } else {
        trimmed
    };
    constant_time_eq(token.as_bytes(), expected_key.as_bytes())
}

fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

fn map_metal_err(err: MetalError) -> Response {
    let status = match err {
        MetalError::ModelNotLoaded(_) | MetalError::SchedulerShutdown => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        MetalError::InvalidConfig(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    json_err(status, err.to_string())
}

async fn health_handler(State(state): State<RerankerHttpState>) -> Response {
    let h = state.manager.health();
    let status_text = if h.state == "error" || h.state == "stopped" {
        "error"
    } else {
        "ok"
    };
    let code = if status_text == "ok" {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        code,
        Json(json!({
            "status": status_text,
            "state": h.state,
            "backend": h.backend.map(|b| b.as_str()).unwrap_or(""),
            "metal_supported": h.metal_supported,
            "model": h.active_model.clone().unwrap_or_default(),
            "models": h.active_models,
            "embed_model": h.active_embed_model.clone().unwrap_or_default(),
            "embed_dimensions": h.embed_dimensions,
            "embed_profile": h.embed_profile.clone().unwrap_or_default(),
            "embed_kernel": h.embed_kernel.clone().unwrap_or_default(),
            "profile": h.profile.clone().unwrap_or_default(),
            "profiles": h.profiles,
            "kernels": h.kernels,
            "device": h.device,
            "prefix_cache": h.prefix_cache,
            "max_batch_docs": state.max_batch_docs,
            "max_batch_tokens": state.max_batch_tokens,
            "cached_models": h.cached_models,
            "cached_embed_models": h.cached_embed_models,
            "error": h.error,
        })),
    )
        .into_response()
}

async fn admin_load_handler(
    State(state): State<RerankerHttpState>,
    headers: HeaderMap,
    payload: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if !check_auth(&headers, &state.api_key) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Ok(Json(Value::Object(body))) = payload else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        );
    };

    let update_rerank = body.contains_key("models") || body.contains_key("model");
    let update_embed = body.contains_key("embed_model");
    if !update_rerank && !update_embed {
        return json_err(
            StatusCode::BAD_REQUEST,
            "model, models, or embed_model is required",
        );
    }

    let mut rerank_models = Vec::new();
    if let Some(Value::Array(items)) = body.get("models") {
        for item in items {
            let model_id = match item {
                Value::String(s) => s.trim().to_string(),
                Value::Object(map) => map
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                _ => String::new(),
            };
            if !model_id.is_empty() && !rerank_models.contains(&model_id) {
                rerank_models.push(model_id);
            }
        }
    } else if let Some(Value::String(s)) = body.get("model") {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            rerank_models.push(trimmed.to_string());
        }
    }

    let embed_model = body
        .get("embed_model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let embed_dims = body
        .get("embed_dimensions")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;

    let res = match (update_rerank, update_embed) {
        (true, true) => {
            state
                .manager
                .ensure_models(&rerank_models, embed_model, embed_dims)
                .await
        }
        (true, false) => {
            if rerank_models.is_empty() {
                state.manager.release_rerank().await
            } else {
                state.manager.ensure_rerank_models(&rerank_models).await
            }
        }
        (false, true) => match embed_model {
            Some(m) => state.manager.ensure_embedding_model(m, embed_dims).await,
            None => state.manager.release_embedding().await,
        },
        (false, false) => unreachable!(),
    };

    match res {
        Ok(h) => (StatusCode::OK, Json(h)).into_response(),
        Err(err) => map_metal_err(err),
    }
}

#[derive(Debug, Deserialize)]
struct RerankHttpRequest {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    query: String,
    documents: Vec<String>,
    #[serde(default)]
    top_n: Option<usize>,
}

async fn rerank_handler(
    State(state): State<RerankerHttpState>,
    headers: HeaderMap,
    payload: Result<Json<RerankHttpRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if !check_auth(&headers, &state.api_key) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Ok(Json(req)) = payload else {
        return json_err(StatusCode::BAD_REQUEST, "invalid rerank JSON payload");
    };
    let model = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match state
        .manager
        .rerank(model, &req.query, &req.documents, req.top_n)
        .await
    {
        Ok(out) => (StatusCode::OK, Json(out)).into_response(),
        Err(err) => map_metal_err(err),
    }
}

#[derive(Debug, Deserialize)]
struct CascadeHttpRequest {
    #[serde(default)]
    stage1_model: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    stage2_model: Option<String>,
    #[serde(default)]
    query: String,
    documents: Vec<String>,
    #[serde(default)]
    document_ids: Option<Vec<String>>,
    #[serde(default)]
    promote_k: Option<usize>,
}

async fn rerank_cascade_handler(
    State(state): State<RerankerHttpState>,
    headers: HeaderMap,
    payload: Result<Json<CascadeHttpRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if !check_auth(&headers, &state.api_key) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Ok(Json(req)) = payload else {
        return json_err(StatusCode::BAD_REQUEST, "invalid cascade JSON payload");
    };
    let s1 = if !req.stage1_model.trim().is_empty() {
        req.stage1_model.trim()
    } else {
        req.model.trim()
    };
    let s2 = req
        .stage2_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let promote_k = req.promote_k.unwrap_or(req.documents.len());
    match state
        .manager
        .rerank_cascade(
            s1,
            s2,
            &req.query,
            &req.documents,
            req.document_ids.as_deref(),
            promote_k,
        )
        .await
    {
        Ok(out) => (StatusCode::OK, Json(out)).into_response(),
        Err(err) => map_metal_err(err),
    }
}

#[derive(Debug, Deserialize)]
struct PrepareHttpRequest {
    #[serde(default)]
    query: String,
    #[serde(default)]
    models: Option<Vec<String>>,
    #[serde(default)]
    model: Option<String>,
}

async fn rerank_prepare_handler(
    State(state): State<RerankerHttpState>,
    headers: HeaderMap,
    payload: Result<Json<PrepareHttpRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if !check_auth(&headers, &state.api_key) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Ok(Json(req)) = payload else {
        return json_err(StatusCode::BAD_REQUEST, "invalid prepare JSON payload");
    };
    let query = req.query.trim();
    if query.is_empty() {
        return (
            StatusCode::OK,
            Json(json!({ "status": "skipped", "scheduled": [] })),
        )
            .into_response();
    }

    let model_list: Option<Vec<String>> = match (req.models, req.model) {
        (Some(list), _) => {
            let clean: Vec<String> = list
                .into_iter()
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .collect();
            (!clean.is_empty()).then_some(clean)
        }
        (None, Some(single)) => {
            let trimmed = single.trim().to_string();
            (!trimmed.is_empty()).then_some(vec![trimmed])
        }
        (None, None) => None,
    };

    let scheduled = state.manager.prewarm_query_kv(query, model_list.as_deref());
    if scheduled.is_empty() {
        (
            StatusCode::OK,
            Json(json!({ "status": "cached", "scheduled": [] })),
        )
            .into_response()
    } else {
        (
            StatusCode::ACCEPTED,
            Json(json!({ "status": "accepted", "scheduled": scheduled })),
        )
            .into_response()
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum EmbedInputPayload {
    Single(String),
    Batch(Vec<String>),
}

#[derive(Debug, Deserialize)]
struct EmbeddingsHttpRequest {
    #[serde(default)]
    model: Option<String>,
    input: EmbedInputPayload,
    #[serde(default)]
    dimensions: Option<usize>,
    #[serde(default)]
    input_type: String,
}

async fn embeddings_handler(
    State(state): State<RerankerHttpState>,
    headers: HeaderMap,
    payload: Result<Json<EmbeddingsHttpRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if !check_auth(&headers, &state.api_key) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Ok(Json(req)) = payload else {
        return json_err(StatusCode::BAD_REQUEST, "invalid embeddings JSON payload");
    };

    let texts = match req.input {
        EmbedInputPayload::Single(s) => vec![s],
        EmbedInputPayload::Batch(v) => v,
    };
    let input_type = match req.input_type.trim().to_ascii_lowercase().as_str() {
        "query" => EmbedInputType::Query,
        "document" => EmbedInputType::Document,
        _ => EmbedInputType::Auto,
    };
    let model = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match state
        .manager
        .embed(model, &texts, input_type, req.dimensions)
        .await
    {
        Ok(out) => {
            let data: Vec<Value> = out
                .embeddings
                .into_iter()
                .enumerate()
                .map(|(i, embedding)| {
                    json!({
                        "object": "embedding",
                        "index": i,
                        "embedding": embedding,
                    })
                })
                .collect();
            (
                StatusCode::OK,
                Json(json!({
                    "object": "list",
                    "model": out.model,
                    "data": data,
                    "usage": {
                        "prompt_tokens": out.prompt_tokens,
                        "total_tokens": out.prompt_tokens,
                    },
                    "meta": out.meta,
                })),
            )
                .into_response()
        }
        Err(err) => map_metal_err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reranker_http_router_health_auth_and_unloaded_model_behavior() {
        let manager = Arc::new(LocalRuntimeManager::new(LocalRuntimeConfig::default()));
        let state = RerankerHttpState {
            manager: Arc::clone(&manager),
            api_key: "test-secret".into(),
            max_batch_docs: 64,
            max_batch_tokens: 16384,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, build_reranker_router(state))
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });

        let client = reqwest::Client::new();
        let health: Value = client
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["status"], "ok");

        // Missing auth header returns 401.
        let unauth = client
            .post(format!("http://{addr}/v1/rerank"))
            .json(&json!({"query": "hello", "documents": ["a"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Authorized request with no loaded model returns 503.
        let unloaded = client
            .post(format!("http://{addr}/v1/rerank"))
            .header("Authorization", "Bearer test-secret")
            .json(&json!({"query": "hello", "documents": ["a"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(unloaded.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Prepare with empty query returns 200 skipped.
        let skipped: Value = client
            .post(format!("http://{addr}/rerank/prepare"))
            .header("Authorization", "Bearer test-secret")
            .json(&json!({"query": ""}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(skipped["status"], "skipped");

        let _ = tx.send(());
        server.await.unwrap();
        manager.close();
    }
}
