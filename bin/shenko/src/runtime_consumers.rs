//! Ownership and settlement of durable dispatch and replication consumers.
use std::{path::Path, sync::Arc};

use anyhow::Result;

use crate::{node_sync, runtime_host::HostStop};
use crate::runtime_subject::ModelGate;
use tokio_util::sync::CancellationToken;

pub(crate) struct ConsumerControl<'a> {
    pub(crate) runtime: &'a CancellationToken,
    pub(crate) host: &'a HostStop,
    pub(crate) gate: &'a ModelGate,
}

pub(crate) enum ReplicationMode<'a> {
    RecoveryOnly,
    Selected { consumer_cancel: &'a CancellationToken },
}

pub(crate) struct RuntimeConsumers {
    cancel: CancellationToken,
    dispatcher_task: Option<tokio::task::JoinHandle<Result<()>>>,
    replication_task: node_sync::ReplicationWorker,
    _stop_on_exit: tokio_util::sync::DropGuard,
}

impl RuntimeConsumers {
    /// Complete ownership transfer before either dispatcher or the subject
    /// can run. An expiry during the pass leaves the UI and ingress alive.
    pub(crate) async fn prepare(
        store: &Arc<shenko_store::Store>, native: &Arc<shenko_subject::NativeChildService>,
        agent: shenko_types::ids::EntityId, live: &shenko_ui::ws::LiveStatus,
        gate: &mut ModelGate, cancel: &CancellationToken,
    ) -> Result<()> {
        // Deterministic E1 re-evaluation of historical QQ Official HTTP 400
        // unknown receipts requires no model inference or model-health gate.
        // Run it before waiting on `gate` so degraded/no-model startups still
        // settle historical E1 receipts and reconciliation cases immediately.
        {
            let store = Arc::clone(store);
            let _ = tokio::task::spawn_blocking(move || {
                crate::runtime_publications::reconcile_qq_official_unknown_receipts(&store)
            })
            .await??;
        }
        loop {
            gate.wait_until_eligible(store, agent, live, cancel).await?;
            if cancel.is_cancelled() { return Ok(()); }
            let store = Arc::clone(store);
            let native = Arc::clone(native);
            let result = tokio::task::spawn_blocking(move || -> Result<()> {
                store.start_subject_dispatcher()?;
                let recovered = native.recover()?;
                if recovered > 0 {
                    tracing::info!(recovered, "recovered orphaned native tasks for reconciliation");
                }
                store.settle_subject_memory()?;
                crate::runtime_publications::settle_reconciled_publications(&store)?;
                Ok(())
            }).await?;
            if !result.as_ref().is_err_and(|error| error.downcast_ref::<shenko_types::error::ShenkoError>()
                .is_some_and(shenko_types::authority::is_model_evidence_fenced)) {
                return result;
            }
        }
    }

