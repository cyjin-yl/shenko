//! Ownership and settlement of durable dispatch and replication consumers.
use std::{path::Path, sync::Arc};

use anyhow::Result;

use crate::{node_sync, runtime_host::HostStop};

pub(crate) struct RuntimeConsumers {
    pub(crate) cancel: tokio_util::sync::CancellationToken,
    dispatcher_task: tokio::task::JoinHandle<Result<()>>,
    replication_task: tokio::task::JoinHandle<()>,
    _stop_on_exit: tokio_util::sync::DropGuard,
}

impl RuntimeConsumers {
    pub(crate) fn spawn(
        store: &Arc<shenko_store::Store>,
        native_child: &Arc<shenko_subject::NativeChildService>,
        agent_id: shenko_types::ids::EntityId,
        dispatch_results: Option<tokio::sync::mpsc::Sender<shenko_types::inbox::InboxEvent>>,
        data_dir: &Path,
        cancel: &tokio_util::sync::CancellationToken,
        host_stop: &HostStop,
    ) -> Option<Self> {
        // Only transfer task ownership under the host admission guard. This
        // closure performs no synchronous Store/Node work; those operations
        // belong to the spawned futures. A stopped host admits neither task.
        host_stop.start_if_running(|| {
            let consumer_cancel = tokio_util::sync::CancellationToken::new();
            let dispatch_store = Arc::clone(store);
            let dispatch_native = Arc::clone(native_child);
            let dispatch_stop = consumer_cancel.clone();
            let dispatch_subject_stopping = cancel.clone();
            let failure_cancel = cancel.clone();
            let dispatcher_task = tokio::spawn(async move {
                let result = shenko_subject::dispatch::run_committed_dispatcher(
                    dispatch_store,
                    dispatch_native,
                    agent_id,
                    dispatch_results,
                    dispatch_subject_stopping,
                    dispatch_stop,
                ).await;
                if result.is_err() { failure_cancel.cancel(); }
                result
            });
            let _consumer_stop_on_exit = consumer_cancel.clone().drop_guard();
            let replication_task = node_sync::spawn_runtime(
                Arc::clone(store), data_dir.to_path_buf(), consumer_cancel.clone(),
            );
            Self { cancel: consumer_cancel, dispatcher_task, replication_task, _stop_on_exit: _consumer_stop_on_exit }
        })
    }

    pub(crate) async fn stop(self) -> Result<()> {
        let Self { cancel: consumer_cancel, mut dispatcher_task, mut replication_task, _stop_on_exit } = self;
        consumer_cancel.cancel();
        // A diagnostic deadline does not end either writer. Keep the actual
        // handles and join both even when the other consumer returned an error.
        let dispatcher = match tokio::time::timeout(std::time::Duration::from_secs(2), &mut dispatcher_task).await {
            Ok(joined) => joined,
            Err(_) => {
                tracing::warn!("dispatcher stop pending after 2s; waiting for its actual writer to finish");
                dispatcher_task.await
            }
        }.map_err(anyhow::Error::from).and_then(std::convert::identity);
        // The replication writer's closure traversal is interruptible at
        // object boundaries once `consumer_cancel` fired, so this bound is a
        // backstop for work with no per-object checkpoint (peer exchange,
        // SQLite bookkeeping), not the normal stop path. Exceeding it does
        // not kill the blocking worker: teardown proceeds and the worker
        // drains read-only work at its own checkpoints. Production measured
        // unbounded teardown waits of 177–641 s behind a cold closure
        // (2026-12-12); the bound stays far below that. Override with
        // `SHENKO_REPLICATION_STOP_SECS`.
        const REPLICATION_STOP_BUDGET_SECS: u64 = 60;
        let replication_budget = std::env::var("SHENKO_REPLICATION_STOP_SECS")
            .ok()
            .and_then(|raw| raw.parse::<u64>().ok())
            .filter(|secs| *secs > 0)
            .map(std::time::Duration::from_secs)
            .unwrap_or(std::time::Duration::from_secs(REPLICATION_STOP_BUDGET_SECS));
        let replication = match tokio::time::timeout(replication_budget, &mut replication_task).await {
            Ok(joined) => {
                tracing::info!("replication writer finished within its {replication_budget:?} stop budget");
                joined
            }
            Err(_) => {
                tracing::warn!(
                    budget_secs = replication_budget.as_secs(),
                    "replication stop budget elapsed; teardown proceeds while the read-only writer drains on its own"
                );
                drop(replication_task);
                Ok(())
            }
        }.map_err(anyhow::Error::from);
        match (dispatcher, replication) {
            (Ok(()), result) | (result, Ok(())) => result,
            (Err(error), Err(cleanup)) => Err(error.context(format!("replication teardown also failed: {cleanup:#}"))),
        }
    }
}
