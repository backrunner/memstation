use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::gateway::MemoryType;
use crate::memory::MemoryDocument;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TimeTier {
    Active,
    #[default]
    ShortTerm,
    LongTerm,
    Archived,
}

impl TimeTier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::ShortTerm => "short_term",
            Self::LongTerm => "long_term",
            Self::Archived => "archived",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "active" => Some(Self::Active),
            "short_term" => Some(Self::ShortTerm),
            "long_term" => Some(Self::LongTerm),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }
}

pub fn clamp_importance(value: f64) -> f64 {
    if !value.is_finite() || value <= 0.0 {
        return 1.0;
    }
    value.clamp(0.5, 2.0)
}

pub fn clamp_decay_factor(value: f64) -> f64 {
    if !value.is_finite() || value <= 0.0 {
        return 1.0;
    }
    value.clamp(0.5, 3.0)
}

pub fn base_window_for_memory_type(memory_type: &MemoryType) -> Duration {
    let days = match memory_type {
        MemoryType::Summary | MemoryType::Episode => 90,
        MemoryType::Segment => 7,
        MemoryType::Impression | MemoryType::AgentAction => 30,
        MemoryType::Fact => 60,
        MemoryType::KeyMemory | MemoryType::Procedure | MemoryType::Entity => 180,
        MemoryType::Event => 45,
        MemoryType::Task => 21,
        MemoryType::Artifact => 120,
    };
    Duration::days(days)
}

pub fn derive_activity_at(
    activity_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
    created_at: Option<DateTime<Utc>>,
) -> DateTime<Utc> {
    activity_at
        .or(updated_at)
        .or(created_at)
        .unwrap_or_else(Utc::now)
}

pub fn classify_time_tier(activity_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> TimeTier {
    let Some(activity_at) = activity_at else {
        return TimeTier::ShortTerm;
    };
    let age = now.signed_duration_since(activity_at);
    if age <= Duration::days(7) {
        TimeTier::Active
    } else if age <= Duration::days(30) {
        TimeTier::ShortTerm
    } else if age <= Duration::days(180) {
        TimeTier::LongTerm
    } else {
        TimeTier::Archived
    }
}

pub fn time_decay(
    memory_type: &MemoryType,
    activity_at: Option<DateTime<Utc>>,
    decay_factor: f64,
    importance: f64,
    now: DateTime<Utc>,
) -> f64 {
    let activity = activity_at.unwrap_or(now);
    let window_secs = base_window_for_memory_type(memory_type).num_seconds() as f64;
    let age_secs = now.signed_duration_since(activity).num_seconds().max(0) as f64;
    let mut denom = window_secs * clamp_decay_factor(decay_factor) * clamp_importance(importance);
    if denom <= 0.0 {
        denom = window_secs.max(1.0);
    }
    let val = (-age_secs / denom).exp();
    val.clamp(0.15, 1.0)
}

pub fn metadata_bool(metadata: &HashMap<String, Value>, key: &str) -> bool {
    match metadata.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.trim().eq_ignore_ascii_case("true"),
        _ => false,
    }
}

pub fn metadata_string(metadata: &HashMap<String, Value>, key: &str) -> String {
    metadata
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

pub fn metadata_time(metadata: &HashMap<String, Value>, key: &str) -> Option<DateTime<Utc>> {
    metadata
        .get(key)
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

pub fn is_stale_memory(doc: &MemoryDocument, now: DateTime<Utc>) -> bool {
    if doc.memory_type == MemoryType::Fact {
        if metadata_bool(&doc.metadata, "is_superseded") {
            return true;
        }
        if !metadata_string(&doc.metadata, "superseded_by_id").is_empty() {
            return true;
        }
        if let Some(valid_to) = doc
            .valid_to
            .or_else(|| metadata_time(&doc.metadata, "valid_to"))
            && valid_to < now
        {
            return true;
        }
    }
    false
}

pub fn stale_penalty(doc: &MemoryDocument, now: DateTime<Utc>) -> f64 {
    if is_stale_memory(doc, now) { 0.35 } else { 1.0 }
}

/// Half-open validity interval `[valid_from, valid_to)` for historical fact queries.
pub fn fact_valid_at(doc: &MemoryDocument, at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    let Some(at) = at else {
        return !is_stale_memory(doc, now);
    };
    let from = doc
        .valid_from
        .or_else(|| metadata_time(&doc.metadata, "valid_from"))
        .unwrap_or_else(|| {
            derive_activity_at(doc.activity_at, Some(doc.updated_at), Some(doc.created_at))
        });
    let to = doc
        .valid_to
        .or_else(|| metadata_time(&doc.metadata, "valid_to"));
    at >= from && to.map(|t| at < t).unwrap_or(true)
}