    pub(crate) fn start_replication<'a>(
        state: &'a mut crate::runtime_lifecycle::RuntimeState,
        store: &Arc<shenko_store::Store>, data_dir: &Path,
        runtime_cancel: &CancellationToken, mode: ReplicationMode<'_>,
        runtime: shenko_types::ids::EntityId, agent: shenko_types::ids::EntityId,
    ) -> Result<Option<&'a mut Self>> {
        use shenko_node::NodeRole;
        let (consumer_cancel, roles, reason) = match mode {
            ReplicationMode::RecoveryOnly => (runtime_cancel, &[NodeRole::Recovery, NodeRole::Replica][..],
                "deterministic recovery and replication; no thought or effect dispatcher started"),
            ReplicationMode::Selected { consumer_cancel } => (consumer_cancel, &[NodeRole::Replica][..],
                "replication started; dispatcher recovery and subject startup pending"),
        };
        let Some(consumers) = state.host_stop.start_if_running(|| Self {
            cancel: consumer_cancel.clone(), dispatcher_task: None,
            // Stop replication as soon as the runtime stops, even while the
            // subject and dispatcher still own their settlement work.
            replication_task: node_sync::spawn_runtime(
                Arc::clone(store), data_dir.to_path_buf(), runtime_cancel, &state.host_stop,
            ),
            _stop_on_exit: consumer_cancel.clone().drop_guard(),
        }) else { return Ok(None) };
        // Lifecycle takes ownership before any fallible observation.
        state.consumers = Some(consumers);
        node_sync::open_node(data_dir, store)?.observe_runtime_roles(
            runtime, roles.to_vec(), Some(agent), reason.into(), None,
        )?;
        Ok(state.consumers.as_mut())
    }

    pub(crate) fn start_dispatcher(
        &mut self,
        store: &Arc<shenko_store::Store>,
        native_child: &Arc<shenko_subject::NativeChildService>,
        agent_id: shenko_types::ids::EntityId,
        dispatch_results: Option<tokio::sync::mpsc::Sender<shenko_types::inbox::InboxEvent>>,
        control: ConsumerControl<'_>,
    ) -> bool {
        let ConsumerControl { runtime: cancel, host, gate } = control;
        host.start_if_running(|| {
            let health = gate.health.clone();
            let runtime = gate.runtime;
            let dispatch_store = Arc::clone(store);
            let dispatch_native = Arc::clone(native_child);
            let dispatch_stop = self.cancel.clone();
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
                    move || health.is_eligible(runtime),
                ).await;
                if result.is_err() { failure_cancel.cancel(); }
                result
            });
            self.dispatcher_task = Some(dispatcher_task);
        }).is_some()
    }

    pub(crate) async fn stop(self, result: Result<()>) -> Result<()> {
        let Self { cancel: consumer_cancel, dispatcher_task, replication_task, _stop_on_exit } = self;
        consumer_cancel.cancel();
        // Start the replication deadline immediately, even if a dispatcher
        // still owns a durable operation that must finish on this runtime.
        let dispatcher = async {
            let Some(mut dispatcher_task) = dispatcher_task else { return Ok(()) };
            match tokio::time::timeout(std::time::Duration::from_secs(2), &mut dispatcher_task).await {
                Ok(joined) => joined,
                Err(_) => {
                    tracing::warn!("dispatcher stop pending after 2s; waiting for its actual writer to finish");
                    dispatcher_task.await
                }
            }.map_err(anyhow::Error::from).and_then(std::convert::identity)
        };
        let (dispatcher, replication) = tokio::join!(dispatcher, replication_task.stop());
        let cleanup = crate::runtime_host::with_cleanup(dispatcher, replication, "replication teardown");
        // 预期围栏已在 dispatcher 观察停止信号时处理。剩余的失败不能被
        // 同时发生的 authority 重建掩盖，也不能放弃等待实际的写入者。
        match cleanup {
            Ok(()) => result,
            Err(failure) => crate::runtime_host::with_cleanup(result, Err(failure), "consumer teardown")
                .map_err(crate::runtime_authority::consumer_failure),
        }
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
    let (stopped, replication_stopped) = tokio::sync::oneshot::channel();
    // Only polling replication.stop() can wake this writer. A serial join
    // would leave the dispatcher waiting for the writer it precedes.
    let replication_task = node_sync::ReplicationWorker::start(
        &CancellationToken::new(), &host.stop, move |pass| {
            let _store = store;
            while pass.check().is_ok() { std::thread::park(); }
            stopped.send(()).unwrap();
            panic!("replication failure during shutdown");
        },
    );
    let consumers = RuntimeConsumers {
        dispatcher_task: Some(tokio::spawn(async move {
            dispatch_stop.cancelled().await;
            tokio::time::timeout(std::time::Duration::from_secs(5), replication_stopped).await??;
            anyhow::bail!("dispatcher failed")
        })),
        replication_task,
        _stop_on_exit: cancel.clone().drop_guard(),
        cancel,
    };
    let failure = consumers.stop(Err(anyhow::anyhow!("subject failed"))).await.unwrap_err();
    assert_eq!(failure.root_cause().to_string(), "subject failed");
    let errors = format!("{failure:#}");
    assert!(errors.contains("dispatcher failed"), "{errors}");
    assert!(errors.contains("replication writer panicked"), "{errors}");
    assert!(owner.upgrade().is_none());
    std::fs::remove_dir_all(dir)?;
    host.finish(Ok(()))
}
