//! Refresh a branch-scoped reading when the Store advances or its producer's
//! refresh interval expires. Each registration owns its own worker and clock.

use std::{io, sync::Arc, time::Duration};

use cordis_core::Context;
use shenko_context_policy::{ContributionError, ContributionProvider, ContributionRegistry, ContributionScope};
use shenko_context_policy::contribution::scope_wide;
use shenko_store::Store;
use shenko_types::{ids::EntityId, plugin_runtime::ContextContribution};
use tokio::{sync::oneshot, task::JoinHandle};
use tokio_util::sync::CancellationToken;

/// The producer returns its batch and the delay before the same commit needs
/// another reading. None means wait for a new commit, still checking each tick.
pub(crate) fn start(
    ctx: Context,
    label: &'static str,
    store: Arc<Store>,
    agent_id: EntityId,
    interval_ms: u64,
    provider: Arc<dyn ContributionProvider>,
    prepare: impl Fn(&ContributionScope) -> Result<(Vec<ContextContribution>, Option<i64>), ContributionError>
        + Send + 'static,
) -> io::Result<()> {
    let registry = ctx.try_service::<ContributionRegistry>().map_err(io::Error::other)?;
    let registration = registry.register(provider);
    let stop = CancellationToken::new();
    // Disposal may start during the initial reading. Wait for the worker
    // handoff (or a failed start) before withdrawing the registration.
    let (started, worker) = oneshot::channel::<JoinHandle<()>>();
    let cancel = stop.clone();
    let cleanup = Arc::clone(&registry);
    if let Err(error) = ctx.effect(move || async move {
        cancel.cancel();
        if let Ok(worker) = worker.await {
            let _ = worker.await;
        }
        cleanup.unregister(registration);
    }) {
        registry.unregister(registration);
        return Err(io::Error::other(error));
    }

    let mut previous: Option<ContributionScope> = None;
    let mut last_commit = None;
    let mut published_at = 0;
    let mut refresh_after: Option<i64> = None;
    let publisher = Arc::clone(&registry);
    let mut refresh = move || -> anyhow::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        let commit = store.current_commit_seq()?;
        let age = now.saturating_sub(published_at);
        if last_commit == Some(commit) && refresh_after.is_none_or(|delay| age < delay) {
            return Ok(());
        }
        let (head, _) = store.load_subject(agent_id)?;
        let scope = scope_wide(EntityId(head.branch_id.0));
        if let Some(old) = previous.as_ref().filter(|old| **old != scope) {
            let ticket = publisher.begin_publication(registration, old)?;
            publisher.publish(ticket, Vec::new())?;
        }
        let ticket = publisher.begin_publication(registration, &scope)?;
        let (batch, delay) = prepare(&scope)?;
        publisher.publish(ticket, batch)?;
        // A failed publication must not advance the successful reading.
        previous = Some(scope);
        last_commit = Some(commit);
        published_at = now;
        refresh_after = delay;
        Ok(())
    };

    let closed = || io::Error::other(format!("{label} contribution closed during setup"));
    if stop.is_cancelled() {
        return Err(closed());
    }
    if let Err(error) = refresh() {
        tracing::debug!(error = %format!("{error:#}"), "{label} contribution starts without an initial reading");
    }
    if stop.is_cancelled() {
        return Err(closed());
    }
    let handle = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(interval_ms));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                _ = tick.tick() => {
                    if let Err(error) = refresh() {
                        tracing::debug!(%agent_id, error = %format!("{error:#}"), "{label} contribution refresh skipped");
                    }
                }
            }
        }
    });
    if let Err(handle) = started.send(handle) {
        handle.abort();
        registry.unregister(registration);
        return Err(closed());
    }
    Ok(())
}
