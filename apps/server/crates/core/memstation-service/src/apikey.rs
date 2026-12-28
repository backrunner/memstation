//! API key issuance, SHA-256 authentication, revocation, and dynamic capability intersection.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use memstation_config::hash_api_key;
use memstation_domain::{AccessContext, Audience, Credential, DomainError, DomainResult};
use memstation_store::{APIKeyRecord, APIKeyRepository};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::identity::{
    IdentityService, effective_capabilities, validate_capabilities, validate_name,
};

/// Options for issuing a new API credential scoped to an agent and workspace.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateApiKeyOptions {
    pub workspace_id: String,
    pub agent_id: String,
    pub name: String,
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
}

/// Public credential metadata paired with its live effective capability snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialAccess {
    pub credential: Credential,
    pub effective_capabilities: Vec<String>,
}

/// A private audience must match exactly one partition of the authenticated agent.
/// The request contains a set of recipients, not an invitation to choose a first match.
fn partition_for_audience(
    agent: &str,
    audience: &Audience,
    partitions: &[memstation_domain::Partition],
) -> DomainResult<String> {
    let ids: HashSet<_> = audience.actor_ids.iter().collect();
    if !matches!(audience.kind.as_str(), "direct" | "private")
        || ids.is_empty()
        || ids.len() > 64
        || ids.len() != audience.actor_ids.len()
        || ids
            .iter()
            .any(|id| id.is_empty() || id.trim() != id.as_str())
    {
        return Err(DomainError::AccessDenied);
    }
    let mut found = partitions.iter().filter(|p| {
        p.agent_id == agent
            && !p.id.is_empty()
            && p.audience_actor_ids.len() == ids.len()
            && p.audience_actor_ids.iter().collect::<HashSet<_>>() == ids
    });
    let chosen = found.next().ok_or(DomainError::AccessDenied)?;
    if found.next().is_some() {
        return Err(DomainError::AccessDenied);
    }
    Ok(chosen.id.clone())
}

/// Manages MemStation API credentials and resolves live [`AccessContext`] principals.
pub struct ApiKeyService {
    repo: Arc<dyn APIKeyRepository>,
    identities: Arc<IdentityService>,
}

impl ApiKeyService {
    pub fn new(repo: Arc<dyn APIKeyRepository>, identities: Arc<IdentityService>) -> Self {
        Self { repo, identities }
    }

    pub fn identities(&self) -> &Arc<IdentityService> {
        &self.identities
    }

    /// Issues a new API key with immutable capability ceiling bounded by the agent's current
    /// grant and workspace policy. Returns `(credential_metadata, plaintext_secret_once)`.
    pub async fn create(
        &self,
        user_id: &str,
        input: CreateApiKeyOptions,
    ) -> DomainResult<(Credential, String)> {
        let name = input.name.trim();
        let workspace_id = input.workspace_id.trim();
        let agent_id = input.agent_id.trim();

        if user_id.trim().is_empty()
            || workspace_id.is_empty()
            || agent_id.is_empty()
            || !validate_name(name)
        {
            return Err(DomainError::Validation("invalid api key input".into()));
        }
        if let Some(exp) = input.expires_at
            && exp <= Utc::now()
        {
            return Err(DomainError::Validation(
                "api key expires_at must be in the future".into(),
            ));
        }

        let workspace = self.identities.get_workspace(user_id, workspace_id).await?;
        if workspace.status != "active" {
            return Err(DomainError::AccessDenied);
        }
        let agent_detail = self.identities.get_agent(user_id, agent_id).await?;
        if agent_detail.agent.status != "active" {
            return Err(DomainError::AccessDenied);
        }
        let grant = self
            .identities
            .get_grant(user_id, &workspace.id, agent_id)
            .await?;

        let requested_caps = match input.capabilities {
            Some(caps) => {
                validate_capabilities(&caps)?;
                caps
            }
            None => grant.capabilities.clone(),
        };

        let effective = effective_capabilities(
            &requested_caps,
            &grant.capabilities,
            &workspace.capabilities,
        );
        if effective.len() != requested_caps.len() {
            return Err(DomainError::AccessDenied);
        }

        let raw_secret = format!("ms-{}", Uuid::new_v4());
        let (prefix, hash) = hash_api_key(&raw_secret)?;
        let now = Utc::now();
        let record = APIKeyRecord {
            id: Uuid::new_v4().to_string(),
            user_id: user_id.to_string(),
            agent_id: agent_id.to_string(),
            default_workspace_id: workspace.id.clone(),
            name: name.to_string(),
            prefix,
            hash,
            scopes: effective.clone(),
            capability_ceiling: effective.clone(),
            expires_at: input.expires_at,
            last_used_at: None,
            revoked_at: None,
            deleted_at: None,
            created_at: now,
            updated_at: now,
        };
        let saved = self.repo.create_api_key(record).await?;
        Ok((record_to_credential(&saved), raw_secret))
    }

