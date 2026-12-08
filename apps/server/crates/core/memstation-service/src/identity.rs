//! Identity, workspace, agent, workspace grant, partition, actor, and integration management service.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::Utc;
use memstation_domain::{
    Agent, AgentDetail, CAPABILITY_FILES_READ, CAPABILITY_GATEWAY, CAPABILITY_MEMORY_READ,
    DomainError, DomainResult, Integration, Partition, Workspace, WorkspaceActor, WorkspaceGrant,
    WorkspacePage, WorkspaceQuery, all_capabilities, personal_workspace_id,
};
use memstation_store::{ActorRecord, IdentityRepository};
use uuid::Uuid;

/// Validates an identity display name (non-empty, <= 120 chars).
pub fn validate_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty() && trimmed.chars().count() <= 120
}

/// Validates that every requested capability is recognized and deduplicated.
pub fn validate_capabilities(caps: &[String]) -> DomainResult<()> {
    let allowed = all_capabilities();
    if caps.len() > allowed.len() {
        return Err(DomainError::Validation("too many capabilities".into()));
    }
    let mut seen = HashSet::with_capacity(caps.len());
    for cap in caps {
        if !allowed.iter().any(|a| a == cap) || !seen.insert(cap.as_str()) {
            return Err(DomainError::Validation(format!(
                "invalid or duplicate capability: {cap}"
            )));
        }
    }
    Ok(())
}

/// Computes the ordered intersection of credential ceiling, agent workspace grant,
/// and workspace policy capabilities.
pub fn effective_capabilities(
    credential_caps: &[String],
    grant_caps: &[String],
    workspace_caps: &[String],
) -> Vec<String> {
    let grant_set: HashSet<&str> = grant_caps.iter().map(String::as_str).collect();
    let ws_set: HashSet<&str> = workspace_caps.iter().map(String::as_str).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for cap in credential_caps {
        if grant_set.contains(cap.as_str())
            && ws_set.contains(cap.as_str())
            && seen.insert(cap.as_str())
        {
            out.push(cap.clone());
        }
    }
    out
}

/// Manages workspaces, agents, grants, partitions, actors, and integrations.
pub struct IdentityService {
    repo: Arc<dyn IdentityRepository>,
}

impl IdentityService {
    pub fn new(repo: Arc<dyn IdentityRepository>) -> Self {
        Self { repo }
    }

    pub async fn ensure_personal_workspace(
        &self,
        user_id: &str,
        user_name: &str,
    ) -> DomainResult<Workspace> {
        if user_id.trim().is_empty() {
            return Err(DomainError::Validation("user_id is required".into()));
        }
        self.repo
            .ensure_personal_workspace(user_id, user_name)
            .await
    }

    pub async fn create_workspace(&self, mut workspace: Workspace) -> DomainResult<Workspace> {
        workspace.name = workspace.name.trim().to_string();
        if workspace.user_id.trim().is_empty() || !validate_name(&workspace.name) {
            return Err(DomainError::Validation("invalid workspace input".into()));
        }
        if workspace.capabilities.is_empty() {
            workspace.capabilities = all_capabilities();
        }
        validate_capabilities(&workspace.capabilities)?;
        if workspace.kind.trim().is_empty() {
            workspace.kind = "project".into();
        }
        if workspace.status.trim().is_empty() {
            workspace.status = "active".into();
        }
        self.repo.create_workspace(workspace).await
    }

    pub async fn get_workspace(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Workspace> {
        self.repo
            .get_workspace(user_id, workspace_id)
            .await?
            .ok_or(DomainError::AccessNotFound)
    }

    pub async fn list_workspaces(&self, mut query: WorkspaceQuery) -> DomainResult<WorkspacePage> {
        if query.user_id.trim().is_empty() {
            return Err(DomainError::Validation("user_id is required".into()));
        }
        if query.limit <= 0 {
            query.limit = 50;
        }
        query.limit = query.limit.min(100);
        self.repo.list_workspaces(query).await
    }

    pub async fn update_workspace(
        &self,
        mut workspace: Workspace,
        expected_policy_version: i64,
    ) -> DomainResult<Workspace> {
        workspace.name = workspace.name.trim().to_string();
        if workspace.user_id.trim().is_empty()
            || workspace.id.trim().is_empty()
            || !validate_name(&workspace.name)
            || expected_policy_version < 1
        {
            return Err(DomainError::Validation("invalid workspace update".into()));
        }
        validate_capabilities(&workspace.capabilities)?;
        self.repo
            .update_workspace(workspace, expected_policy_version)
            .await
    }

    pub async fn create_agent(
        &self,
        user_id: &str,
        name: &str,
        workspace_id: Option<&str>,
        capabilities: Option<Vec<String>>,
    ) -> DomainResult<AgentDetail> {
        let name = name.trim();
        if user_id.trim().is_empty() || !validate_name(name) {
            return Err(DomainError::Validation("invalid agent input".into()));
        }
        let caps = capabilities.unwrap_or_else(|| {
            vec![
                CAPABILITY_GATEWAY.into(),
                CAPABILITY_MEMORY_READ.into(),
                CAPABILITY_FILES_READ.into(),
            ]
        });
        validate_capabilities(&caps)?;

        let ws = match workspace_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(ws_id) => self.get_workspace(user_id, ws_id).await?,
            None => self.ensure_personal_workspace(user_id, user_id).await?,
        };
        if ws.status != "active" {
            return Err(DomainError::AccessDenied);
        }

        let now = Utc::now();
        let agent = Agent {
            id: Uuid::new_v4().to_string(),
            user_id: user_id.to_string(),
            actor_id: Uuid::new_v4().to_string(),
            name: name.to_string(),
            status: "active".into(),
            default_workspace_id: ws.id,
            revision: 1,
            created_at: now,
            updated_at: now,
        };
        self.repo.create_agent(agent, caps).await
    }

