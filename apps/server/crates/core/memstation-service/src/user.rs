//! User account management service.

use std::sync::Arc;

use chrono::Utc;
use memstation_domain::{DomainError, DomainResult, UserRecord};
use memstation_store::UserRepository;
use uuid::Uuid;

/// Manages user accounts backed by [`UserRepository`].
pub struct UserService {
    repo: Arc<dyn UserRepository>,
}

impl UserService {
    pub fn new(repo: Arc<dyn UserRepository>) -> Self {
        Self { repo }
    }

    pub async fn ensure_default_admin(&self, name: &str) -> DomainResult<UserRecord> {
        let now = Utc::now();
        let display = if name.trim().is_empty() {
            "Admin"
        } else {
            name.trim()
        };
        self.repo
            .upsert_user(
                UserRecord {
                    id: "admin".into(),
                    name: display.to_string(),
                    email: String::new(),
                    created_at: now,
                    updated_at: now,
                },
                true,
            )
            .await
    }

    pub async fn create(
        &self,
        name: &str,
        email: &str,
        is_admin: bool,
    ) -> DomainResult<UserRecord> {
        let name = name.trim();
        if name.is_empty() {
            return Err(DomainError::Validation("user name is required".into()));
        }
        let now = Utc::now();
        self.repo
            .upsert_user(
                UserRecord {
                    id: Uuid::new_v4().to_string(),
                    name: name.to_string(),
                    email: email.trim().to_string(),
                    created_at: now,
                    updated_at: now,
                },
                is_admin,
            )
            .await
    }

    pub async fn get(&self, user_id: &str) -> DomainResult<UserRecord> {
        self.repo
            .get_user(user_id)
            .await?
            .ok_or_else(|| DomainError::NotFound(format!("user not found: {user_id}")))
    }

    pub async fn list(&self, limit: usize) -> DomainResult<Vec<UserRecord>> {
        let limit = if limit == 0 { 100 } else { limit.min(500) };
        self.repo.list_users(limit).await
    }

    pub async fn delete(&self, user_id: &str) -> DomainResult<()> {
        self.repo.delete_user(user_id).await
    }
}