    /// Authenticates a raw bearer API key and resolves live effective capabilities.
    pub async fn authenticate_raw(&self, raw_key: &str) -> DomainResult<AccessContext> {
        let (prefix, hash) = hash_api_key(raw_key)
            .map_err(|_| DomainError::Unauthorized("invalid api key".into()))?;
        self.authenticate_hash(&prefix, &hash).await
    }

    /// Authenticates by `(prefix, sha256_hash)` and resolves the current [`AccessContext`].
    pub async fn authenticate_hash(&self, prefix: &str, hash: &str) -> DomainResult<AccessContext> {
        let record = self
            .repo
            .find_api_key_by_hash(prefix, hash)
            .await?
            .ok_or_else(|| DomainError::Unauthorized("invalid or revoked api key".into()))?;

        let now = Utc::now();
        if record.revoked_at.is_some() || record.deleted_at.is_some() {
            return Err(DomainError::Unauthorized("api key has been revoked".into()));
        }
        if let Some(exp) = record.expires_at
            && exp <= now
        {
            return Err(DomainError::Unauthorized("api key has expired".into()));
        }

        let workspace = self
            .identities
            .get_workspace(&record.user_id, &record.default_workspace_id)
            .await
            .map_err(|_| DomainError::AccessDenied)?;
        if workspace.status != "active" {
            return Err(DomainError::AccessDenied);
        }

        let agent_detail = self
            .identities
            .get_agent(&record.user_id, &record.agent_id)
            .await
            .map_err(|_| DomainError::AccessDenied)?;
        if agent_detail.agent.status != "active" {
            return Err(DomainError::AccessDenied);
        }

        let grant = self
            .identities
            .get_grant(&record.user_id, &workspace.id, &record.agent_id)
            .await
            .map_err(|_| DomainError::AccessDenied)?;

        let ceiling = if !record.capability_ceiling.is_empty() {
            &record.capability_ceiling
        } else {
            &record.scopes
        };
        let caps = effective_capabilities(ceiling, &grant.capabilities, &workspace.capabilities);

        let _ = self.repo.touch_api_key(&record.id, now).await;

        Ok(AccessContext {
            user_id: record.user_id,
            workspace_id: workspace.id,
            partition_id: String::new(),
            agent_id: agent_detail.agent.id,
            actor_id: agent_detail.agent.actor_id,
            credential_id: record.id,
            capabilities: caps,
            is_admin: false,
        })
    }

    /// Re-evaluates live access for an authenticated principal targeting another workspace
    /// and/or partition audience.
    pub async fn resolve_access(
        &self,
        principal: &AccessContext,
        target_workspace_id: &str,
        audience: Option<&Audience>,
    ) -> DomainResult<AccessContext> {
        if principal.is_admin {
            let mut next = principal.clone();
            if !target_workspace_id.trim().is_empty() {
                next.workspace_id = target_workspace_id.trim().to_string();
            }
            return Ok(next);
        }

        let ws_id = if target_workspace_id.trim().is_empty() {
            principal.effective_workspace()
        } else {
            target_workspace_id.trim().to_string()
        };
        let workspace = self
            .identities
            .get_workspace(&principal.user_id, &ws_id)
            .await
            .map_err(|_| DomainError::AccessDenied)?;
        if workspace.status != "active" {
            return Err(DomainError::AccessDenied);
        }

        let grant = self
            .identities
            .get_grant(&principal.user_id, &workspace.id, &principal.agent_id)
            .await
            .map_err(|_| DomainError::AccessDenied)?;

        let ceiling = if let Some(key) = self
            .repo
            .get_api_key_by_id(&principal.credential_id)
            .await?
        {
            if key.revoked_at.is_some() || key.deleted_at.is_some() {
                return Err(DomainError::AccessDenied);
            }
            if !key.capability_ceiling.is_empty() {
                key.capability_ceiling
            } else {
                key.scopes
            }
        } else {
            principal.capabilities.clone()
        };

        let caps = effective_capabilities(&ceiling, &grant.capabilities, &workspace.capabilities);

        let partition_id = match audience {
            None if ws_id == principal.effective_workspace() => principal.partition_id.clone(),
            None => String::new(),
            Some(aud) if aud.kind == "workspace" && aud.actor_ids.is_empty() => String::new(),
            Some(aud) => {
                let partitions = self
                    .identities
                    .list_partitions(&principal.user_id, &workspace.id)
                    .await?;
                partition_for_audience(&principal.agent_id, aud, &partitions)?
            }
        };

        Ok(AccessContext {
            user_id: principal.user_id.clone(),
            workspace_id: workspace.id,
            partition_id,
            agent_id: principal.agent_id.clone(),
            actor_id: principal.actor_id.clone(),
            credential_id: principal.credential_id.clone(),
            capabilities: caps,
            is_admin: false,
        })
    }