    pub async fn get_agent(&self, user_id: &str, agent_id: &str) -> DomainResult<AgentDetail> {
        self.repo
            .get_agent(user_id, agent_id)
            .await?
            .ok_or(DomainError::AccessNotFound)
    }

    pub async fn list_agents(
        &self,
        user_id: &str,
        workspace_id: Option<&str>,
    ) -> DomainResult<Vec<AgentDetail>> {
        if user_id.trim().is_empty() {
            return Err(DomainError::Validation("user_id is required".into()));
        }
        let _ = self
            .repo
            .ensure_personal_workspace(user_id, user_id)
            .await?;
        self.repo.list_agents(user_id, workspace_id).await
    }

    pub async fn get_grant(
        &self,
        user_id: &str,
        workspace_id: &str,
        agent_id: &str,
    ) -> DomainResult<WorkspaceGrant> {
        let ws = if workspace_id.trim().is_empty() {
            personal_workspace_id(user_id)
        } else {
            workspace_id.to_string()
        };
        self.repo
            .get_workspace_grant(user_id, &ws, agent_id)
            .await?
            .ok_or(DomainError::AccessNotFound)
    }

    pub async fn set_grant(&self, grant: WorkspaceGrant) -> DomainResult<WorkspaceGrant> {
        if grant.user_id.trim().is_empty()
            || grant.workspace_id.trim().is_empty()
            || grant.agent_id.trim().is_empty()
            || grant.revision < 0
        {
            return Err(DomainError::Validation("invalid workspace grant".into()));
        }
        validate_capabilities(&grant.capabilities)?;
        self.repo.upsert_workspace_grant(grant).await
    }

    pub async fn create_integration(
        &self,
        mut integration: Integration,
    ) -> DomainResult<Integration> {
        integration.name = integration.name.trim().to_string();
        if integration.user_id.trim().is_empty()
            || integration.workspace_id.trim().is_empty()
            || !validate_name(&integration.name)
            || integration.external_space_id.trim().is_empty()
        {
            return Err(DomainError::Validation("invalid integration input".into()));
        }
        self.repo.create_integration(integration).await
    }

    pub async fn list_integrations(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<Integration>> {
        self.repo.list_integrations(user_id, workspace_id).await
    }

    pub async fn create_partition(&self, partition: Partition) -> DomainResult<Partition> {
        if partition.user_id.trim().is_empty()
            || partition.workspace_id.trim().is_empty()
            || partition.agent_id.trim().is_empty()
        {
            return Err(DomainError::Validation("invalid partition input".into()));
        }
        self.repo.create_partition(partition).await
    }

    pub async fn get_partition(
        &self,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
    ) -> DomainResult<Partition> {
        self.repo
            .get_partition(user_id, workspace_id, partition_id)
            .await?
            .ok_or(DomainError::AccessNotFound)
    }

    pub async fn list_partitions(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<Partition>> {
        self.repo.list_partitions(user_id, workspace_id).await
    }

    pub async fn update_partition_audience(
        &self,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
        expected_revision: i64,
        audience_actor_ids: Vec<String>,
    ) -> DomainResult<Partition> {
        if expected_revision < 1 {
            return Err(DomainError::Validation(
                "expected_revision must be >= 1".into(),
            ));
        }
        self.repo
            .update_partition_audience(
                user_id,
                workspace_id,
                partition_id,
                expected_revision,
                audience_actor_ids,
            )
            .await
    }

    pub async fn upsert_actor(&self, actor: ActorRecord) -> DomainResult<ActorRecord> {
        if actor.user_id.trim().is_empty() || actor.display_name.trim().is_empty() {
            return Err(DomainError::Validation("invalid actor input".into()));
        }
        self.repo.upsert_actor(actor).await
    }

    pub async fn list_workspace_actors(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<WorkspaceActor>> {
        self.repo.list_workspace_actors(user_id, workspace_id).await
    }
}
