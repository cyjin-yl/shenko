//! Requests without a result that the engine no longer runs.
//!
//! The outcome of such a request stays unknown. Only its compute is free. The
//! broker sees this from the engine's own figures, and those figures say
//! nothing about it after a restart: other users of a shared engine can keep it
//! busy, and every old request would hold compute again. The observation is
//! therefore kept with the store.

use shenko_types::ids::EntityId;
use std::sync::Arc;

/// Keeps which requests ended, with the engine's lines that showed it.
pub trait EndedInferences: Send + Sync + 'static {
    fn record(&self, ended: &[(EntityId, Vec<String>)]) -> anyhow::Result<()>;
    fn evidence(&self, request_id: EntityId) -> anyhow::Result<Option<Vec<String>>>;
}

pub(crate) type EndedInferencesCell = Arc<parking_lot::RwLock<Option<Arc<dyn EndedInferences>>>>;
