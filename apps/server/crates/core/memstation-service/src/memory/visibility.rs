//! A server-derived capability boundary. Never taken from query fields, role labels or tool arguments.
use memstation_domain::{
    AccessContext, CAPABILITY_MEMORY_READ, CAPABILITY_SOURCES_READ, DomainError, DomainResult,
    MemoryDocument, MemoryType,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceAccess {
    Granted,
    DerivedOnly,
}

impl SourceAccess {
    pub(crate) fn for_search(
        access: &AccessContext,
        user: &str,
        workspace: &str,
    ) -> DomainResult<Self> {
        if !access.allows(CAPABILITY_MEMORY_READ)
            || access.user_id.is_empty()
            || user != access.user_id
            || workspace != access.effective_workspace()
            || !access.partition_id.is_empty()
        {
            return Err(DomainError::AccessDenied);
        }
        Ok(Self::from_access(access))
    }

    pub(crate) fn from_access(access: &AccessContext) -> Self {
        if access.allows(CAPABILITY_SOURCES_READ) {
            Self::Granted
        } else {
            Self::DerivedOnly
        }
    }

    pub(crate) fn granted(self) -> bool {
        self == Self::Granted
    }

    /// A source reference identifies a revision without exposing quoted text.
    pub(crate) fn project(self, doc: &mut MemoryDocument) -> bool {
        if self.granted() {
            return true;
        }
        if doc.memory_type == MemoryType::Segment {
            return false;
        }
        doc.evidences.clear();
        doc.metadata.clear();
        doc.related.clear();
        doc.lineage = None;
        true
    }
    pub(crate) fn filter(self, docs: &mut Vec<MemoryDocument>) {
        if !self.granted() {
            docs.retain_mut(|doc| self.project(doc));
        }
    }
}
