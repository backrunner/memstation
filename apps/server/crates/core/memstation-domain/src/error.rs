use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DomainError {
    #[error("conversation not found")]
    ConversationNotFound,
    #[error("identity not found")]
    AccessNotFound,
    #[error("identity revision conflict")]
    AccessConflict,
    #[error("access denied")]
    AccessDenied,
    #[error("memory task source is no longer current")]
    MemoryTaskObsolete,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("rate limited: {0}")]
    RateLimited(String),
    #[error("relation traversal timed out")]
    RelationTimeout,
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("internal error: {0}")]
    Internal(String),
}

pub type DomainResult<T> = Result<T, DomainError>;
