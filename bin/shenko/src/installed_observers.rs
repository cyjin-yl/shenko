//! Shared installation lifecycle for built-in continuity and hygiene units.
//! Each installation owns a separate Cordis fiber, startup barrier and resident.

use std::{borrow::Cow, path::Path, sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64_STD};
use cordis_core::{Context, FiberHandle, Plugin};
use parking_lot::Mutex;
use serde_json::{Value, json};
use shenko_kernel::{Supervisor, plugin::PluginRegistry};
use shenko_node::{Node, UNIT_SCHEMA, UnitDescriptor, UnitExport, UnitKind, UnitPackage, UnitRequest};
use shenko_store::Store;
use shenko_types::{ids::EntityId, object::Digest};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::{continuity_plugins, runtime_hygiene_plugins};

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(super) struct Unit {
    pub unit_id: &'static str,
    pub provides: &'static [&'static str],
    pub summary: &'static str,
    pub default_config: fn() -> Value,
}

impl Unit {
    fn artifact(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&json!({
            "unit_id": self.unit_id,
            "version": VERSION,
            "provides": self.provides,
            "summary": self.summary,
        }))?)
    }

    pub async fn observe(
        &self,
        supervisor: &Supervisor,
        store: &Arc<Store>,
        node: &Arc<Mutex<Node>>,
        observer: Observer,
    ) -> Result<FiberHandle> {
        supervisor.spawn(observer, Watch {
            unit_id: self.unit_id,
            expected_digest: Digest::blake3(&self.artifact()?),
            store: Arc::clone(store),
            node: Arc::clone(node),
            plugins: Arc::clone(&supervisor.plugins),
            shutdown: supervisor.lifecycle.shutdown_token(),
        }).await
    }
}

