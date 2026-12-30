//! The memory worker — a real resident service that drains the durable
//! memory intent queue and writes the notes onto their pages.
//!
//! accepted ≠ remembered. Acceptance makes the request durable;
//! this worker turns accepted requests into committed memory entries and
//! records the outcome. It is a bounded background worker: it never runs
//! under the ledger mutation line, never blocks the subject loop, and its
//! shutdown is owned by the Cordis lifecycle (Cordis shutdown
//! barrier).
use std::sync::Arc;
use std::time::Duration;

use cordis_core::{Context, Plugin};
use shenko_store::Store;
use shenko_types::ids::EntityId;
use tokio_util::sync::CancellationToken;

use crate::backend::{FlushOutcome, MemoryBackend, StoreMemoryBackend};
use crate::document::MemoryDocumentStore;
use crate::knowledge::GitKnowledgeStore;

/// How often the worker reconciles the durable pending queue when nothing
/// wakes it earlier. Memory work is not latency-critical; the subject's own
/// saves settle synchronously on its dedicated path.
const DRAIN_INTERVAL: Duration = Duration::from_secs(5);

/// The resident memory worker service.
pub struct MemoryWorker {
    backend: Arc<StoreMemoryBackend>,
    agent_id: EntityId,
    store: Arc<Store>,
    documents: Option<Arc<MemoryDocumentStore>>,
    stop: CancellationToken,
}

impl cordis_core::Service for MemoryWorker {
    const NAME: &'static str = "shenko/memory-worker";
}

impl MemoryWorker {
    pub fn new(
        agent_id: EntityId,
        store: Arc<Store>,
        knowledge: Option<Arc<GitKnowledgeStore>>,
        documents: Option<Arc<MemoryDocumentStore>>,
    ) -> Self {
        let mut backend = StoreMemoryBackend::new(agent_id, Arc::clone(&store));
        if let Some(knowledge) = knowledge {
            backend = backend.with_knowledge(knowledge);
        }
        Self {
            backend: Arc::new(backend),
            agent_id,
            store,
            documents,
            stop: CancellationToken::new(),
        }
    }

    /// The backend this worker drains. Other services (native handlers, the
    /// data service) share it rather than opening a second memory surface.
    pub fn backend(&self) -> Arc<StoreMemoryBackend> {
        Arc::clone(&self.backend)
    }

    /// The document surface this worker publishes. `None` when the
    /// installation has no managed memory repository yet.
    pub fn documents(&self) -> Option<Arc<MemoryDocumentStore>> {
        self.documents.clone()
    }

    /// Reconcile the durable pending queue once. Returns the flush outcome.
    pub fn flush(&self) -> Result<FlushOutcome, anyhow::Error> {
        self.backend.flush()
    }

    /// Reconcile the durable document queue once: seed the default entry on a
    /// first boot, publish accepted change intents, record what the worktree
    /// holds as candidates, and write new notes onto their pages. Every
    /// step is idempotent and a failure is recorded with its reason, never as
    /// a commit.
    pub fn flush_documents(&self) -> Result<(), anyhow::Error> {
        let Some(documents) = &self.documents else { return Ok(()) };
        let branch = self
            .store
            .current_subject_branch(self.agent_id)?
            .unwrap_or_else(EntityId::nil);
        documents.ensure_default_entry(self.agent_id, branch)?;
        let published = documents.publish_pending(self.agent_id)?;
        // Observe this subject's managed memory directory, then admit the
        // observation as the subject's own change under the reconciliation's
        // durable operation provenance, and publish it through the same
        // chain. The observation identity comes from the bytes observed, so a
        // restart admits each change exactly once.
        let admitted = if self
            .store
            .pending_memory_document_intents(self.agent_id, None, 1)?
            .is_empty()
        {
            documents.candidate_worktree(self.agent_id, branch)?;
            documents
                .admit_observation(self.agent_id, branch, "managed-memory-observation")?
                .is_some()
        } else {
            false
        };
        // Last, so a page is written over a tree whose changes are published.
        let now = chrono::Utc::now().timestamp_millis();
        let pages = documents.write_due_pages(self.agent_id, branch, Some(now))?;
        if published > 0 || admitted || pages != Default::default() {
            tracing::info!(
                agent = %self.agent_id,
                published, admitted, written = pages.written, removed = pages.removed, failed = pages.failed,
                "memory document surface reconciled"
            );
        }
        Ok(())
    }

    /// Run the drain loop until the token is cancelled.
    pub async fn run(self: Arc<Self>, stop: CancellationToken) {
        let mut ticker = tokio::time::interval(DRAIN_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = ticker.tick() => {
                    // A pass is synchronous SQLite and Git subprocess work.
                    // Run it on the blocking pool so a slow or stuck `git`
                    // never occupies an async worker the subject shares, and
                    // stop at shutdown without waiting for it.
                    let worker = Arc::clone(&self);
                    let pass = tokio::task::spawn_blocking(move || {
                        let flush = worker.flush();
                        let documents = worker.flush_documents();
                        flush.and(documents)
                    });
                    match stop.run_until_cancelled(pass).await {
                        None => break,
                        Some(Ok(Ok(_))) => {}
                        Some(Ok(Err(error))) => tracing::warn!(error = %error, "memory worker flush failed"),
                        Some(Err(error)) => tracing::warn!(error = %error, "memory worker flush did not complete"),
                    }
                }
            }
        }
    }

    /// Cancel the resident drain loop. The Cordis shutdown barrier
    /// owns when this fires; the loop exits at its next tick boundary.
    pub fn shutdown(&self) {
        self.stop.cancel();
    }
}

/// Cordis plugin wiring for the memory worker.
pub struct MemoryWorkerPlugin;

impl Plugin for MemoryWorkerPlugin {
    type Config = (
        EntityId,
        Arc<Store>,
        Option<Arc<GitKnowledgeStore>>,
        Option<Arc<MemoryDocumentStore>>,
    );
    type Input = Arc<MemoryWorker>;
    type PrepareError = std::convert::Infallible;
    type ApplyError = cordis_core::service::ServicePublishError;

    fn name(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("shenko-memory-worker")
    }

    fn prepare(
        &self,
        (agent_id, store, knowledge, documents): Self::Config,
    ) -> Result<Self::Input, Self::PrepareError> {
        Ok(Arc::new(MemoryWorker::new(agent_id, store, knowledge, documents)))
    }

    async fn apply(&self, ctx: Context, worker: &Self::Input) -> Result<(), Self::ApplyError> {
        let _publication = ctx.provide(worker.clone())?;
        let runner = Arc::clone(worker);
        let stop = worker.stop.clone();
        tokio::spawn(async move { runner.run(stop).await });
        Ok(())
    }
}
