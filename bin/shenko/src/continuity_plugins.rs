//! Node-unit-backed pluggable continuity plugins (`context.collect` handlers).
//!
//! Conversation-anchor retention (`continuity.conversation-anchor`) and recent
//! memory recall (`continuity.recent-memory-recall`) are independent,
//! installable, configurable, disableable Cordis plugins governed by the same
//! Node installation authority as context compaction strategies (K7/K8).
//! Replacing, reconfiguring or disabling either unit takes effect live without
//! touching `shenko-subject` or restarting the runtime.

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64_STD};
use cordis_core::{Context, FiberHandle, Plugin};
use parking_lot::Mutex;
use serde_json::{Value, json};
use shenko_exec_host::conversation_anchor::{
    ConversationAnchorConfig, ConversationAnchorPlugin, ConversationAnchorPluginConfig,
    UNIT_ID as CONVERSATION_ANCHOR_UNIT_ID,
};
use shenko_kernel::Supervisor;
use shenko_kernel::plugin::PluginRegistry;
use shenko_memory::recall_contribution::{
    MemoryRecallConfig, MemoryRecallContributionPlugin, MemoryRecallPluginConfig,
    UNIT_ID as RECENT_MEMORY_RECALL_UNIT_ID,
};
use shenko_node::{
    Node, UnitDescriptor, UnitExport, UnitKind, UnitPackage, UnitRequest, UNIT_SCHEMA,
};
use shenko_store::Store;
use shenko_types::object::Digest;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

struct ContinuityEntry {
    unit_id: &'static str,
    version: &'static str,
    provides: &'static [&'static str],
    summary: &'static str,
    default_config: fn() -> Value,
}

fn catalog() -> [ContinuityEntry; 2] {
    [
        ContinuityEntry {
            unit_id: CONVERSATION_ANCHOR_UNIT_ID,
            version: env!("CARGO_PKG_VERSION"),
            provides: &["context.collect.conversation-anchor"],
            summary: "Surfaces a bounded excerpt of the active conversation's recent compacted turns via context.collect.",
            default_config: ConversationAnchorConfig::default_config,
        },
        ContinuityEntry {
            unit_id: RECENT_MEMORY_RECALL_UNIT_ID,
            version: env!("CARGO_PKG_VERSION"),
            provides: &["context.collect.recent-memory-recall"],
            summary: "Surfaces a bounded index of recent live memory entries, lightweight recall hits and committed MEMORY.md preview via context.collect.",
            default_config: MemoryRecallConfig::default_config,
        },
    ]
}

fn manifest_doc(entry: &ContinuityEntry) -> Value {
    json!({
        "unit_id": entry.unit_id,
        "version": entry.version,
        "provides": entry.provides,
        "summary": entry.summary,
    })
}

/// Ensure each built-in continuity plugin has a Node installation record at
/// the compiled version. Existing records keep their owner-chosen enabled
/// state and configuration document; absent records install enabled by default.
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
        let enabled = existing.map_or(true, |export| export.enabled);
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
        .with_context(|| format!("install continuity unit {}", entry.unit_id))?;
    }
    Ok(())
}

#[derive(Clone)]
struct ContinuityWatch {
    unit_id: String,
    version: String,
    expected_digest: Digest,
    store: Arc<Store>,
    node: Arc<Mutex<Node>>,
    plugins: Arc<PluginRegistry>,
    shutdown: CancellationToken,
}

/// Spawn live installation observers for every built-in continuity plugin.
/// Initial reconciliation completes before returning so the first subject step
/// sees the installed `context.collect` handlers immediately.
pub async fn spawn_installed_continuity_plugins(
    supervisor: &Supervisor,
    store: Arc<Store>,
    node: Arc<Mutex<Node>>,
) -> Result<Vec<FiberHandle>> {
    let mut handles = Vec::new();
    for entry in catalog() {
        let expected_digest = Digest::blake3(&serde_json::to_vec(&manifest_doc(&entry))?);
        handles.push(
            supervisor
                .spawn(
                    ContinuityObserverPlugin,
                    ContinuityWatch {
                        unit_id: entry.unit_id.to_string(),
                        version: entry.version.to_string(),
                        expected_digest,
                        store: Arc::clone(&store),
                        node: Arc::clone(&node),
                        plugins: supervisor.plugins.clone(),
                        shutdown: supervisor.lifecycle.shutdown_token(),
                    },
                )
                .await?,
        );
        tracing::info!(unit_id = entry.unit_id, "continuity context.collect plugin observer started");
    }
    Ok(handles)
}

