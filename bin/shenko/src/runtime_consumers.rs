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

pub(crate) struct RuntimeConsumers {
    cancel: CancellationToken,
    dispatcher_task: Option<tokio::task::JoinHandle<Result<()>>>,
    replication_task: tokio::task::JoinHandle<()>,
    _stop_on_exit: tokio_util::sync::DropGuard,
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn consumers_join_both_writers_after_the_diagnostic_deadlines() {
    let cancel = CancellationToken::new();
    let dispatcher_stop = cancel.clone();
    let replication_stop = cancel.clone();
    let consumers = RuntimeConsumers {
        cancel: cancel.clone(),
        _stop_on_exit: cancel.drop_guard(),
        dispatcher_task: Some(tokio::spawn(async move {
            dispatcher_stop.cancelled().await;
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            anyhow::bail!("dispatcher writer stopped")
        })),
        replication_task: tokio::spawn(async move {
            replication_stop.cancelled().await;
            tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        }),
    };
    let started = tokio::time::Instant::now();
    assert!(consumers.stop().await.unwrap_err().to_string().contains("dispatcher writer stopped"));
    assert!(started.elapsed() >= std::time::Duration::from_secs(6));
}

impl RuntimeConsumers {
    /// Complete ownership transfer before either dispatcher or the subject
    /// can run. An expiry during the pass leaves the UI and ingress alive.
    pub(crate) async fn prepare(
        store: &Arc<shenko_store::Store>, native: &Arc<shenko_subject::NativeChildService>,
        agent: shenko_types::ids::EntityId, live: &shenko_ui::ws::LiveStatus,
        gate: &mut ModelGate, cancel: &CancellationToken,
    ) -> Result<()> {
        loop {
            gate.wait_until_eligible(store, agent, live, cancel).await?;
            if cancel.is_cancelled() { return Ok(()); }
            let store = Arc::clone(store);
            let native = Arc::clone(native);
            let result = tokio::task::spawn_blocking(move || -> Result<()> {
                store.start_subject_dispatcher()?;
                store.settle_subject_memory()?;
                store.reconcile_subject_publications()?;
                native.recover()?;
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
        store: &Arc<shenko_store::Store>, data_dir: &Path, cancel: &CancellationToken,
        runtime: shenko_types::ids::EntityId, agent: shenko_types::ids::EntityId,
    ) -> Result<Option<&'a mut Self>> {
        let Some(consumers) = state.host_stop.start_if_running(|| Self {
            cancel: cancel.clone(), dispatcher_task: None,
            replication_task: node_sync::spawn_runtime(store.clone(), data_dir.to_path_buf(), cancel.clone()),
            _stop_on_exit: cancel.clone().drop_guard(),
        }) else { return Ok(None) };
        // Lifecycle takes ownership before any fallible observation.
        state.consumers = Some(consumers);
        node_sync::open_node(data_dir, store)?.observe_runtime_roles(runtime,
            vec![shenko_node::NodeRole::Replica], Some(agent),
            "replication started; dispatcher recovery and subject startup pending".into(), None)?;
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

    pub(crate) async fn stop(self) -> Result<()> {
        let Self { cancel: consumer_cancel, dispatcher_task, mut replication_task, _stop_on_exit } = self;
        consumer_cancel.cancel();
        // A diagnostic deadline does not end either writer. Keep the actual
        // handles and join both even when the other consumer returned an error.
        let dispatcher = if let Some(mut dispatcher_task) = dispatcher_task {
            match tokio::time::timeout(std::time::Duration::from_secs(2), &mut dispatcher_task).await {
                Ok(joined) => joined,
                Err(_) => {
                    tracing::warn!("dispatcher stop pending after 2s; waiting for its actual writer to finish");
                    dispatcher_task.await
                }
            }.map_err(anyhow::Error::from).and_then(std::convert::identity)
        } else { Ok(()) };
        let replication = match tokio::time::timeout(std::time::Duration::from_secs(2), &mut replication_task).await {
            Ok(joined) => joined,
            Err(_) => {
                tracing::warn!("replication stop pending after 2s; waiting for its actual writer to finish");
                replication_task.await
            }
        }.map_err(anyhow::Error::from);
        match (dispatcher, replication) {
            (Ok(()), result) | (result, Ok(())) => result,
            (Err(error), Err(cleanup)) => Err(error.context(format!("replication teardown also failed: {cleanup:#}"))),
        }
    }
}
