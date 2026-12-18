use async_trait::async_trait;
use memstation_domain::{
    Agent, AgentDetail, DomainError, DomainResult, Integration, Partition, Workspace,
    WorkspaceActor, WorkspaceGrant, WorkspacePage, WorkspaceQuery, access_id,
    personal_capabilities, personal_workspace_id,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::models::ActorRecord;
use crate::postgres::{PostgresStore, decode_json, get_col, map_sqlx_err};
use crate::traits::IdentityRepository;

fn decode_workspace(row: &sqlx::postgres::PgRow) -> DomainResult<Workspace> {
    let caps: Value = get_col(row, "capabilities")?;
    Ok(Workspace {
        id: get_col(row, "id")?,
        user_id: get_col(row, "user_id")?,
        name: get_col(row, "name")?,
        kind: get_col(row, "kind")?,
        status: get_col(row, "status")?,
        policy_version: get_col(row, "policy_version")?,
        capabilities: decode_json(caps),
        created_at: get_col(row, "created_at")?,
        updated_at: get_col(row, "updated_at")?,
    })
}

#[async_trait]
impl IdentityRepository for PostgresStore {
    async fn ensure_personal_workspace(
        &self,
        user_id: &str,
        user_name: &str,
    ) -> DomainResult<Workspace> {
        let ws_id = personal_workspace_id(user_id);
        let name = if user_name.trim().is_empty() {
            "Personal".to_string()
        } else {
            format!("{user_name} Personal")
        };
        let caps = serde_json::to_value(personal_capabilities()).unwrap_or_else(|_| json!([]));

        let row = sqlx::query(
            r#"
            INSERT INTO workspaces (id, user_id, name, kind, status, policy_version, capabilities, created_at, updated_at)
            VALUES ($1, $2, $3, 'personal', 'active', 1, $4, NOW(), NOW())
            ON CONFLICT (id) DO UPDATE SET updated_at = workspaces.updated_at
            RETURNING id, user_id, name, kind, status, policy_version, capabilities, created_at, updated_at
            "#,
        )
        .bind(&ws_id)
        .bind(user_id)
        .bind(&name)
        .bind(&caps)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("ensure_personal_workspace", e))?;

        decode_workspace(&row)
    }

    async fn create_workspace(&self, mut workspace: Workspace) -> DomainResult<Workspace> {
        if workspace.id.is_empty() {
            workspace.id = Uuid::new_v4().to_string();
        }
        if workspace.kind.is_empty() {
            workspace.kind = "project".into();
        }
        if workspace.status.is_empty() {
            workspace.status = "active".into();
        }
        let caps = serde_json::to_value(&workspace.capabilities).unwrap_or_else(|_| json!([]));

        let row = sqlx::query(
            r#"
            INSERT INTO workspaces (id, user_id, name, kind, status, policy_version, capabilities, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, GREATEST($6, 1), $7, NOW(), NOW())
            RETURNING id, user_id, name, kind, status, policy_version, capabilities, created_at, updated_at
            "#,
        )
        .bind(&workspace.id)
        .bind(&workspace.user_id)
        .bind(&workspace.name)
        .bind(&workspace.kind)
        .bind(&workspace.status)
        .bind(workspace.policy_version)
        .bind(&caps)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("create_workspace", e))?;

        decode_workspace(&row)
    }

    async fn get_workspace(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Option<Workspace>> {
        let row = sqlx::query(
            r#"
            SELECT id, user_id, name, kind, status, policy_version, capabilities, created_at, updated_at
            FROM workspaces
            WHERE user_id = $1 AND id = $2
            "#,
        )
        .bind(user_id)
        .bind(workspace_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_workspace", e))?;

        row.as_ref().map(decode_workspace).transpose()
    }

    async fn list_workspaces(&self, query: WorkspaceQuery) -> DomainResult<WorkspacePage> {
        let limit = if query.limit <= 0 { 50 } else { query.limit };
        let pattern = format!("%{}%", query.query.trim().to_lowercase());
        let rows = sqlx::query(
            r#"
            SELECT id, user_id, name, kind, status, policy_version, capabilities, created_at, updated_at
            FROM workspaces
            WHERE user_id = $1
              AND ($2 = '' OR id > $2)
              AND ($3 = '%%' OR LOWER(name) LIKE $3)
            ORDER BY id ASC
            LIMIT $4
            "#,
        )
        .bind(&query.user_id)
        .bind(&query.after)
        .bind(&pattern)
        .bind(limit + 1)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_workspaces", e))?;

        let mut items: Vec<Workspace> = rows
            .iter()
            .map(decode_workspace)
            .collect::<DomainResult<_>>()?;
        let next_cursor = if items.len() > limit as usize {
            items.truncate(limit as usize);
            items.last().map(|w| w.id.clone()).unwrap_or_default()
        } else {
            String::new()
        };
        Ok(WorkspacePage {
            items,
            next_cursor,
            workspace_mode: "multi".into(),
        })
    }

    async fn update_workspace(
        &self,
        workspace: Workspace,
        expected_policy_version: i64,
    ) -> DomainResult<Workspace> {
        let caps = serde_json::to_value(&workspace.capabilities).unwrap_or_else(|_| json!([]));
        let row = sqlx::query(
            r#"
            UPDATE workspaces
            SET name = $3, status = $4, capabilities = $5,
                policy_version = policy_version + 1, updated_at = NOW()
            WHERE user_id = $1 AND id = $2
              AND ($6 <= 0 OR policy_version = $6)
            RETURNING id, user_id, name, kind, status, policy_version, capabilities, created_at, updated_at
            "#,
        )
        .bind(&workspace.user_id)
        .bind(&workspace.id)
        .bind(&workspace.name)
        .bind(&workspace.status)
        .bind(&caps)
        .bind(expected_policy_version)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("update_workspace", e))?
        .ok_or(DomainError::AccessConflict)?;

        decode_workspace(&row)
    }

    async fn upsert_actor(&self, mut actor: ActorRecord) -> DomainResult<ActorRecord> {
        if actor.id.is_empty() {
            actor.id = Uuid::new_v4().to_string();
        }
        if actor.status.is_empty() {
            actor.status = "active".into();
        }
        let row = sqlx::query(
            r#"
            INSERT INTO actors (id, user_id, kind, display_name, status, revision, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, GREATEST($6, 1), NOW(), NOW())
            ON CONFLICT (id) DO UPDATE SET
                display_name = EXCLUDED.display_name,
                status = EXCLUDED.status,
                revision = actors.revision + 1,
                updated_at = NOW()
            RETURNING revision, created_at, updated_at
            "#,
        )
        .bind(&actor.id)
        .bind(&actor.user_id)
        .bind(&actor.kind)
        .bind(&actor.display_name)
        .bind(&actor.status)
        .bind(actor.revision)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("upsert_actor", e))?;

        actor.revision = get_col(&row, "revision")?;
        actor.created_at = get_col(&row, "created_at")?;
        actor.updated_at = get_col(&row, "updated_at")?;
        Ok(actor)
    }

    async fn list_workspace_actors(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<WorkspaceActor>> {
        let rows = sqlx::query(
            r#"
            SELECT a.id AS actor_id, COALESCE(wm.display_name, a.display_name) AS display_name,
                   a.kind, COALESCE(wm.revision, a.revision) AS revision
            FROM actors a
            LEFT JOIN workspace_members wm
              ON wm.user_id = a.user_id AND wm.workspace_id = $2 AND wm.actor_id = a.id
            WHERE a.user_id = $1 AND a.status = 'active'
              AND (wm.status = 'active' OR NOT EXISTS (
                SELECT 1 FROM actor_identities ai WHERE ai.user_id = a.user_id AND ai.actor_id = a.id
              ))
            ORDER BY a.id ASC
            "#,
        )
        .bind(user_id)
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_workspace_actors", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(WorkspaceActor {
                actor_id: get_col(&r, "actor_id")?,
                display_name: get_col(&r, "display_name")?,
                kind: get_col(&r, "kind")?,
                revision: get_col(&r, "revision")?,
            });
        }
        Ok(out)
    }

    async fn create_agent(
        &self,
        mut agent: Agent,
        capabilities: Vec<String>,
    ) -> DomainResult<AgentDetail> {
        if agent.id.is_empty() {
            agent.id = Uuid::new_v4().to_string();
        }
        if agent.actor_id.is_empty() {
            agent.actor_id = access_id("actor", &format!("{}:{}", agent.user_id, agent.id));
        }
        if agent.default_workspace_id.is_empty() {
            agent.default_workspace_id = personal_workspace_id(&agent.user_id);
        }
        if agent.status.is_empty() {
            agent.status = "active".into();
        }
        let caps = serde_json::to_value(&capabilities).unwrap_or_else(|_| json!([]));

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("create_agent begin", e))?;

        let ws_row = sqlx::query(
            r#"
            SELECT id, user_id, name, kind, status, policy_version, capabilities, created_at, updated_at
            FROM workspaces WHERE user_id = $1 AND id = $2
            "#,
        )
        .bind(&agent.user_id)
        .bind(&agent.default_workspace_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("create_agent workspace", e))?
        .ok_or(DomainError::AccessNotFound)?;
        let workspace = decode_workspace(&ws_row)?;

        sqlx::query(
            r#"
            INSERT INTO actors (id, user_id, kind, display_name, status, revision, created_at, updated_at)
            VALUES ($1, $2, 'agent', $3, 'active', 1, NOW(), NOW())
            ON CONFLICT (id) DO NOTHING
            "#,
        )
        .bind(&agent.actor_id)
        .bind(&agent.user_id)
        .bind(&agent.name)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("create_agent insert actor", e))?;

        let agent_row = sqlx::query(
            r#"
            INSERT INTO agents (id, user_id, actor_id, name, status, default_workspace_id, revision, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, $6, 1, NOW(), NOW())
            RETURNING revision, created_at, updated_at
            "#,
        )
        .bind(&agent.id)
        .bind(&agent.user_id)
        .bind(&agent.actor_id)
        .bind(&agent.name)
        .bind(&agent.status)
        .bind(&agent.default_workspace_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("create_agent insert agent", e))?;

        agent.revision = get_col(&agent_row, "revision")?;
        agent.created_at = get_col(&agent_row, "created_at")?;
        agent.updated_at = get_col(&agent_row, "updated_at")?;

        sqlx::query(
            r#"
            INSERT INTO workspace_grants (id, user_id, workspace_id, agent_id, capabilities, revision, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, 1, NOW(), NOW())
            "#,
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&agent.user_id)
        .bind(&agent.default_workspace_id)
        .bind(&agent.id)
        .bind(&caps)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("create_agent insert grant", e))?;

        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("create_agent commit", e))?;

        let effective: Vec<String> = capabilities
            .iter()
            .filter(|c| workspace.capabilities.is_empty() || workspace.capabilities.contains(c))
            .cloned()
            .collect();

        Ok(AgentDetail {
            grant: WorkspaceGrant {
                user_id: agent.user_id.clone(),
                workspace_id: workspace.id.clone(),
                agent_id: agent.id.clone(),
                capabilities,
                revision: 1,
            },
            agent,
            workspace,
            effective_capabilities: effective,
        })
    }

    async fn get_agent(&self, user_id: &str, agent_id: &str) -> DomainResult<Option<AgentDetail>> {
        let row = sqlx::query(
            r#"
            SELECT a.id, a.user_id, a.actor_id, a.name, a.status, a.default_workspace_id,
                   a.revision, a.created_at, a.updated_at
            FROM agents a
            WHERE a.user_id = $1 AND a.id = $2
            "#,
        )
        .bind(user_id)
        .bind(agent_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_agent", e))?;

        let Some(r) = row else {
            return Ok(None);
        };
        let agent = Agent {
            id: get_col(&r, "id")?,
            user_id: get_col(&r, "user_id")?,
            actor_id: get_col(&r, "actor_id")?,
            name: get_col(&r, "name")?,
            status: get_col(&r, "status")?,
            default_workspace_id: get_col(&r, "default_workspace_id")?,
            revision: get_col(&r, "revision")?,
            created_at: get_col(&r, "created_at")?,
            updated_at: get_col(&r, "updated_at")?,
        };
        let workspace = self
            .get_workspace(user_id, &agent.default_workspace_id)
            .await?
            .unwrap_or_default();
        let grant = self
            .get_workspace_grant(user_id, &agent.default_workspace_id, &agent.id)
            .await?
            .unwrap_or_default();
        let effective = grant
            .capabilities
            .iter()
            .filter(|c| workspace.capabilities.is_empty() || workspace.capabilities.contains(c))
            .cloned()
            .collect();
        Ok(Some(AgentDetail {
            agent,
            grant,
            workspace,
            effective_capabilities: effective,
        }))
    }

    async fn list_agents(
        &self,
        user_id: &str,
        workspace_id: Option<&str>,
    ) -> DomainResult<Vec<AgentDetail>> {
        let rows = if let Some(ws) = workspace_id {
            sqlx::query("SELECT id FROM agents WHERE user_id = $1 AND default_workspace_id = $2 ORDER BY id ASC")
                .bind(user_id)
                .bind(ws)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| map_sqlx_err("list_agents", e))?
        } else {
            sqlx::query("SELECT id FROM agents WHERE user_id = $1 ORDER BY id ASC")
                .bind(user_id)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| map_sqlx_err("list_agents", e))?
        };
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let aid: String = get_col(&r, "id")?;
            if let Some(detail) = self.get_agent(user_id, &aid).await? {
                out.push(detail);
            }
        }
        Ok(out)
    }

    async fn upsert_workspace_grant(
        &self,
        mut grant: WorkspaceGrant,
    ) -> DomainResult<WorkspaceGrant> {
        let caps = serde_json::to_value(&grant.capabilities).unwrap_or_else(|_| json!([]));
        let row = sqlx::query(
            r#"
            INSERT INTO workspace_grants (id, user_id, workspace_id, agent_id, capabilities, revision, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, 1, NOW(), NOW())
            ON CONFLICT (user_id, workspace_id, agent_id) DO UPDATE SET
                capabilities = EXCLUDED.capabilities,
                revision = workspace_grants.revision + 1,
                updated_at = NOW()
            RETURNING revision
            "#,
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&grant.user_id)
        .bind(&grant.workspace_id)
        .bind(&grant.agent_id)
        .bind(&caps)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("upsert_workspace_grant", e))?;

        grant.revision = get_col(&row, "revision")?;
        Ok(grant)
    }

    async fn get_workspace_grant(
        &self,
        user_id: &str,
        workspace_id: &str,
        agent_id: &str,
    ) -> DomainResult<Option<WorkspaceGrant>> {
        let row = sqlx::query(
            r#"
            SELECT user_id, workspace_id, agent_id, capabilities, revision
            FROM workspace_grants
            WHERE user_id = $1 AND workspace_id = $2 AND agent_id = $3
            "#,
        )
        .bind(user_id)
        .bind(workspace_id)
        .bind(agent_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_workspace_grant", e))?;

        match row {
            Some(r) => {
                let caps: Value = get_col(&r, "capabilities")?;
                Ok(Some(WorkspaceGrant {
                    user_id: get_col(&r, "user_id")?,
                    workspace_id: get_col(&r, "workspace_id")?,
                    agent_id: get_col(&r, "agent_id")?,
                    capabilities: decode_json(caps),
                    revision: get_col(&r, "revision")?,
                }))
            }
            None => Ok(None),
        }
    }

    async fn create_integration(&self, mut integration: Integration) -> DomainResult<Integration> {
        if integration.id.is_empty() {
            integration.id = Uuid::new_v4().to_string();
        }
        let namespace_id = crate::ingestion::namespace(&integration.user_id, &integration.id);
        let allowed =
            serde_json::to_value(&integration.allowed_event_types).unwrap_or_else(|_| json!([]));

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_sqlx_err("create_integration begin", e))?;

        sqlx::query(
            r#"
            INSERT INTO integrations (id, user_id, name, kind, identity_namespace_id, status, revision, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, 'active', 1, NOW(), NOW())
            "#,
        )
        .bind(&integration.id)
        .bind(&integration.user_id)
        .bind(&integration.name)
        .bind(&integration.kind)
        .bind(&namespace_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_sqlx_err("create_integration insert", e))?;

        if !integration.workspace_id.is_empty() && !integration.external_space_id.is_empty() {
            sqlx::query(
                r#"
                INSERT INTO workspace_sources (id, user_id, workspace_id, integration_id, external_space_id, revision, created_at, updated_at)
                VALUES ($1, $2, $3, $4, $5, 1, NOW(), NOW())
                "#,
            )
            .bind(Uuid::new_v4().to_string())
            .bind(&integration.user_id)
            .bind(&integration.workspace_id)
            .bind(&integration.id)
            .bind(&integration.external_space_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("create_integration workspace_sources", e))?;
        }

        if !integration.workspace_id.is_empty() && !integration.agent_id.is_empty() {
            sqlx::query(
                r#"
                INSERT INTO integration_agent_grants (id, user_id, workspace_id, integration_id, agent_id, allowed_event_types, revision, created_at, updated_at)
                VALUES ($1, $2, $3, $4, $5, $6, 1, NOW(), NOW())
                "#,
            )
            .bind(Uuid::new_v4().to_string())
            .bind(&integration.user_id)
            .bind(&integration.workspace_id)
            .bind(&integration.id)
            .bind(&integration.agent_id)
            .bind(&allowed)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_sqlx_err("create_integration grant", e))?;
        }

        tx.commit()
            .await
            .map_err(|e| map_sqlx_err("create_integration commit", e))?;
        integration.revision = 1;
        Ok(integration)
    }

    async fn list_integrations(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<Integration>> {
        let rows = sqlx::query(
            r#"
            SELECT i.id, i.user_id, COALESCE(ws.workspace_id, '') AS workspace_id,
                   i.name, i.kind, COALESCE(ws.external_space_id, '') AS external_space_id,
                   COALESCE(g.agent_id, '') AS agent_id,
                   COALESCE(g.allowed_event_types, '[]'::jsonb) AS allowed_event_types,
                   i.revision
            FROM integrations i
            LEFT JOIN workspace_sources ws
              ON ws.user_id = i.user_id AND ws.integration_id = i.id AND ws.workspace_id = $2
            LEFT JOIN integration_agent_grants g
              ON g.user_id = i.user_id AND g.integration_id = i.id AND g.workspace_id = $2
            WHERE i.user_id = $1 AND ($2 = '' OR ws.workspace_id = $2)
            ORDER BY i.id ASC
            "#,
        )
        .bind(user_id)
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_integrations", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let allowed: Value = get_col(&r, "allowed_event_types")?;
            out.push(Integration {
                id: get_col(&r, "id")?,
                user_id: get_col(&r, "user_id")?,
                workspace_id: get_col(&r, "workspace_id")?,
                name: get_col(&r, "name")?,
                kind: get_col(&r, "kind")?,
                external_space_id: get_col(&r, "external_space_id")?,
                agent_id: get_col(&r, "agent_id")?,
                allowed_event_types: decode_json(allowed),
                revision: get_col(&r, "revision")?,
            });
        }
        Ok(out)
    }

    async fn create_partition(&self, mut partition: Partition) -> DomainResult<Partition> {
        if partition.audience_actor_ids.len() > 64 {
            return Err(DomainError::Validation(
                "partition audience_actor_ids exceeds 64".into(),
            ));
        }
        if partition.id.is_empty() {
            partition.id = Uuid::new_v4().to_string();
        }
        let audience =
            serde_json::to_value(&partition.audience_actor_ids).unwrap_or_else(|_| json!([]));

        let row = sqlx::query(
            r#"
            INSERT INTO memory_partitions (id, user_id, workspace_id, agent_id, audience_actor_ids, revision, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, 1, NOW(), NOW())
            RETURNING revision
            "#,
        )
        .bind(&partition.id)
        .bind(&partition.user_id)
        .bind(&partition.workspace_id)
        .bind(&partition.agent_id)
        .bind(&audience)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("create_partition", e))?;

        partition.revision = get_col(&row, "revision")?;
        Ok(partition)
    }

    async fn get_partition(
        &self,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
    ) -> DomainResult<Option<Partition>> {
        let row = sqlx::query(
            r#"
            SELECT id, user_id, workspace_id, agent_id, audience_actor_ids, revision
            FROM memory_partitions
            WHERE user_id = $1 AND workspace_id = $2 AND id = $3
            "#,
        )
        .bind(user_id)
        .bind(workspace_id)
        .bind(partition_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("get_partition", e))?;

        match row {
            Some(r) => {
                let aud: Value = get_col(&r, "audience_actor_ids")?;
                Ok(Some(Partition {
                    id: get_col(&r, "id")?,
                    user_id: get_col(&r, "user_id")?,
                    workspace_id: get_col(&r, "workspace_id")?,
                    agent_id: get_col(&r, "agent_id")?,
                    audience_actor_ids: decode_json(aud),
                    revision: get_col(&r, "revision")?,
                }))
            }
            None => Ok(None),
        }
    }

    async fn list_partitions(
        &self,
        user_id: &str,
        workspace_id: &str,
    ) -> DomainResult<Vec<Partition>> {
        let rows = sqlx::query(
            r#"
            SELECT id, user_id, workspace_id, agent_id, audience_actor_ids, revision
            FROM memory_partitions
            WHERE user_id = $1 AND workspace_id = $2
            ORDER BY id ASC
            "#,
        )
        .bind(user_id)
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("list_partitions", e))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let aud: Value = get_col(&r, "audience_actor_ids")?;
            out.push(Partition {
                id: get_col(&r, "id")?,
                user_id: get_col(&r, "user_id")?,
                workspace_id: get_col(&r, "workspace_id")?,
                agent_id: get_col(&r, "agent_id")?,
                audience_actor_ids: decode_json(aud),
                revision: get_col(&r, "revision")?,
            });
        }
        Ok(out)
    }

    async fn update_partition_audience(
        &self,
        user_id: &str,
        workspace_id: &str,
        partition_id: &str,
        expected_revision: i64,
        audience_actor_ids: Vec<String>,
    ) -> DomainResult<Partition> {
        if audience_actor_ids.len() > 64 {
            return Err(DomainError::Validation(
                "partition audience_actor_ids exceeds 64".into(),
            ));
        }
        let aud = serde_json::to_value(&audience_actor_ids).unwrap_or_else(|_| json!([]));
        let row = sqlx::query(
            r#"
            UPDATE memory_partitions
            SET audience_actor_ids = $4, revision = revision + 1, updated_at = NOW()
            WHERE user_id = $1 AND workspace_id = $2 AND id = $3
              AND ($5 <= 0 OR revision = $5)
            RETURNING id, user_id, workspace_id, agent_id, audience_actor_ids, revision
            "#,
        )
        .bind(user_id)
        .bind(workspace_id)
        .bind(partition_id)
        .bind(&aud)
        .bind(expected_revision)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_sqlx_err("update_partition_audience", e))?
        .ok_or(DomainError::AccessConflict)?;

        let out_aud: Value = get_col(&row, "audience_actor_ids")?;
        Ok(Partition {
            id: get_col(&row, "id")?,
            user_id: get_col(&row, "user_id")?,
            workspace_id: get_col(&row, "workspace_id")?,
            agent_id: get_col(&row, "agent_id")?,
            audience_actor_ids: decode_json(out_aud),
            revision: get_col(&row, "revision")?,
        })
    }
}
