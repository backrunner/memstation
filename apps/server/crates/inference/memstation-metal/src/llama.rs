//! `llama-server` subprocess fallback backend for `.gguf` models and non-macOS platforms.

use crate::config::{
    EmbedMeta, EmbedOutput, LocalRuntimeConfig, RerankMeta, RerankOutput, RerankResult,
};
use crate::error::{MetalError, Result};
use parking_lot::Mutex;
use serde::Deserialize;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Managed loopback `llama-server` process for GGUF rerank/embedding inference.
pub struct LlamaServerBackend {
    endpoint: String,
    api_key: String,
    model: String,
    alias: String,
    rerank_mode: bool,
    client: reqwest::Client,
    child: Mutex<Option<Child>>,
}

impl LlamaServerBackend {
    /// Spawn `llama-server` on a loopback port and poll `/health` until ready.
    pub async fn start(cfg: &LocalRuntimeConfig) -> Result<Self> {
        let (model, rerank_mode) = if !cfg.model.trim().is_empty() {
            (cfg.model.trim().to_string(), true)
        } else if !cfg.embed_model.trim().is_empty() {
            (cfg.embed_model.trim().to_string(), false)
        } else {
            return Err(MetalError::InvalidConfig(
                "llama-server backend requires a model path".to_string(),
            ));
        };

        let port = if cfg.port != 0 {
            cfg.port
        } else {
            allocate_loopback_port()?
        };
        let endpoint = format!("http://127.0.0.1:{port}");

        let mut cmd = Command::new(&cfg.llama_bin);
        cmd.args(build_llama_server_args(cfg, &model, port));
        if !cfg.api_key.is_empty() {
            cmd.env("LLAMA_API_KEY", &cfg.api_key);
        }
        cmd.stdout(Stdio::null()).stderr(Stdio::null());

        let child = cmd.spawn().map_err(|e| {
            MetalError::LlamaServer(format!("failed to spawn {:?}: {e}", cfg.llama_bin))
        })?;

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()?;

        let backend = Self {
            endpoint: endpoint.clone(),
            api_key: cfg.api_key.clone(),
            model,
            alias: cfg.alias.clone(),
            rerank_mode,
            client,
            child: Mutex::new(Some(child)),
        };

        let deadline = Instant::now() + cfg.startup_timeout;
        loop {
            if backend.check_health().await.is_ok() {
                tracing::info!(
                    endpoint = %backend.endpoint,
                    model = %backend.model,
                    "llama-server fallback backend ready"
                );
                return Ok(backend);
            }
            {
                let mut guard = backend.child.lock();
                if let Some(ch) = guard.as_mut()
                    && let Ok(Some(status)) = ch.try_wait()
                {
                    return Err(MetalError::LlamaServer(format!(
                        "llama-server exited prematurely during startup with status {status}"
                    )));
                }
            }
            if Instant::now() >= deadline {
                backend.stop();
                return Err(MetalError::LlamaServer(format!(
                    "llama-server did not pass /health within {:?}",
                    cfg.startup_timeout
                )));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn alias(&self) -> &str {
        &self.alias
    }

    pub fn supports_rerank(&self) -> bool {
        self.rerank_mode
    }

    pub fn supports_embed(&self) -> bool {
        !self.rerank_mode
    }

    pub async fn check_health(&self) -> Result<()> {
        let resp = self
            .client
            .get(format!("{}/health", self.endpoint))
            .timeout(Duration::from_secs(2))
            .send()
            .await?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(MetalError::LlamaServer(format!(
                "llama-server /health returned {}",
                resp.status()
            )))
        }
    }

    pub async fn rerank(
        &self,
        query: &str,
        documents: &[String],
        top_n: Option<usize>,
    ) -> Result<RerankOutput> {
        if documents.is_empty() {
            return Ok(RerankOutput {
                model: self.alias.clone(),
                results: Vec::new(),
                meta: RerankMeta {
                    kernel: "llama_server".to_string(),
                    coalesced_requests: 1,
                    ..Default::default()
                },
            });
        }
        let t0 = Instant::now();
        let top = top_n
            .filter(|&n| n > 0 && n <= documents.len())
            .unwrap_or(documents.len());
        let body = serde_json::json!({
            "model": self.alias,
            "query": query,
            "documents": documents,
            "top_n": top,
        });
        let mut req = self
            .client
            .post(format!("{}/v1/rerank", self.endpoint))
            .json(&body);
        if !self.api_key.is_empty() {
            req = req.bearer_auth(&self.api_key);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(MetalError::LlamaServer(format!(
                "llama-server /v1/rerank failed ({status}): {text}"
            )));
        }

        #[derive(Deserialize)]
        struct LlamaRerankResp {
            #[serde(default)]
            model: String,
            results: Vec<RerankResult>,
        }
        let parsed: LlamaRerankResp = resp.json().await?;
        let mut results = parsed.results;
        results.sort_by(|a, b| {
            b.relevance_score
                .total_cmp(&a.relevance_score)
                .then_with(|| a.index.cmp(&b.index))
        });
        results.truncate(top);

        let gpu_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        Ok(RerankOutput {
            model: if parsed.model.is_empty() {
                self.alias.clone()
            } else {
                parsed.model
            },
            results,
            meta: RerankMeta {
                batches: 1,
                gpu_ms,
                kernel: "llama_server".to_string(),
                coalesced_requests: 1,
                ..Default::default()
            },
        })
    }

    pub async fn embed(&self, texts: &[String], dimensions: Option<usize>) -> Result<EmbedOutput> {
        if texts.is_empty() {
            return Ok(EmbedOutput {
                model: self.alias.clone(),
                embeddings: Vec::new(),
                prompt_tokens: 0,
                meta: EmbedMeta {
                    dimensions: dimensions.unwrap_or(0),
                    kernel: "llama_server".to_string(),
                    coalesced_requests: 1,
                    ..Default::default()
                },
            });
        }
        let t0 = Instant::now();
        let mut body = serde_json::json!({
            "model": self.alias,
            "input": texts,
        });
        if let Some(d) = dimensions
            && d > 0
        {
            body["dimensions"] = serde_json::json!(d);
        }
        let mut req = self
            .client
            .post(format!("{}/v1/embeddings", self.endpoint))
            .json(&body);
        if !self.api_key.is_empty() {
            req = req.bearer_auth(&self.api_key);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(MetalError::LlamaServer(format!(
                "llama-server /v1/embeddings failed ({status}): {text}"
            )));
        }

        #[derive(Deserialize)]
        struct Item {
            index: usize,
            embedding: Vec<f32>,
        }
        #[derive(Deserialize)]
        struct Usage {
            #[serde(default)]
            prompt_tokens: usize,
        }
        #[derive(Deserialize)]
        struct LlamaEmbedResp {
            #[serde(default)]
            model: String,
            data: Vec<Item>,
            #[serde(default)]
            usage: Option<Usage>,
        }
        let mut parsed: LlamaEmbedResp = resp.json().await?;
        parsed.data.sort_by_key(|x| x.index);
        let embeddings: Vec<Vec<f32>> = parsed.data.into_iter().map(|x| x.embedding).collect();
        let dims = embeddings.first().map(|v| v.len()).unwrap_or(0);
        let prompt_tokens = parsed.usage.map(|u| u.prompt_tokens).unwrap_or(0);
        let gpu_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

        Ok(EmbedOutput {
            model: if parsed.model.is_empty() {
                self.alias.clone()
            } else {
                parsed.model
            },
            embeddings,
            prompt_tokens,
            meta: EmbedMeta {
                batches: 1,
                prompt_tokens,
                dimensions: dims,
                gpu_ms,
                kernel: "llama_server".to_string(),
                coalesced_requests: 1,
                ..Default::default()
            },
        })
    }

    pub fn stop(&self) {
        if let Some(mut child) = self.child.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for LlamaServerBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

fn allocate_loopback_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

/// Builds the exact command-line arguments passed to `llama-server`, including
/// unified KV pooling (`-kvu`), configurable KV quantization (`-ctk` / `-ctv`,
/// default `q8_0` halving 32K context VRAM), and prompt RAM cache (`--cache-ram`).
pub fn build_llama_server_args(cfg: &LocalRuntimeConfig, model: &str, port: u16) -> Vec<String> {
    let mut args = vec![
        "--model".to_string(),
        model.to_string(),
        "--alias".to_string(),
        cfg.alias.clone(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        port.to_string(),
        "--ctx-size".to_string(),
        cfg.context_size.to_string(),
        "--batch-size".to_string(),
        cfg.batch_size.to_string(),
        "--ubatch-size".to_string(),
        cfg.ubatch_size.to_string(),
        "--parallel".to_string(),
        cfg.parallel.to_string(),
        "-kvu".to_string(),
        "--log-verbosity".to_string(),
        "1".to_string(),
    ];

    let kv_type = cfg.kv_cache_type.trim();
    if !kv_type.is_empty() && !kv_type.eq_ignore_ascii_case("f16") {
        args.push("-ctk".to_string());
        args.push(kv_type.to_string());
        args.push("-ctv".to_string());
        args.push(kv_type.to_string());
    }

    if cfg.cache_ram_mb > 0 {
        args.push("--cache-ram".to_string());
        args.push(cfg.cache_ram_mb.to_string());
    }

    if !cfg.model.trim().is_empty() {
        args.push("--reranking".to_string());
    } else {
        args.push("--embeddings".to_string());
    }

    args
}
