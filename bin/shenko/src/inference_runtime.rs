//! The inference runtime composition.
//!
//! The composition root owns the three things the broker cannot know by
//! itself: the physical resource domain a provider binding really belongs to,
//! the durable runtime error journal of the owning subject, and the
//! publication of the installed provider runtimes as a Cordis service.

use std::sync::Arc;

use shenko_broker::broker::BrokerHandle;
use shenko_broker::error_sink::{RuntimeErrorReport, RuntimeErrorSink};
use shenko_store::Store;
use shenko_types::ids::EntityId;

/// The runtime error journal of the owning subject.
///
/// The broker reports the errors it cannot continue from, or that force a
/// degradation, against the agent of the *actual* request. The write is
/// fail-soft: the store counts a dropped entry instead of propagating a
/// second failure into the error path.
pub struct StoreRuntimeErrorSink {
    store: Arc<Store>,
}

impl StoreRuntimeErrorSink {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }
}

impl RuntimeErrorSink for StoreRuntimeErrorSink {
    fn journal_runtime_error(&self, report: &RuntimeErrorReport) -> anyhow::Result<()> {
        let context = shenko_store::RuntimeErrorContext {
            kind: "inference_broker".into(),
            source_module: "shenko-broker".into(),
            message: format!("{}: {}", report.code, report.message),
            step_no: None,
            task_id: None,
            extra: serde_json::json!({
                "request_id": report.request_id.to_string(),
                "conversation_id": report.conversation_id.to_string(),
                "purpose": report.purpose.as_str(),
            }),
        };
        self.store.journal_runtime_error(report.agent_id, context);
        Ok(())
    }
}

/// Install the runtime error journal of the owning subject on the broker.
pub fn install_runtime_error_sink(handle: &BrokerHandle, store: Arc<Store>) {
    handle.set_runtime_error_sink(Arc::new(StoreRuntimeErrorSink::new(store)));
}

struct StoreEndedInferences(Arc<Store>);

impl shenko_broker::ended::EndedInferences for StoreEndedInferences {
    fn record(&self, ended: &[(EntityId, Vec<String>)]) -> anyhow::Result<()> {
        Ok(self.0.record_ended_inferences(ended)?)
    }

    fn evidence(&self, request_id: EntityId) -> anyhow::Result<Option<Vec<String>>> {
        Ok(self.0.ended_inference(request_id)?)
    }
}

/// Old requests that the engine no longer runs hold no compute after a restart.
pub(crate) fn install_ended_inferences(handle: &BrokerHandle, store: Arc<Store>) {
    handle.set_ended_inferences(Arc::new(StoreEndedInferences(store)));
}

/// Connect real terminal receipts to the same binding evidence the authority
/// selector and new-attempt admission observe.
pub(crate) fn install_model_health(handle: &BrokerHandle,
    health: &Arc<crate::runtime_model_health::RuntimeModelHealth>) -> anyhow::Result<()> {
    health.attach_broker(handle)
}
