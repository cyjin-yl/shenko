//! Per-request time awareness as a pluggable context contribution.
//!
//! Every input message already carries its own send time, but a step never
//! said what time it is *now*, so the subject could not tell a 90-hour-old
//! group message from a new one. This producer keeps one short, expiring
//! contribution published for the subject's current branch: the host clock
//! reading and how to weigh message age against it. It is appended at the
//! request tail like every contribution, so it never moves the cached
//! history prefix, and it is frozen into the sealed input plan like every
//! other contribution, so replay never re-reads the clock.
//!
//! The same producer publishes a second reading, `perception.inbox-backlog`:
//! how much input is still waiting for the subject under the selector's own
//! eligibility, per source, and how long the oldest has waited. A step only
//! ever sees one bounded page of its inbox; without this reading the subject
//! could not know that thousands of messages were still queued behind it.

use std::{borrow::Cow, convert::Infallible, sync::Arc, time::Duration};

use cordis_core::{Context, InjectSpec, Plugin, Service};
use parking_lot::Mutex;
use shenko_context_policy::contribution::{ContributionPayload, scope_wide};
use shenko_context_policy::{
    ContributionError, ContributionProvider, ContributionRegistry, ContributionScope,
};
use shenko_store::Store;
use shenko_types::ids::EntityId;
use shenko_types::plugin_runtime::{
    ContextContribution, ContributionKind, ContributionLifetime, ContributionSlot,
    ContributionSource,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// How often the reading is republished.
const REFRESH: Duration = Duration::from_secs(30);
/// A published reading is unusable after this long, so a stalled producer
/// yields "no time shown" rather than a stale time presented as current.
const VALID_FOR_MS: i64 = 90_000;

fn clock_plugin_id() -> EntityId {
    EntityId(uuid::Uuid::from_u128(
        0x6d1f0c3e_2b7a_4f58_9c41_8e5a7d2b3c10,
    ))
}

pub struct ClockContributionProvider {
    store: Arc<Store>,
    /// Whose inbox backlog is read; `None` publishes only the time.
    agent_id: Option<EntityId>,
}

impl ClockContributionProvider {
    fn reading(
        &self,
        scope: &ContributionScope,
        key: &str,
        schema: &str,
        text: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<ContextContribution, ContributionError> {
        let provider_error = |reason: String| ContributionError::Provider {
            provider: key.into(),
            reason,
        };
        let bytes =
            ContributionPayload::seal(text).map_err(|error| provider_error(error.to_string()))?;
        let sealed = self
            .store
            .cas
            .seal_object(
                &bytes,
                "application/json",
                "context-contribution",
                schema,
                1,
            )
            .map_err(|error| provider_error(error.to_string()))?;
        let tokens = u64::from(shenko_context_policy::policy::estimate_tokens(text));
        let now_ms = now.timestamp_millis();
        Ok(ContextContribution {
            key: key.into(),
            slot: ContributionSlot::TransientReminder,
            source: self.manifest(),
            scope: scope.clone(),
            input_revision: format!("{schema}:{}", now.format("%Y-%m-%dT%H:%M")),
            lifetime: ContributionLifetime::ExpiresAtMillis {
                expires_at_ms: now_ms + VALID_FOR_MS,
            },
            required: false,
            budget_tokens: tokens,
            tokens,
            data: sealed.object,
            prepared_at_ms: now_ms,
        })
    }
}

impl ContributionProvider for ClockContributionProvider {
    fn manifest(&self) -> ContributionSource {
        ContributionSource {
            plugin_id: clock_plugin_id(),
            plugin_version: env!("CARGO_PKG_VERSION").into(),
            artifact_digest: None,
            kind: ContributionKind::Perception,
        }
    }

    fn prepare(
        &self,
        scope: &ContributionScope,
    ) -> Result<Vec<ContextContribution>, ContributionError> {
        let now = chrono::Utc::now();
        let mut batch = vec![self.reading(
            scope,
            "perception.time-awareness",
            "time-awareness",
            &shenko_subject::time_awareness_text(now),
            now,
        )?];
        // The backlog is a second, independent reading: failing to count it
        // must not take the time away too, and it is then simply absent
        // rather than stale.
        if let Some(agent_id) = self.agent_id {
            match self.store.pending_inbox_summary(agent_id) {
                Ok(waiting) => batch.push(self.reading(
                    scope,
                    "perception.inbox-backlog",
                    "inbox-backlog",
                    &shenko_subject::inbox_backlog_text(now, &waiting),
                    now,
                )?),
                Err(error) => tracing::warn!(%error, "inbox backlog reading skipped"),
            }
        }
        Ok(batch)
    }
}

pub struct ClockContributionConfig {
    pub store: Arc<Store>,
    pub agent_id: EntityId,
}

#[derive(Default)]
struct RuntimeState {
    closed: bool,
    scope: Option<ContributionScope>,
    worker: Option<JoinHandle<()>>,
}

pub struct ClockContributionRuntime {
    store: Arc<Store>,
    agent_id: EntityId,
    provider: Arc<ClockContributionProvider>,
    registry: Arc<ContributionRegistry>,
    registration: EntityId,
    stop: CancellationToken,
    state: Mutex<RuntimeState>,
}

impl Service for ClockContributionRuntime {
    const NAME: &'static str = "shenko/time-awareness-contribution";
}

impl ClockContributionRuntime {
    fn publish_current(&self) -> anyhow::Result<()> {
        let mut state = self.state.lock();
        if state.closed {
            return Ok(());
        }
        let (head, _) = self.store.load_subject(self.agent_id)?;
        self.publish_for(&mut state, scope_wide(EntityId(head.branch_id.0)))
    }

    fn publish_for(
        &self,
        state: &mut RuntimeState,
        scope: ContributionScope,
    ) -> anyhow::Result<()> {
        // A recovery fork moves the subject to a new branch: withdraw the
        // reading from the branch it left so nothing collects it there.
        if let Some(previous) = state.scope.as_ref().filter(|previous| **previous != scope) {
            let ticket = self
                .registry
                .begin_publication(self.registration, previous)?;
            self.registry.publish(ticket, Vec::new())?;
        }
        let ticket = self.registry.begin_publication(self.registration, &scope)?;
        let batch = self.provider.prepare(&scope)?;
        self.registry.publish(ticket, batch)?;
        state.scope = Some(scope);
        Ok(())
    }

    async fn run(&self) {
        let mut tick = tokio::time::interval(REFRESH);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! { biased;
                _ = self.stop.cancelled() => return,
                _ = tick.tick() => {
                    // A failed refresh only lets the last reading expire;
                    // the subject then sees no time rather than a wrong one.
                    if let Err(error) = self.publish_current() {
                        tracing::warn!(error = %format!("{error:#}"), "time awareness contribution was not refreshed");
                    }
                }
            }
        }
    }

    async fn close(&self) {
        self.stop.cancel();
        let worker = {
            let mut state = self.state.lock();
            state.closed = true;
            state.worker.take()
        };
        if let Some(worker) = worker {
            let _ = worker.await;
        }
        self.registry.unregister(self.registration);
    }
}

pub struct ClockContributionPlugin;

impl Plugin for ClockContributionPlugin {
    type Config = ClockContributionConfig;
    type Input = ClockContributionConfig;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("shenko-time-awareness")
    }

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(ContributionRegistry::NAME)
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, config: &Self::Input) -> Result<(), Self::ApplyError> {
        let registry = ctx
            .try_service::<ContributionRegistry>()
            .map_err(std::io::Error::other)?;
        let provider = Arc::new(ClockContributionProvider {
            store: config.store.clone(),
            agent_id: Some(config.agent_id),
        });
        let registration = registry.register(provider.clone());
        let runtime = Arc::new(ClockContributionRuntime {
            store: config.store.clone(),
            agent_id: config.agent_id,
            provider,
            registry: registry.clone(),
            registration,
            stop: CancellationToken::new(),
            state: Mutex::new(RuntimeState::default()),
        });
        let cleanup = runtime.clone();
        if let Err(error) = ctx.effect(move || async move { cleanup.close().await }) {
            registry.unregister(registration);
            return Err(std::io::Error::other(error));
        }
        runtime.publish_current().map_err(std::io::Error::other)?;
        let runner = runtime.clone();
        let mut state = runtime.state.lock();
        if state.closed {
            return Err(std::io::Error::other(
                "time awareness contribution closed during setup",
            ));
        }
        state.worker = Some(tokio::spawn(async move { runner.run().await }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Removes the test's Store and CAS directories, also when it panics.
    struct TempRoot(std::path::PathBuf);

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn runtime() -> (TempRoot, ClockContributionRuntime) {
        let root = std::env::temp_dir().join(format!("shenko-time-awareness-{}", EntityId::new()));
        std::fs::create_dir_all(&root).unwrap();
        let guard = TempRoot(root.clone());
        let store = Arc::new(Store::open(root.join("store.db"), root.join("cas")).unwrap());
        let provider = Arc::new(ClockContributionProvider {
            store: store.clone(),
            agent_id: None,
        });
        let registry = Arc::new(ContributionRegistry::new());
        let registration = registry.register(provider.clone());
        (
            guard,
            ClockContributionRuntime {
                store,
                agent_id: EntityId::new(),
                provider,
                registry,
                registration,
                stop: CancellationToken::new(),
                state: Mutex::new(RuntimeState::default()),
            },
        )
    }

    #[test]
    fn published_reading_reaches_the_request_scope_and_expires_without_failing_collection() {
        let (_root, runtime) = runtime();
        let scope = scope_wide(EntityId::new());
        runtime
            .publish_for(&mut runtime.state.lock(), scope.clone())
            .unwrap();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let plan = runtime.registry.collect(&scope, now_ms);
        assert_eq!(plan.contributions.len(), 1);
        let bytes = runtime
            .store
            .cas
            .read_object(&plan.contributions[0].data.digest)
            .unwrap();
        assert!(
            ContributionPayload::read(&bytes)
                .unwrap()
                .starts_with("[时间感知] 现在是 ")
        );
        // A producer that stopped refreshing leaves no time, never an old one.
        let stale = runtime
            .registry
            .collect(&scope, now_ms + VALID_FOR_MS + 1_000);
        assert!(stale.contributions.is_empty() && stale.missing_required.is_empty());
        assert!(
            stale.omitted[0].reason.starts_with("expired:"),
            "{:?}",
            stale.omitted
        );
    }

    #[test]
    fn a_branch_switch_withdraws_the_reading_from_the_branch_left_behind() {
        let (_root, runtime) = runtime();
        let (old, new) = (scope_wide(EntityId::new()), scope_wide(EntityId::new()));
        runtime
            .publish_for(&mut runtime.state.lock(), old.clone())
            .unwrap();
        runtime
            .publish_for(&mut runtime.state.lock(), new.clone())
            .unwrap();
        let now_ms = chrono::Utc::now().timestamp_millis();
        assert!(
            runtime
                .registry
                .collect(&old, now_ms)
                .contributions
                .is_empty()
        );
        assert_eq!(
            runtime.registry.collect(&new, now_ms).contributions.len(),
            1
        );
    }
}