struct ContinuityObserverPlugin;

impl Plugin for ContinuityObserverPlugin {
    type Config = ContinuityWatch;
    type Input = ContinuityWatch;
    type PrepareError = std::convert::Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("continuity-plugin-installation-observer")
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, watch: &Self::Input) -> Result<(), Self::ApplyError> {
        watch_continuity_unit(ctx, watch.clone())
            .await
            .map_err(std::io::Error::other)
    }
}

async fn watch_continuity_unit(ctx: Context, watch: ContinuityWatch) -> Result<()> {
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
    let (finished_tx, finished_rx) = oneshot::channel::<Result<()>>();
    ctx.run(async move {
        let mut ready = Some(ready_tx);
        let mut resident: Option<(Value, FiberHandle)> = None;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut observed_at = None;
        let result: Result<()> = async {
            loop {
                tokio::select! { biased;
                    _ = worker_stop.cancelled() => return Ok(()),
                    _ = watch.shutdown.cancelled() => return Ok(()),
                    _ = tick.tick() => {},
                }
                let node = Arc::clone(&watch.node);
                let unit_id = watch.unit_id.clone();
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
                    other => other?,
                };
                let Some((token, fact)) = observed else { continue; };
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
            (Err(error), Err(cleanup)) => {
                Err(error.context(format!("continuity plugin retirement also failed: {cleanup}")))
            }
            (Err(error), _) => Err(error),
            (Ok(()), cleanup) => cleanup,
        };
        if let Some(ready) = ready {
            let message = match &result {
                Err(error) => format!("{error:#}"),
                Ok(()) => "continuity plugin observer stopped during startup".into(),
            };
            let _ = ready.send(Err(anyhow::anyhow!(message)));
        }
        let _ = finished_tx.send(result);
    })?;
    let cleanup_stop = stop.clone();
    if let Err(error) = ctx.effect(move || async move {
        cleanup_stop.cancel();
        finished_rx
            .await
            .context("continuity plugin observer lost its outcome")
            .map_err(std::io::Error::other)?
            .map_err(std::io::Error::other)
    }) {
        stop.cancel();
        return Err(error.into());
    }
    ready_rx
        .await
        .context("continuity plugin observer lost startup")?
}

async fn retire(resident: &mut Option<(Value, FiberHandle)>) -> Result<()> {
    if let Some((_, handle)) = resident.take() {
        handle.dispose().await?;
    }
    Ok(())
}

async fn spawn_resident(watch: &ContinuityWatch, config: &Value) -> Result<FiberHandle> {
    match watch.unit_id.as_str() {
        CONVERSATION_ANCHOR_UNIT_ID => {
            let parsed = ConversationAnchorConfig::config_from_json(config)
                .map_err(|e| anyhow::anyhow!("{} invalid config: {e}", watch.unit_id))?;
            Ok(watch
                .plugins
                .spawn(
                    ConversationAnchorPlugin,
                    ConversationAnchorPluginConfig {
                        store: Arc::clone(&watch.store),
                        config: parsed,
                    },
                )
                .await?)
        }
        RECENT_MEMORY_RECALL_UNIT_ID => {
            let parsed = MemoryRecallConfig::config_from_json(config)
                .map_err(|e| anyhow::anyhow!("{} invalid config: {e}", watch.unit_id))?;
            Ok(watch
                .plugins
                .spawn(
                    MemoryRecallContributionPlugin,
                    MemoryRecallPluginConfig {
                        store: Arc::clone(&watch.store),
                        config: parsed,
                    },
                )
                .await?)
        }
        other => anyhow::bail!("unknown continuity unit {other}"),
    }
}