/// Keep the owner's enable state and portable configuration on upgrade.
/// Only a missing installation starts enabled by default.
pub(super) fn reconcile(
    node: &mut Node, package_root: &Path, units: &[Unit], family: &str,
) -> Result<()> {
    for entry in units {
        let existing = node.current_unit_config(entry.unit_id)?;
        if existing.as_ref().is_some_and(|(current, _)| current.revision == VERSION) {
            continue;
        }
        let enabled = existing.as_ref().is_none_or(|(current, _)| current.enabled);
        let config = existing.map(|(_, config)| config)
            .filter(Value::is_object)
            .unwrap_or_else(entry.default_config);
        let artifact = entry.artifact()?;
        let digest = Digest::blake3(&artifact);
        let export = UnitExport {
            schema: UNIT_SCHEMA,
            root_unit_id: entry.unit_id.to_owned(),
            root_revision: Some(VERSION.to_owned()),
            root_artifact_digest: Some(digest.clone()),
            origin_node: None,
            enabled,
            packages: vec![UnitPackage {
                unit: UnitDescriptor {
                    unit_id: entry.unit_id.to_owned(),
                    kind: UnitKind::Code,
                    revision: VERSION.to_owned(),
                    artifact_digest: digest,
                    provides: entry.provides.iter().map(|s| (*s).to_owned()).collect(),
                    dependencies: Vec::new(),
                    config,
                    applicability: None,
                },
                artifact_base64: B64_STD.encode(&artifact),
                evidence: Vec::new(),
                resolved_dependencies: None,
            }],
        };
        node.handle_unit_request(UnitRequest::Import {
            export,
            package_root: package_root.to_string_lossy().into_owned(),
            enable: Some(enabled),
        }).with_context(|| format!("install {family} unit {}", entry.unit_id))?;
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct Watch {
    unit_id: &'static str,
    expected_digest: Digest,
    store: Arc<Store>,
    node: Arc<Mutex<Node>>,
    plugins: Arc<PluginRegistry>,
    shutdown: CancellationToken,
}

#[derive(Clone, Copy)]
pub(super) enum Observer {
    Continuity,
    Hygiene(EntityId),
}

impl Plugin for Observer {
    type Config = Watch;
    type Input = Watch;
    type PrepareError = std::convert::Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(match self {
            Self::Continuity => "continuity-plugin-installation-observer",
            Self::Hygiene(_) => "runtime-hygiene-installation-observer",
        })
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, watch: &Watch) -> Result<(), Self::ApplyError> {
        observe(ctx, *self, watch.clone()).await.map_err(std::io::Error::other)
    }
}

async fn retire(resident: &mut Option<(Value, FiberHandle)>) -> Result<()> {
    if let Some((_, handle)) = resident.take() {
        handle.dispose().await?;
    }
    Ok(())
}

async fn observe(ctx: Context, observer: Observer, watch: Watch) -> Result<()> {
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
    let (finished_tx, finished_rx) = oneshot::channel::<Result<()>>();
    let unit_id = watch.unit_id;
    let label = move || match observer {
        Observer::Continuity => "continuity plugin observer".to_owned(),
        Observer::Hygiene(_) => format!("runtime hygiene observer {unit_id}"),
    };
    ctx.run(async move {
        let mut ready = Some(ready_tx);
        let mut resident: Option<(Value, FiberHandle)> = None;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut observed_at = None;
        let result: Result<()> = async {
            loop {
                tokio::select! {
                    biased;
                    _ = worker_stop.cancelled() => return Ok(()),
                    _ = watch.shutdown.cancelled() => return Ok(()),
                    _ = tick.tick() => {},
                }
                let node = Arc::clone(&watch.node);
                let observation = tokio::task::spawn_blocking(move || {
                    let node = node.lock();
                    let token = node.change_token()?;
                    if observed_at == Some(token) {
                        return Ok(None);
                    }
                    Ok(Some((token, node.installed_unit_fact(unit_id)?)))
                }).await?;
                let observed = match observation {
                    Err(error) if ready.is_none() && shenko_node::node_contention(&error) => {
                        tick.reset();
                        continue;
                    }
                    other => other?,
                };
                let Some((token, fact)) = observed else { continue; };
                let config = fact.filter(|fact| fact.enabled && fact.revision == VERSION
                    && fact.artifact_digest == watch.expected_digest).map(|fact| fact.descriptor.config);
                if resident.as_ref().map(|(applied, _)| applied) != config.as_ref() {
                    retire(&mut resident).await?;
                    if let Some(config) = config {
                        let handle = match observer {
                            Observer::Continuity => continuity_plugins::spawn_resident(
                                &watch.plugins, &watch.store, unit_id, &config,
                            ).await?,
                            Observer::Hygiene(agent_id) => runtime_hygiene_plugins::spawn_resident(
                                &watch.plugins, &watch.store, agent_id, unit_id, &config,
                            ).await?,
                        };
                        resident = Some((config, handle));
                    }
                }
                observed_at = Some(token);
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Ok(()));
                }
            }
        }.await;
        let result = match (result, retire(&mut resident).await) {
            (Err(error), Err(cleanup)) => Err(error.context(match observer {
                Observer::Continuity => format!("continuity plugin retirement also failed: {cleanup}"),
                Observer::Hygiene(_) => format!("runtime hygiene unit {unit_id} retirement also failed: {cleanup}"),
            })),
            (Err(error), _) => Err(error),
            (Ok(()), cleanup) => cleanup,
        };
        if let (Observer::Hygiene(_), Err(error)) = (observer, &result) {
            runtime_hygiene_plugins::observer_failed(unit_id, error);
        }
        if let Some(ready) = ready {
            let message = match &result {
                Err(error) => format!("{error:#}"),
                Ok(()) => format!("{} stopped during startup", label()),
            };
            let _ = ready.send(Err(anyhow::anyhow!(message)));
        }
        let _ = finished_tx.send(result);
    })?;
    // Cordis disposes in reverse order. Signal stop before its worker join.
    // Hygiene reports a failure in the worker; continuity returns it to Cordis.
    let cleanup_stop = stop.clone();
    if let Err(error) = ctx.effect(move || async move {
        cleanup_stop.cancel();
        let outcome = finished_rx.await;
        if let Observer::Continuity = observer {
            outcome.context("continuity plugin observer lost its outcome")
                .map_err(std::io::Error::other)?.map_err(std::io::Error::other)?;
        }
        Ok::<_, std::io::Error>(())
    }) {
        stop.cancel();
        return Err(error.into());
    }
    ready_rx.await.with_context(|| format!("{} lost startup", label()))?
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_contributions_follow_independent_node_switches() -> Result<()> {
    use shenko_context_policy::{ContributionHost, ContributionRegistry};
    use shenko_exec_host::{conversation_anchor, inflight_tasks_contribution};
    use shenko_memory::recall_contribution;

    let dir = std::env::temp_dir().join(format!("shenko-observers-{}", EntityId::new()));
    std::fs::create_dir(&dir)?;
    let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
    let home = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
        data_dir: dir.clone(), ..Default::default()
    }).prepare(store.ledger.ledger_id())?;
    let agent = crate::runtime_bootstrap::bootstrap_genesis(
        &store, None, &home.manifest, &shenko_seed::ModelProfile::from_env(),
    )?;
    let mut writer = crate::node_sync::open_node(&dir, &store)?;
    let root = dir.join("policy-units");
    continuity_plugins::reconcile_units(&mut writer, &root)?;
    runtime_hygiene_plugins::reconcile_units(&mut writer, &root)?;
    let node = Arc::new(Mutex::new(Node::open(&dir.join("node"))?));
    let supervisor = Supervisor::new(Default::default());
    let registry = Arc::new(ContributionRegistry::new());
    supervisor.publish_services().await?;
    supervisor.spawn(ContributionHost, registry.clone()).await?;
    let continuity = continuity_plugins::spawn_installed_continuity_plugins(
        &supervisor, store.clone(), node.clone(),
    ).await?;
    let hygiene = runtime_hygiene_plugins::spawn_installed_hygiene_plugins(
        &supervisor, store, agent, node,
    ).await?;
    assert_eq!((continuity.len(), hygiene.len()), (2, 3));
    let present = |id: &str| supervisor.hooks.list().iter().any(|(name, _)| name == id);
    let providers = registry.providers();
    assert_eq!(providers.len(), 3);
    assert!(present(conversation_anchor::UNIT_ID) && present(recall_contribution::UNIT_ID));

    for enabled in [false, true] {
        for id in [conversation_anchor::UNIT_ID, inflight_tasks_contribution::UNIT_ID] {
            writer.handle_unit_request(UnitRequest::SetEnabled { unit_id: id.into(), enabled })?;
        }
        let expected = if enabled { 3 } else { 2 };
        tokio::time::timeout(Duration::from_secs(10), async {
            while present(conversation_anchor::UNIT_ID) != enabled || registry.providers().len() != expected
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await?;
        assert!(present(recall_contribution::UNIT_ID));
        assert!(registry.providers().iter().any(|p| p.plugin_id == providers[1].plugin_id));
    }
    for handle in continuity.iter().chain(&hygiene) {
        supervisor.uninstall(handle).await?;
    }
    assert!(registry.providers().is_empty());
    assert!(!present(conversation_anchor::UNIT_ID) && !present(recall_contribution::UNIT_ID));
    supervisor.stop().await?;
    drop(writer);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
