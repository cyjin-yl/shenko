//! Ownership and settlement of durable dispatch and replication consumers.
use std::{path::Path, sync::Arc};

use anyhow::Result;

use crate::{node_sync, runtime_host::HostStop};

pub(crate) struct RuntimeConsumers {
    pub(crate) cancel: tokio_util::sync::CancellationToken,
    dispatcher_task: tokio::task::JoinHandle<Result<()>>,
    replication_task: node_sync::ReplicationWorker,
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
                Arc::clone(store), data_dir.to_path_buf(), cancel, host_stop,
            );
            Self { cancel: consumer_cancel, dispatcher_task, replication_task, _stop_on_exit: _consumer_stop_on_exit }
        })
    }

    pub(crate) async fn finish(self, result: Result<()>) -> Result<()> {
        crate::runtime_host::with_cleanup(result, self.stop().await, "consumer teardown")
    }

    pub(crate) async fn stop(self) -> Result<()> {
        let Self { cancel: consumer_cancel, mut dispatcher_task, replication_task, _stop_on_exit } = self;
        consumer_cancel.cancel();
        // Start the replication deadline immediately, even if a dispatcher
        // still owns a durable operation that must finish on this runtime.
        let dispatcher = async {
            match tokio::time::timeout(std::time::Duration::from_secs(2), &mut dispatcher_task).await {
                Ok(joined) => joined,
                Err(_) => {
                    tracing::warn!("dispatcher stop pending after 2s; waiting for its actual writer to finish");
                    dispatcher_task.await
                }
            }.map_err(anyhow::Error::from).and_then(std::convert::identity)
        };
        let (dispatcher, replication) = tokio::join!(dispatcher, replication_task.stop());
        crate::runtime_host::with_cleanup(dispatcher, replication, "replication teardown")
    }
}

#[cfg(test)]
#[tokio::test]
async fn subject_failure_still_joins_the_replication_writer() -> Result<()> {
    let mut host = crate::runtime_host::RuntimeHost::new(false)?;
    let cancel = tokio_util::sync::CancellationToken::new();
    let dir = std::env::temp_dir().join(format!("shenko-consumer-{}", shenko_types::ids::EntityId::new()));
    std::fs::create_dir(&dir)?;
    let store = Arc::new(shenko_store::Store::open(dir.join("shenko.db"), dir.join("cas"))?);
    let owner = Arc::downgrade(&store);
    let dispatch_stop = cancel.clone();
    let consumers = RuntimeConsumers {
        dispatcher_task: tokio::spawn(async move {
            dispatch_stop.cancelled().await;
            Ok(())
        }),
        replication_task: node_sync::spawn_runtime(store, dir, &cancel, &host.stop),
        _stop_on_exit: cancel.clone().drop_guard(),
        cancel,
    };
    let failure = consumers.finish(Err(anyhow::anyhow!("subject failed"))).await.unwrap_err();
    assert_eq!(failure.to_string(), "subject failed");
    assert!(owner.upgrade().is_none());
    host.finish(Ok(()))
}
