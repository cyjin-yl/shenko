//! Node-unit-backed pluggable continuity plugins (`context.collect` handlers).
//!
//! Conversation-anchor retention (`continuity.conversation-anchor`) and recent
//! memory recall (`continuity.recent-memory-recall`) are independent,
//! installable, configurable, disableable Cordis plugins governed by the same
//! Node installation authority as context compaction strategies (K7/K8).
//! Replacing, reconfiguring or disabling either unit takes effect live without
//! touching `shenko-subject` or restarting the runtime.

use std::{path::Path, sync::Arc};

use anyhow::Result;
use cordis_core::FiberHandle;
use parking_lot::Mutex;
use serde_json::Value;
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
use shenko_node::Node;
use shenko_store::Store;

use crate::installed_observers::{self, Observer, Unit};

const UNITS: &[Unit] = &[
    Unit {
        unit_id: CONVERSATION_ANCHOR_UNIT_ID,
        provides: &["context.collect.conversation-anchor"],
        summary: "Surfaces a bounded excerpt of the active conversation's recent compacted turns via context.collect.",
        default_config: ConversationAnchorConfig::default_config,
    },
    Unit {
        unit_id: RECENT_MEMORY_RECALL_UNIT_ID,
        provides: &["context.collect.recent-memory-recall"],
        summary: "Surfaces a bounded index of recent live memory entries, lightweight recall hits and committed MEMORY.md preview via context.collect.",
        default_config: MemoryRecallConfig::default_config,
    },
];

pub fn reconcile_units(node: &mut Node, package_root: &Path) -> Result<()> {
    installed_observers::reconcile(node, package_root, UNITS, "continuity")
}

pub async fn spawn_installed_continuity_plugins(
    supervisor: &Supervisor,
    store: Arc<Store>,
    node: Arc<Mutex<Node>>,
) -> Result<Vec<FiberHandle>> {
    let mut handles = Vec::new();
    for entry in UNITS {
        handles.push(entry.observe(supervisor, &store, &node, Observer::Continuity).await?);
        tracing::info!(unit_id = entry.unit_id, "continuity context.collect plugin observer started");
    }
    Ok(handles)
}

pub(super) async fn spawn_resident(
    plugins: &PluginRegistry,
    store: &Arc<Store>,
    unit_id: &str,
    config: &Value,
) -> Result<FiberHandle> {
    match unit_id {
        CONVERSATION_ANCHOR_UNIT_ID => {
            let parsed = ConversationAnchorConfig::config_from_json(config)
                .map_err(|e| anyhow::anyhow!("{} invalid config: {e}", unit_id))?;
            plugins.spawn(
                ConversationAnchorPlugin,
                ConversationAnchorPluginConfig {
                    store: Arc::clone(store),
                    config: parsed,
                },
            ).await
        }
        RECENT_MEMORY_RECALL_UNIT_ID => {
            let parsed = MemoryRecallConfig::config_from_json(config)
                .map_err(|e| anyhow::anyhow!("{} invalid config: {e}", unit_id))?;
            plugins.spawn(
                MemoryRecallContributionPlugin,
                MemoryRecallPluginConfig {
                    store: Arc::clone(store),
                    config: parsed,
                },
            ).await
        }
        other => anyhow::bail!("unknown continuity unit {other}"),
    }
}
