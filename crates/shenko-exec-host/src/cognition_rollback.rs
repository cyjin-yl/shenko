//! Returning to an older version of a unit the subject installed for itself.
//!
//! A rollback is a step on the append-only version chain: the installation
//! authority appends a node naming the retained version and keeps every
//! retained version, artifact and record
//! (cognition-units spec §51.4), and the subject's attitude
//! record says why it returned (cognition-units spec §57.9).
//!
//! The reason is required. A rollback that states none is refused at the
//! attitude write boundary **before** the selection moves, so the harness is
//! never left reading a version no record explains.

use anyhow::{Context as _, Result, ensure};
use shenko_awareness_core::CognitionCatalog;
use shenko_store::Store;
use shenko_types::{ids::EntityId, object::Digest};
use std::sync::Arc;

use crate::cognition_task::seal_cognition_content;

/// One rollback of one unit version.
pub struct CognitionRollback {
    store: Arc<Store>,
    catalog: Arc<CognitionCatalog>,
}

impl CognitionRollback {
    pub fn new(store: Arc<Store>, catalog: Arc<CognitionCatalog>) -> Self {
        Self { store, catalog }
    }

    /// Return to a retained version of one unit.
    ///
    /// Nothing is deleted or rewritten: the step is appended to the version
    /// chain, both versions stay retained and readable, and the attitude
    /// record carries the reason. `reason` is the subject's own statement of
    /// why it returns; without one the rollback is refused and nothing moves.
    pub fn rollback(
        &self,
        agent_id: EntityId,
        unit_id: &str,
        revision: &str,
        artifact_digest: &Digest,
        reason: Option<&str>,
    ) -> Result<serde_json::Value> {
        use shenko_store::atoms::{AttitudeDraft, ContentWrite};
        use shenko_types::cognition::{AttitudeConfidence, ReasonPointer};

        let versions = self.catalog.versions(unit_id)?;
        let current = versions
            .iter()
            .find(|unit| unit.current)
            .with_context(|| format!("unit '{unit_id}' is not installed on this node"))?;
        ensure!(
            !(current.revision == revision && current.artifact_digest == artifact_digest.0),
            "the named version is already the one this installation offers"
        );
        ensure!(
            versions
                .iter()
                .any(|unit| unit.revision == revision && unit.artifact_digest == artifact_digest.0),
            "unit '{unit_id}' has no retained revision '{revision}' with artifact {artifact_digest}"
        );
        let left = Digest(current.artifact_digest.clone());
        let left_revision = current.revision.clone();
        let restored_bytes = self.catalog.version_bytes(unit_id, revision, artifact_digest)?;
        let left_bytes = self.catalog.version_bytes(unit_id, &left_revision, &left)?;
        let left_content =
            seal_cognition_content(&self.store, &left_bytes, "application/octet-stream")?;
        let mut reasons = vec![ReasonPointer::content(left_content.clone())];
        if let Some(reason) = reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
        {
            reasons.push(ReasonPointer::content(seal_cognition_content(
                &self.store,
                reason.as_bytes(),
                "text/plain",
            )?));
        }
        let draft =
            AttitudeDraft::revision(left_content, reasons, AttitudeConfidence::Unknown)?;
        // The refusal comes first: a rollback that left the selection moved
        // with no record of why would be exactly the unattributed change this
        // boundary exists to prevent.
        Store::require_self_modification_reason(&draft)
            .map_err(|refusal| anyhow::anyhow!(refusal))?;
        let step = self.catalog.rollback_version(unit_id, revision, artifact_digest)?;
        let recorded = self
            .store
            .record_self_modification_attitude(
                agent_id,
                ContentWrite::new(restored_bytes, "application/octet-stream"),
                draft,
            )
            .map_err(|refusal| anyhow::anyhow!(refusal))?;
        Ok(serde_json::json!({
            "unit_id": unit_id,
            "revision": revision,
            "artifact_digest": artifact_digest,
            "rolled_back_from": {"revision": left_revision, "artifact_digest": left},
            "step": step,
            "attitude": {
                "attitude_id": recorded.attitude.attitude_id,
                "digest": recorded.attitude.digest,
                "role": recorded.attitude.role.kind(),
                "reasons": recorded.attitude.reasons.len(),
            },
        }))
    }
}

#[cfg(test)]
mod tests;
