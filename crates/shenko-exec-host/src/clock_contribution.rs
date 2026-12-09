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

use std::{borrow::Cow, convert::Infallible, sync::Arc, time::Duration};

use cordis_core::{Context, InjectSpec, Plugin, Service};
use parking_lot::Mutex;
use shenko_context_policy::contribution::{ContributionPayload, scope_wide};
use shenko_context_policy::{ContributionError, ContributionProvider, ContributionRegistry, ContributionScope};
use shenko_store::Store;
use shenko_types::ids::EntityId;
use shenko_types::plugin_runtime::{
    ContextContribution, ContributionKind, ContributionLifetime, ContributionSlot, ContributionSource,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// How often the reading is republished.
const REFRESH: Duration = Duration::from_secs(30);
/// A published reading is unusable after this long, so a stalled producer
/// yields "no time shown" rather than a stale time presented as current.
const VALID_FOR_MS: i64 = 90_000;

fn clock_plugin_id() -> EntityId {
    "6d1f0c3e-2b7a-4f58-9c41-8e5a7d2b3c10".parse().expect("fixed clock contribution UUID")
}

/// The model-facing text for one reading.
pub fn time_awareness_text(now: chrono::DateTime<chrono::Utc>) -> String {
    let local = now.with_timezone(&chrono::Local);
    format!(
        "[时间感知] 现在是 {utc}（UTC），本机时区 {local}。本条每分钟刷新。\n\
         每条输入前的发送/接收时间是那条消息发出的时刻，不是现在：与现在相差数小时的消息已经过去了，\
         先判断对方是否还在等你，不要把旧消息当成刚收到的新消息来回答；只剩闲聊价值的过期群消息可以直接处置为 ignored 并写明“已过期”。\n\
         你写过的 review_after、due_at 早于现在的，已经到期。",
        utc = now.format("%Y-%m-%d %H:%M"),
        local = local.format("%Y-%m-%d %H:%M %:z"),
    )
}

pub struct ClockContributionProvider {
    store: Arc<Store>,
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

    fn prepare(&self, scope: &ContributionScope) -> Result<Vec<ContextContribution>, ContributionError> {
        let now = chrono::Utc::now();
        let text = time_awareness_text(now);
        let provider_error = |reason: String| ContributionError::Provider {
            provider: "perception.time-awareness".into(),
            reason,
        };
        let bytes = ContributionPayload::seal(text.as_str()).map_err(|error| provider_error(error.to_string()))?;
        let sealed = self
            .store
            .cas
            .seal_object(&bytes, "application/json", "context-contribution", "time-awareness", 1)
            .map_err(|error| provider_error(error.to_string()))?;
        let tokens = (text.chars().count() as u64).div_ceil(2);
        let now_ms = now.timestamp_millis();
        Ok(vec![ContextContribution {
            key: "perception.time-awareness".into(),
            slot: ContributionSlot::TransientReminder,
            source: self.manifest(),
            scope: scope.clone(),
            input_revision: format!("clock:{}", now.format("%Y-%m-%dT%H:%M")),
            lifetime: ContributionLifetime::ExpiresAtMillis { expires_at_ms: now_ms + VALID_FOR_MS },
            required: false,
            budget_tokens: tokens,
            tokens,
            data: sealed.object,
            prepared_at_ms: now_ms,
        }])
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
        let scope = scope_wide(EntityId(head.branch_id.0));
        // A recovery fork moves the subject to a new branch: withdraw the
        // reading from the branch it left so nothing collects it there.
        if let Some(previous) = state.scope.as_ref().filter(|previous| **previous != scope) {
            let ticket = self.registry.begin_publication(self.registration, previous)?;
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
        let registry = ctx.try_service::<ContributionRegistry>().map_err(std::io::Error::other)?;
        let provider = Arc::new(ClockContributionProvider { store: config.store.clone() });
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
            return Err(std::io::Error::other("time awareness contribution closed during setup"));
        }
        state.worker = Some(tokio::spawn(async move { runner.run().await }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_names_the_current_minute_and_how_to_weigh_age() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-05T18:14:30Z").unwrap().to_utc();
        let text = time_awareness_text(now);
        assert!(text.contains("2026-12-05 18:14（UTC）"), "{text}");
        assert!(text.contains("不是现在"), "{text}");
    }
}
