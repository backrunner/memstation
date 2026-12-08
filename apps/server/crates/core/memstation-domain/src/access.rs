use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const CAPABILITY_GATEWAY: &str = "gateway.invoke";
pub const CAPABILITY_MEMORY_READ: &str = "memory.read";
pub const CAPABILITY_MEMORY_EDIT: &str = "memory.edit";
pub const CAPABILITY_FILES_READ: &str = "files.read";
pub const CAPABILITY_FILES_WRITE: &str = "files.write";
pub const CAPABILITY_EVENTS_WRITE: &str = "events.write";
pub const CAPABILITY_SOURCES_READ: &str = "sources.read";
pub const CAPABILITY_SOURCES_RETRACT: &str = "sources.retract";
pub const CAPABILITY_CANDIDATES_WRITE: &str = "memory.propose";
pub const CAPABILITY_MEMORY_FORGET: &str = "memory.forget";
pub const CAPABILITY_MEMORY_EXPORT: &str = "memory.export";
pub const CAPABILITY_USAGE_READ: &str = "usage.read";

pub fn personal_capabilities() -> Vec<String> {
    vec![
        CAPABILITY_GATEWAY.into(),
        CAPABILITY_MEMORY_READ.into(),
        CAPABILITY_MEMORY_EDIT.into(),
        CAPABILITY_FILES_READ.into(),
        CAPABILITY_FILES_WRITE.into(),
    ]
}

pub fn all_capabilities() -> Vec<String> {
    let mut caps = personal_capabilities();
    caps.extend([
        CAPABILITY_EVENTS_WRITE.into(),
        CAPABILITY_SOURCES_READ.into(),
        CAPABILITY_SOURCES_RETRACT.into(),
        CAPABILITY_CANDIDATES_WRITE.into(),
        CAPABILITY_MEMORY_FORGET.into(),
        CAPABILITY_MEMORY_EXPORT.into(),
        CAPABILITY_USAGE_READ.into(),
    ]);
    caps
}

pub fn access_id(kind: &str, seed: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(seed.as_bytes());
    format!("{kind}-{}", hex::encode(hasher.finalize()))
}

pub fn personal_workspace_id(user_id: &str) -> String {
    access_id("personal", user_id)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Audience {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actor_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Workspace {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub kind: String,
    pub status: String,
    pub policy_version: i64,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorkspaceQuery {
    pub user_id: String,
    pub after: String,
    pub query: String,
    pub limit: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorkspacePage {
    pub items: Vec<Workspace>,
    pub next_cursor: String,
    pub workspace_mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Agent {
    pub id: String,
    pub user_id: String,
    pub actor_id: String,
    pub name: String,
    pub status: String,
    pub default_workspace_id: String,
    pub revision: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorkspaceGrant {
    pub user_id: String,
    pub workspace_id: String,
    pub agent_id: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AgentDetail {
    pub agent: Agent,
    pub grant: WorkspaceGrant,
    pub workspace: Workspace,
    #[serde(default)]
    pub effective_capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Integration {
    pub id: String,
    pub user_id: String,
    pub workspace_id: String,
    pub name: String,
    pub kind: String,
    pub external_space_id: String,
    pub agent_id: String,
    #[serde(default)]
    pub allowed_event_types: Vec<String>,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Partition {
    pub id: String,
    pub user_id: String,
    pub workspace_id: String,
    pub agent_id: String,
    #[serde(default)]
    pub audience_actor_ids: Vec<String>,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorkspaceActor {
    pub actor_id: String,
    pub display_name: String,
    pub kind: String,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Credential {
    pub id: String,
    pub user_id: String,
    pub agent_id: String,
    pub default_workspace_id: String,
    pub name: String,
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    pub status: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AccessContext {
    pub user_id: String,
    pub workspace_id: String,
    pub partition_id: String,
    pub agent_id: String,
    pub actor_id: String,
    pub credential_id: String,
    pub capabilities: Vec<String>,
    pub is_admin: bool,
}

impl AccessContext {
    pub fn allows(&self, capability: &str) -> bool {
        if self.is_admin || capability.is_empty() {
            return true;
        }
        self.capabilities.iter().any(|c| c == capability)
    }

    pub fn effective_workspace(&self) -> String {
        if !self.workspace_id.is_empty() {
            self.workspace_id.clone()
        } else if !self.user_id.is_empty() {
            personal_workspace_id(&self.user_id)
        } else {
            String::new()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryFilter {
    #[serde(default)]
    pub subject_actor_ids: Vec<String>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}
