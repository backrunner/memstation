use std::collections::HashSet;
use std::sync::Arc;

use memstation_config::{
    AdminSessionManager, Config, HealthRegistry, ModelRegistry, RateLimiter, constant_time_eq,
};
use memstation_service::Services;
pub use memstation_service::TaskPublisher;
use memstation_worker::QueueInspector;

/// Optional barrier invoked before serving memory/data-plane operations (e.g. deletion recovery).
pub type DataReadyCheck = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// Shared runtime state injected across HTTP, GraphQL, and gRPC transports.
pub struct AppState {
    pub services: Arc<Services>,
    pub inspector: Arc<dyn QueueInspector>,
    pub health: Arc<HealthRegistry>,
    pub models: Arc<ModelRegistry>,
    pub rate_limiter: Arc<RateLimiter>,
    pub session: Arc<AdminSessionManager>,
    pub config: Config,
    pub task_publisher: Option<Arc<dyn TaskPublisher>>,
    pub data_ready: Option<DataReadyCheck>,
}

impl AppState {
    pub fn new(
        services: Arc<Services>,
        inspector: Arc<dyn QueueInspector>,
        health: Arc<HealthRegistry>,
        models: Arc<ModelRegistry>,
        rate_limiter: Arc<RateLimiter>,
        session: Arc<AdminSessionManager>,
        config: Config,
    ) -> Self {
        Self {
            services,
            inspector,
            health,
            models,
            rate_limiter,
            session,
            config,
            task_publisher: None,
            data_ready: None,
        }
    }

    pub fn with_task_publisher(mut self, publisher: Arc<dyn TaskPublisher>) -> Self {
        self.task_publisher = Some(publisher);
        self
    }

    pub fn with_data_ready(mut self, check: DataReadyCheck) -> Self {
        self.data_ready = Some(check);
        self
    }

    /// Verifies a plaintext admin token against the configured token in constant time.
    pub fn authenticate_admin_token(&self, token: &str) -> bool {
        let expected = self.config.admin_token.trim();
        let candidate = token.trim();
        if expected.is_empty() || candidate.is_empty() {
            return false;
        }
        constant_time_eq(expected.as_bytes(), candidate.as_bytes())
    }

    /// Verifies a signed `memstation_admin_session` cookie value.
    pub fn verify_admin_cookie(&self, cookie_value: &str) -> bool {
        !cookie_value.trim().is_empty() && self.session.verify(cookie_value)
    }

    /// Evaluates whether `origin` is permitted under the live CORS allowlist.
    ///
    /// Matches Go's `currentCORSOriginPolicy`: when no concrete origins are configured,
    /// any non-empty origin is permitted; otherwise exact allowlist matching applies.
    pub fn cors_origin_allowed(&self, origin: &str) -> bool {
        let origin = origin.trim();
        if origin.is_empty() {
            return false;
        }
        let configured = self.current_cors_allowed_origins();
        let mut allowed: HashSet<String> = HashSet::new();
        let mut has_configured = false;
        for entry in configured {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                continue;
            }
            has_configured = true;
            if trimmed == "*" {
                continue;
            }
            allowed.insert(trimmed.to_string());
        }
        if !has_configured {
            return true;
        }
        allowed.contains(origin)
    }

    pub fn current_cors_allowed_origins(&self) -> Vec<String> {
        let snap = self.services.system_config.snapshot();
        if !snap.cors_allowed_origins.is_empty() {
            snap.cors_allowed_origins
        } else {
            self.config.cors_allowed_origins.clone()
        }
    }

    pub fn session_cookie_cross_site(&self) -> bool {
        self.services
            .system_config
            .snapshot()
            .session_cookie_cross_site
    }

    pub fn check_data_ready(&self) -> Result<(), String> {
        match &self.data_ready {
            Some(check) => check(),
            None => Ok(()),
        }
    }

    pub fn default_admin_user_id(&self, provided: Option<&str>) -> String {
        provided
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("admin")
            .to_string()
    }
}
