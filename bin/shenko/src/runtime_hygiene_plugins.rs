//! Node-unit-backed pluggable runtime hygiene perception plugins:
//!
//! * `perception.inflight-tasks` — surfaces currently active background tasks
//!   (`task_id`, `kind`, `state`, `elapsed`) via `ContributionRegistry`.
//! * `perception.publication-hygiene` — surfaces recent E1-confirmed outbound
//!   publications and unreconciled `Unknown` outbound sends via
//!   `ContributionRegistry`.
//!
//! Each unit is governed by the Node installation authority (K7/K8): enabling,
//! disabling, or updating its JSON configuration takes effect live without
//! restarting the runtime or modifying `shenko-subject`.

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64_STD};
use cordis_core::{Context, FiberHandle, Plugin};
use parking_lot::Mutex;
use serde_json::{Value, json};
use shenko_exec_host::inflight_tasks_contribution::{
    InFlightTasksConfig, InFlightTasksContributionPlugin, InFlightTasksPluginConfig,
    UNIT_ID as INFLIGHT_TASKS_UNIT_ID,
};
use shenko_exec_host::publication_hygiene_contribution::{
    PublicationHygieneConfig, PublicationHygieneContributionPlugin, PublicationHygienePluginConfig,
    UNIT_ID as PUBLICATION_HYGIENE_UNIT_ID,
};
use shenko_kernel::Supervisor;
use shenko_kernel::plugin::PluginRegistry;
use shenko_node::{
    Node, UNIT_SCHEMA, UnitDescriptor, UnitExport, UnitKind, UnitPackage, UnitRequest,
};
use shenko_store::Store;
use shenko_types::ids::EntityId;
use shenko_types::object::Digest;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

struct HygieneEntry {
    unit_id: &'static str,
    version: &'static str,
    provides: &'static [&'static str],
    summary: &'static str,
    default_config: fn() -> Value,
}

fn catalog() -> [HygieneEntry; 2] {
    [
        HygieneEntry {
            unit_id: INFLIGHT_TASKS_UNIT_ID,
            version: env!("CARGO_PKG_VERSION"),
            provides: &["perception.inflight-tasks"],
            summary: "Surfaces concise factual status (task_id, kind, state, elapsed) of currently running background tasks via ContributionRegistry.",
            default_config: InFlightTasksConfig::default_config,
        },
        HygieneEntry {
            unit_id: PUBLICATION_HYGIENE_UNIT_ID,
            version: env!("CARGO_PKG_VERSION"),
            provides: &["perception.publication-hygiene"],
            summary: "Surfaces bounded E1-confirmed outbound publication receipts and separates unreconciled Unknown sends via ContributionRegistry.",
            default_config: PublicationHygieneConfig::default_config,
        },
    ]
}

fn manifest_doc(entry: &HygieneEntry) -> Value {
    json!({
        "unit_id": entry.unit_id,
        "version": entry.version,
        "provides": entry.provides,
        "summary": entry.summary,
    })
}