    pub async fn list_for_user(&self, user_id: &str) -> DomainResult<Vec<Credential>> {
        let records = self.repo.list_api_keys(user_id).await?;
        Ok(records.iter().map(record_to_credential).collect())
    }

    pub async fn list_for_agent(
        &self,
        user_id: &str,
        agent_id: &str,
    ) -> DomainResult<Vec<CredentialAccess>> {
        let detail = self.identities.get_agent(user_id, agent_id).await?;
        let records = self.repo.list_api_keys(user_id).await?;
        let now = Utc::now();
        let mut out = Vec::new();
        for rec in records.into_iter().filter(|r| r.agent_id == agent_id) {
            let mut caps = Vec::new();
            let active = rec.revoked_at.is_none()
                && rec.deleted_at.is_none()
                && rec.expires_at.map(|e| e > now).unwrap_or(true);
            if active
                && detail.agent.status == "active"
                && let Ok(ws) = self
                    .identities
                    .get_workspace(user_id, &rec.default_workspace_id)
                    .await
                && ws.status == "active"
                && let Ok(grant) = self.identities.get_grant(user_id, &ws.id, agent_id).await
            {
                let ceiling = if !rec.capability_ceiling.is_empty() {
                    &rec.capability_ceiling
                } else {
                    &rec.scopes
                };
                caps = effective_capabilities(ceiling, &grant.capabilities, &ws.capabilities);
            }
            out.push(CredentialAccess {
                credential: record_to_credential(&rec),
                effective_capabilities: caps,
            });
        }
        Ok(out)
    }

    pub async fn revoke(&self, user_id: &str, id: &str) -> DomainResult<()> {
        if user_id.trim().is_empty() || id.trim().is_empty() {
            return Err(DomainError::Validation(
                "user_id and id are required".into(),
            ));
        }
        self.repo.revoke_api_key(user_id, id, Utc::now()).await
    }

    pub async fn delete(&self, user_id: &str, id: &str) -> DomainResult<()> {
        if user_id.trim().is_empty() || id.trim().is_empty() {
            return Err(DomainError::Validation(
                "user_id and id are required".into(),
            ));
        }
        self.repo.delete_api_key(user_id, id, Utc::now()).await
    }
}

fn record_to_credential(rec: &APIKeyRecord) -> Credential {
    let status = if rec.deleted_at.is_some() {
        "deleted"
    } else if rec.revoked_at.is_some() {
        "revoked"
    } else if rec.expires_at.is_some_and(|e| e <= Utc::now()) {
        "expired"
    } else {
        "active"
    };
    Credential {
        id: rec.id.clone(),
        user_id: rec.user_id.clone(),
        agent_id: rec.agent_id.clone(),
        default_workspace_id: rec.default_workspace_id.clone(),
        name: rec.name.clone(),
        prefix: rec.prefix.clone(),
        capabilities: if !rec.capability_ceiling.is_empty() {
            rec.capability_ceiling.clone()
        } else {
            rec.scopes.clone()
        },
        status: status.to_string(),
        created_at: rec.created_at,
        last_used_at: rec.last_used_at,
    }
}
#[cfg(test)]
mod audience_tests {
    use super::*;
    use memstation_domain::Partition;

    #[test]
    fn private_output_needs_one_agent_and_exact_recipient_set() {
        let shared = Partition {
            id: "ok".into(),
            agent_id: "agent".into(),
            audience_actor_ids: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        let mut parts = vec![
            Partition {
                id: "other".into(),
                agent_id: "foreign".into(),
                ..shared.clone()
            },
            shared.clone(),
        ];
        for kind in ["direct", "private"] {
            let mut audience = Audience {
                kind: kind.into(),
                actor_ids: vec!["b".into(), "a".into()],
            };
            assert_eq!(
                partition_for_audience("agent", &audience, &parts).unwrap(),
                "ok"
            );
            assert!(partition_for_audience("missing", &audience, &parts).is_err());
            for recipients in [vec![], vec!["a"], vec!["a", "a"], vec!["a", "c"]] {
                audience.actor_ids = recipients.into_iter().map(str::to_string).collect();
                assert!(partition_for_audience("agent", &audience, &parts).is_err());
            }
        }
        parts.push(Partition {
            id: "ambiguous".into(),
            ..shared
        });
        let audience = Audience {
            kind: "direct".into(),
            actor_ids: vec!["a".into(), "b".into()],
        };
        assert!(partition_for_audience("agent", &audience, &parts).is_err());
    }
}
