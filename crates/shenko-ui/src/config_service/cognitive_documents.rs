//! Committed document projections. No candidate or maintenance authority crosses this interface.
use anyhow::Result;
use serde::Serialize;
use shenko_types::ids::EntityId;

#[derive(Serialize)]
pub struct DocumentVersion {
    pub document_id: EntityId,
    pub path: String,
    pub revision: u64,
    pub git_commit: String,
    pub operation_id: EntityId,
    pub created_at: i64,
    pub summary: String,
    pub source_refs: Vec<String>,
    pub provenance: Option<String>,
    pub retired: bool,
}

#[derive(Serialize)]
pub struct DocumentEntry {
    #[serde(flatten)]
    pub version: DocumentVersion,
    pub title: String,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<MatchExcerpt>,
}

#[derive(Serialize)]
pub struct MatchExcerpt {
    pub preview: String,
    pub start_char: usize,
    pub truncated_before: bool,
    pub truncated_after: bool,
    pub match_visible: bool,
}

#[derive(Serialize)]
pub struct DocumentTree {
    pub entries: Vec<DocumentEntry>,
    pub total: usize,
    pub truncated: bool,
    pub tree_revision: u64,
    pub head_commit: Option<String>,
    pub status: String,
}

#[derive(Serialize)]
pub struct DocumentSearch {
    pub entries: Vec<DocumentEntry>,
    pub truncated: bool,
}

#[derive(Serialize)]
pub struct DocumentRevisions {
    pub revisions: Vec<DocumentVersion>,
    pub total: usize,
    pub truncated: bool,
}

#[derive(Serialize)]
pub struct DocumentBody {
    #[serde(flatten)]
    pub entry: DocumentEntry,
    pub body: String,
}

pub enum DocumentKey {
    Path(String),
    Id(EntityId),
}

pub trait CognitiveDocumentViewProvider: Send + Sync {
    fn tree(
        &self,
        agent_id: EntityId,
        include_retired: bool,
        offset: usize,
        limit: usize,
    ) -> Result<DocumentTree>;
    fn read_current(&self, agent_id: EntityId, key: DocumentKey) -> Result<Option<DocumentBody>>;
    fn revisions(
        &self,
        agent_id: EntityId,
        document_id: EntityId,
        offset: usize,
        limit: usize,
    ) -> Result<Option<DocumentRevisions>>;
    fn read_revision(
        &self,
        agent_id: EntityId,
        document_id: EntityId,
        revision: u64,
    ) -> Result<Option<DocumentBody>>;
    fn diff(
        &self,
        agent_id: EntityId,
        document_id: EntityId,
        from: u64,
        to: u64,
    ) -> Result<Option<String>>;
    fn search(
        &self,
        agent_id: EntityId,
        query: &str,
        include_retired: bool,
        limit: usize,
    ) -> Result<DocumentSearch>;
}