/// Ensure each built-in runtime hygiene perception plugin has a Node
/// installation record at the compiled version. Existing records preserve their
/// owner-chosen enabled state and configuration; absent records install enabled
/// by default.
pub fn reconcile_units(node: &mut Node, package_root: &Path) -> Result<()> {
    let exports = node.export_installation_units()?;
    for entry in catalog() {
        let existing = exports
            .iter()
            .find(|export| export.root_unit_id == entry.unit_id);
        let revision = existing
            .and_then(|export| export.root_revision.as_deref())
            .unwrap_or("");
        if existing.is_some() && revision == entry.version {
            continue;
        }
        let enabled = existing.is_none_or(|export| export.enabled);
        let config = existing
            .and_then(|export| export.packages.first())
            .map(|package| package.unit.config.clone())
            .filter(|value| value.is_object())
            .unwrap_or_else(|| (entry.default_config)());
        let artifact = serde_json::to_vec(&manifest_doc(&entry))?;
        let digest = Digest::blake3(&artifact);
        let export = UnitExport {
            schema: UNIT_SCHEMA,
            root_unit_id: entry.unit_id.to_string(),
            root_revision: Some(entry.version.to_string()),
            root_artifact_digest: Some(digest.clone()),
            origin_node: None,
            enabled,
            packages: vec![UnitPackage {
                unit: UnitDescriptor {
                    unit_id: entry.unit_id.to_string(),
                    kind: UnitKind::Code,
                    revision: entry.version.to_string(),
                    artifact_digest: digest,
                    provides: entry.provides.iter().map(|s| (*s).to_string()).collect(),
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
        })
        .with_context(|| format!("install runtime hygiene unit {}", entry.unit_id))?;
    }
    Ok(())
}

#[derive(Clone)]
struct HygieneWatch {
    unit_id: &'static str,
    version: &'static str,
    expected_digest: Digest,
    store: Arc<Store>,
    agent_id: EntityId,
    node: Arc<Mutex<Node>>,
    plugins: Arc<PluginRegistry>,
    shutdown: CancellationToken,
}

/// Observe each built-in runtime hygiene perception plugin against its Node
/// installation record for the lifetime of this runtime.
pub async fn spawn_installed_hygiene_plugins(
    supervisor: &Supervisor,
    store: Arc<Store>,
    agent_id: EntityId,
    node: Arc<Mutex<Node>>,
) -> Result<Vec<FiberHandle>> {
    let mut handles = Vec::new();
    for entry in catalog() {
        let expected_digest = Digest::blake3(&serde_json::to_vec(&manifest_doc(&entry))?);
        handles.push(
            supervisor
                .spawn(
                    InstalledHygieneObserver,
                    HygieneWatch {
                        unit_id: entry.unit_id,
                        version: entry.version,
                        expected_digest,
                        store: Arc::clone(&store),
                        agent_id,
                        node: Arc::clone(&node),
                        plugins: Arc::clone(&supervisor.plugins),
                        shutdown: supervisor.lifecycle.shutdown_token(),
                    },
                )
                .await?,
        );
        tracing::info!(unit_id = entry.unit_id, "runtime hygiene plugin observer started");
    }
    Ok(handles)
}

struct InstalledHygieneObserver;

impl Plugin for InstalledHygieneObserver {
    type Config = HygieneWatch;
    type Input = HygieneWatch;
    type PrepareError = std::convert::Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("runtime-hygiene-installation-observer")
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, watch: &Self::Input) -> Result<(), Self::ApplyError> {
        watch_hygiene_unit(ctx, watch.clone())
            .await
            .map_err(std::io::Error::other)
    }
}

async fn retire(resident: &mut Option<(Value, FiberHandle)>) -> Result<()> {
    if let Some((_, handle)) = resident.take() {
        handle.dispose().await?;
    }
    Ok(())
}

async fn spawn_resident(watch: &HygieneWatch, config: &Value) -> Result<FiberHandle> {
    match watch.unit_id {
        INFLIGHT_TASKS_UNIT_ID => {
            let parsed = InFlightTasksConfig::config_from_json(config)
                .map_err(anyhow::Error::msg)?;
            Ok(watch
                .plugins
                .spawn(
                    InFlightTasksContributionPlugin,
                    InFlightTasksPluginConfig {
                        store: Arc::clone(&watch.store),
                        agent_id: watch.agent_id,
                        config: parsed,
                    },
                )
                .await?)
        }
        PUBLICATION_HYGIENE_UNIT_ID => {
            let parsed = PublicationHygieneConfig::config_from_json(config)
                .map_err(anyhow::Error::msg)?;
            Ok(watch
                .plugins
                .spawn(
                    PublicationHygieneContributionPlugin,
                    PublicationHygienePluginConfig {
                        store: Arc::clone(&watch.store),
                        agent_id: watch.agent_id,
                        config: parsed,
                    },
                )
                .await?)
        }
        other => anyhow::bail!("unknown runtime hygiene unit {other}"),
    }
}

async fn watch_hygiene_unit(ctx: Context, watch: HygieneWatch) -> Result<()> {
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
    let (finished_tx, finished_rx) = oneshot::channel::<Result<()>>();
    let unit_label = watch.unit_id;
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
                let unit_id = watch.unit_id.to_string();
                let observation = tokio::task::spawn_blocking(move || {
                    let node = node.lock();
                    let token = node.change_token()?;
                    if observed_at == Some(token) {
                        return Ok(None);
                    }
                    Ok(Some((token, node.installed_unit_fact(&unit_id)?)))
                })
                .await?;
                let observed = match observation {
                    Err(error) if ready.is_none() && shenko_node::node_contention(&error) => {
                        tick.reset();
                        continue;
                    }
                    result => result?,
                };
                let Some((token, fact)) = observed else {
                    continue;
                };
                let current = fact.filter(|fact| {
                    fact.enabled
                        && fact.revision == watch.version
                        && fact.artifact_digest == watch.expected_digest
                });
                match current {
                    None => retire(&mut resident).await?,
                    Some(fact) => {
                        let config = fact.descriptor.config;
                        if resident.as_ref().is_none_or(|(applied, _)| applied != &config) {
                            retire(&mut resident).await?;
                            let handle = spawn_resident(&watch, &config).await?;
                            resident = Some((config, handle));
                        }
                    }
                }
                observed_at = Some(token);
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Ok(()));
                }
            }
        }
        .await;
        let cleanup = retire(&mut resident).await;
        let result = match (result, cleanup) {
            (Err(error), Err(cleanup)) => Err(error.context(format!(
                "runtime hygiene unit {unit_label} retirement also failed: {cleanup}"
            ))),
            (Err(error), _) => Err(error),
            (Ok(()), cleanup) => cleanup,
        };
        if let Err(error) = &result {
            tracing::warn!(unit_id = unit_label, error = %format!("{error:#}"), "runtime hygiene observer failed");
        }
        if let Some(ready) = ready {
            let message = match &result {
                Err(error) => format!("{error:#}"),
                Ok(()) => format!("runtime hygiene observer {unit_label} stopped during startup"),
            };
            let _ = ready.send(Err(anyhow::anyhow!(message)));
        }
        let _ = finished_tx.send(result);
    })?;
    let cleanup_stop = stop.clone();
    if let Err(error) = ctx.effect(move || async move {
        cleanup_stop.cancel();
        let _ = finished_rx.await;
    }) {
        stop.cancel();
        return Err(error.into());
    }
    ready_rx
        .await
        .with_context(|| format!("runtime hygiene observer {unit_label} lost startup"))?
}
