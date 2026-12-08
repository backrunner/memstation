use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use memstation_domain::{ModelCapability, Provider};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tracing_subscriber::EnvFilter;

/// Atomic lock-free runtime Duration holder.
#[derive(Debug)]
pub struct AtomicDuration {
    millis: AtomicU64,
}

impl AtomicDuration {
    pub fn new(d: Duration) -> Self {
        Self {
            millis: AtomicU64::new(d.as_millis() as u64),
        }
    }

    pub fn load(&self) -> Duration {
        Duration::from_millis(self.millis.load(Ordering::Relaxed))
    }

    pub fn store(&self, d: Duration) {
        self.millis.store(d.as_millis() as u64, Ordering::Relaxed);
    }
}

/// Model capability registry exposed at `GET /v1/models` and gRPC `ListModels`.
#[derive(Debug, Default)]
pub struct ModelRegistry {
    models: RwLock<Vec<ModelCapability>>,
}

impl ModelRegistry {
    pub fn new(initial: Vec<ModelCapability>) -> Self {
        Self {
            models: RwLock::new(initial),
        }
    }

    pub fn default_registry() -> Self {
        Self::new(vec![
            ModelCapability {
                id: "gpt-4o-mini".into(),
                provider: Provider::OpenAICompatible,
                role: "chat".into(),
                supports_tools: true,
                supports_stream: true,
                input_modalities: vec!["text".into(), "image".into()],
            },
            ModelCapability {
                id: "claude-sonnet-4-20250514".into(),
                provider: Provider::Anthropic,
                role: "chat".into(),
                supports_tools: true,
                supports_stream: true,
                input_modalities: vec!["text".into(), "image".into(), "pdf".into()],
            },
            ModelCapability {
                id: "gemini-2.5-flash".into(),
                provider: Provider::Gemini,
                role: "chat".into(),
                supports_tools: true,
                supports_stream: true,
                input_modalities: vec![
                    "text".into(),
                    "image".into(),
                    "audio".into(),
                    "video".into(),
                ],
            },
        ])
    }

    pub fn list(&self) -> Vec<ModelCapability> {
        self.models.read().clone()
    }

    pub fn upsert(&self, cap: ModelCapability) {
        let mut guard = self.models.write();
        if let Some(existing) = guard
            .iter_mut()
            .find(|m| m.id == cap.id && m.provider == cap.provider)
        {
            *existing = cap;
        } else {
            guard.push(cap);
        }
    }
}

pub type HealthCheckFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthComponent {
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Default)]
pub struct HealthRegistry {
    checks: RwLock<HashMap<String, HealthCheckFn>>,
}

impl HealthRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<F, Fut>(&self, name: impl Into<String>, check: F)
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        self.checks
            .write()
            .insert(name.into(), Arc::new(move || Box::pin(check())));
    }

    pub fn unregister(&self, name: &str) {
        self.checks.write().remove(name);
    }

    pub async fn evaluate(&self) -> (bool, Vec<HealthComponent>) {
        let entries: Vec<(String, HealthCheckFn)> = self
            .checks
            .read()
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        let mut all_ok = true;
        let mut components = Vec::with_capacity(entries.len());
        for (name, check) in entries {
            match check().await {
                Ok(()) => components.push(HealthComponent {
                    name,
                    status: "ok".into(),
                    error: String::new(),
                }),
                Err(err) => {
                    all_ok = false;
                    components.push(HealthComponent {
                        name,
                        status: "error".into(),
                        error: err,
                    });
                }
            }
        }
        components.sort_by(|a, b| a.name.cmp(&b.name));
        (all_ok, components)
    }
}

pub fn init_tracing(log_level: &str, otlp_endpoint: &str) {
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_otlp::WithExportConfig as _;
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    let filter = EnvFilter::try_new(log_level)
        .or_else(|_| EnvFilter::try_from_default_env())
        .unwrap_or_else(|_| EnvFilter::new("info"));

    let endpoint = otlp_endpoint.trim();
    if !endpoint.is_empty()
        && let Ok(exporter) = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_endpoint(endpoint)
            .build()
    {
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .build();
        let tracer = provider.tracer("memstation");
        opentelemetry::global::set_tracer_provider(provider);
        let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer);
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer().json().with_target(true))
            .with(otel_layer)
            .try_init();
        return;
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .json()
        .try_init();
}
