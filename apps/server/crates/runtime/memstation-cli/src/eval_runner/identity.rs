//! Temporary data credentials for an explicit, isolated evaluation workspace.
use super::*;
use memstation_domain::{
    Agent, CAPABILITY_EVENTS_WRITE, CAPABILITY_GATEWAY, CAPABILITY_MEMORY_EDIT,
    CAPABILITY_MEMORY_READ, CAPABILITY_SOURCES_READ, Credential, Integration, Workspace,
};
use reqwest::Method;

pub(super) const HISTORY: &[&str] = &[
    CAPABILITY_MEMORY_READ,
    CAPABILITY_EVENTS_WRITE,
    CAPABILITY_SOURCES_READ,
];
pub(super) const QUALITY: &[&str] = &[
    CAPABILITY_GATEWAY,
    CAPABILITY_MEMORY_READ,
    CAPABILITY_SOURCES_READ,
];
pub(super) const CAPACITY: &[&str] = &[CAPABILITY_MEMORY_EDIT, CAPABILITY_MEMORY_READ];

pub(super) fn owner() -> Result<String> {
    let id = std::env::var("MEMSTATION_EVAL_USER_ID").unwrap_or_default();
    if id.trim().is_empty()
        || id != id.trim()
        || id.contains(['/', '\\'])
        || matches!(id.as_str(), "." | "..")
    {
        bail!("set MEMSTATION_EVAL_USER_ID to a dedicated local evaluation account");
    }
    Ok(id)
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Scope {
    pub user_id: String,
    pub workspace_id: String,
    pub agent_id: String,
}

// Deliberately no Debug or Serialize for the live key.
#[derive(Clone)]
pub(super) struct Access {
    pub scope: Scope,
    pub api_key: String,
    key_id: String,
}

impl LoopbackHttpClient {
    pub(super) async fn new_scope(&self, user_id: &str, capabilities: &[&str]) -> Result<Scope> {
        let name = format!("eval-{}", Uuid::new_v4());
        let (_,body)=self.request_json(Method::POST,"/api/admin/workspaces",
            Some(&json!({"user_id":user_id,"name":name,"kind":"project","capabilities":capabilities})),&[],true).await?;
        let ws: Workspace = serde_json::from_value(body)?;
        if ws.id.is_empty()
            || ws.user_id != user_id
            || ws.status != "active"
            || ws.kind != "project"
            || ws.name != name
        {
            bail!("evaluation workspace identity mismatch");
        }
        let (_, body) = self
            .request_json(
                Method::POST,
                &format!("/api/admin/workspaces/{}/agents", url_path_escape(&ws.id)),
                Some(&json!({"user_id":user_id,"name":name,"capabilities":capabilities})),
                &[],
                true,
            )
            .await?;
        let agent: Agent = serde_json::from_value(body)?;
        if agent.id.is_empty()
            || agent.user_id != user_id
            || agent.default_workspace_id != ws.id
            || agent.status != "active"
            || agent.name != name
        {
            bail!("evaluation agent identity mismatch");
        }
        Ok(Scope {
            user_id: ws.user_id,
            workspace_id: ws.id,
            agent_id: agent.id,
        })
    }

    pub(super) async fn new_integration(&self, scope: &Scope) -> Result<Integration> {
        let requested = Integration {
            name: format!("eval-{}", Uuid::new_v4()),
            kind: "chat".into(),
            external_space_id: Uuid::new_v4().to_string(),
            user_id: scope.user_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            agent_id: scope.agent_id.clone(),
            allowed_event_types: vec!["message.created".into()],
            ..Default::default()
        };
        let (_, body) = self
            .request_json(
                Method::PUT,
                &format!(
                    "/api/admin/workspaces/{}/integrations",
                    url_path_escape(&scope.workspace_id)
                ),
                Some(&serde_json::to_value(&requested)?),
                &[],
                true,
            )
            .await?;
        let created: Integration = serde_json::from_value(body)?;
        if created.id.is_empty()
            || created.user_id != scope.user_id
            || created.workspace_id != scope.workspace_id
            || created.agent_id != scope.agent_id
            || created.external_space_id != requested.external_space_id
            || created.allowed_event_types != requested.allowed_event_types
        {
            bail!("evaluation integration identity mismatch");
        }
        Ok(created)
    }

    pub(super) async fn issue(
        &self,
        scope: Scope,
        name: &str,
        capabilities: &[&str],
    ) -> Result<Access> {
        let path = format!(
            "/api/admin/users/{}/api-keys",
            url_path_escape(&scope.user_id)
        );
        let (_, val) = self
            .request_json(
                Method::POST,
                &path,
                Some(&json!({
                    "name":name,"workspace_id":scope.workspace_id,"agent_id":scope.agent_id,
                    "capabilities":capabilities,"expires_at":Utc::now()+chrono::Duration::hours(12)
                })),
                &[],
                true,
            )
            .await?;
        let key_id = val["record"]["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("missing temporary credential id")?
            .to_owned();
        let access = Access {
            scope,
            key_id,
            api_key: val["api_key"].as_str().unwrap_or_default().to_owned(),
        };
        let valid =
            serde_json::from_value::<Credential>(val["record"].clone()).is_ok_and(|record| {
                record.user_id == access.scope.user_id
                    && record.default_workspace_id == access.scope.workspace_id
                    && record.agent_id == access.scope.agent_id
                    && record.status == "active"
                    && record.capabilities.len() == capabilities.len()
                    && capabilities
                        .iter()
                        .all(|c| record.capabilities.iter().any(|stored| stored == c))
            });
        if !valid || access.api_key.is_empty() {
            self.revoke(&access).await?;
            bail!("temporary credential scope mismatch");
        }
        Ok(access)
    }

    pub(super) async fn revoke(&self, access: &Access) -> Result<()> {
        let path = format!(
            "/api/admin/users/{}/api-keys/{}",
            url_path_escape(&access.scope.user_id),
            url_path_escape(&access.key_id)
        );
        let (_, reply) = self
            .request_json(Method::DELETE, &path, None, &[], true)
            .await
            .context("revoke temporary evaluation credential")?;
        if reply["revoked"] != true || reply["id"] != access.key_id {
            bail!("temporary credential revocation unconfirmed");
        }
        Ok(())
    }
}

impl Access {
    pub fn key_id(&self) -> &str {
        &self.key_id
    }
}
