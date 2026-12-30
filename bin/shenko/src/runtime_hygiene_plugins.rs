//! Node-unit-backed pluggable runtime hygiene perception plugins:
//!
//! * `perception.inflight-tasks` — surfaces currently active background tasks
//!   (`task_id`, `kind`, `state`, `elapsed`) via `ContributionRegistry`.
//! * `perception.publication-hygiene` — surfaces recent E1-confirmed outbound
//!   publications and unreconciled `Unknown` outbound sends via
//!   `ContributionRegistry`.
//! * `perception.own-interests` — while nobody is waiting for an answer, where
//!   the subject left its own open interests.
//!
//! Each unit is governed by the Node installation authority (K7/K8): enabling,
//! disabling, or updating its JSON configuration takes effect live without
//! restarting the runtime or modifying `shenko-subject`.

use std::{path::Path, sync::Arc};

use anyhow::Result;
use cordis_core::FiberHandle;
use parking_lot::Mutex;
use serde_json::Value;
use shenko_exec_host::inflight_tasks_contribution::{
    InFlightTasksConfig, InFlightTasksContributionPlugin, InFlightTasksPluginConfig,
    UNIT_ID as INFLIGHT_TASKS_UNIT_ID,
};
use shenko_exec_host::own_interests_contribution::{
    OwnInterestsConfig, OwnInterestsPlugin, OwnInterestsPluginConfig,
    UNIT_ID as OWN_INTERESTS_UNIT_ID,
};
use shenko_exec_host::publication_hygiene_contribution::{
    PublicationHygieneConfig, PublicationHygieneContributionPlugin, PublicationHygienePluginConfig,
    UNIT_ID as PUBLICATION_HYGIENE_UNIT_ID,
};
use shenko_kernel::Supervisor;
use shenko_kernel::plugin::PluginRegistry;
use shenko_node::Node;
use shenko_store::Store;
use shenko_types::ids::EntityId;

use crate::installed_observers::{self, Observer, Unit};

const UNITS: &[Unit] = &[
    Unit {
        unit_id: INFLIGHT_TASKS_UNIT_ID,
        provides: &["perception.inflight-tasks"],
        summary: "Surfaces concise factual status (task_id, kind, state, elapsed) of currently running background tasks via ContributionRegistry.",
        default_config: InFlightTasksConfig::default_config,
    },
    Unit {
        unit_id: PUBLICATION_HYGIENE_UNIT_ID,
        provides: &["perception.publication-hygiene"],
        summary: "Surfaces bounded E1-confirmed outbound publication receipts and separates unreconciled Unknown sends via ContributionRegistry.",
        default_config: PublicationHygieneConfig::default_config,
    },
    Unit {
        unit_id: OWN_INTERESTS_UNIT_ID,
        provides: &["perception.own-interests"],
        summary: "While no message is waiting, tells the subject where it left each interest it keeps open under /memory/interests.",
        default_config: OwnInterestsConfig::default_config,
    },
];

pub fn reconcile_units(node: &mut Node, package_root: &Path) -> Result<()> {
    installed_observers::reconcile(node, package_root, UNITS, "runtime hygiene")
}

pub async fn spawn_installed_hygiene_plugins(
    supervisor: &Supervisor,
    store: Arc<Store>,
    agent_id: EntityId,
    node: Arc<Mutex<Node>>,
) -> Result<Vec<FiberHandle>> {
    let mut handles = Vec::new();
    for entry in UNITS {
        handles.push(entry.observe(supervisor, &store, &node, Observer::Hygiene(agent_id)).await?);
        tracing::info!(unit_id = entry.unit_id, "runtime hygiene plugin observer started");
    }
    Ok(handles)
}

pub(super) fn observer_failed(unit_label: &str, error: &anyhow::Error) {
    tracing::warn!(unit_id = unit_label, error = %format!("{error:#}"), "runtime hygiene observer failed");
}

pub(super) async fn spawn_resident(
    plugins: &PluginRegistry,
    store: &Arc<Store>,
    agent_id: EntityId,
    unit_id: &str,
    config: &Value,
) -> Result<FiberHandle> {
    match unit_id {
        INFLIGHT_TASKS_UNIT_ID => {
            let parsed = InFlightTasksConfig::config_from_json(config)
                .map_err(anyhow::Error::msg)?;
            plugins.spawn(
                InFlightTasksContributionPlugin,
                InFlightTasksPluginConfig {
                    store: Arc::clone(store),
                    agent_id,
                    config: parsed,
                },
            ).await
        }
        PUBLICATION_HYGIENE_UNIT_ID => {
            let parsed = PublicationHygieneConfig::config_from_json(config)
                .map_err(anyhow::Error::msg)?;
            plugins.spawn(
                PublicationHygieneContributionPlugin,
                PublicationHygienePluginConfig {
                    store: Arc::clone(store),
                    agent_id,
                    config: parsed,
                },
            ).await
        }
        OWN_INTERESTS_UNIT_ID => {
            let config = OwnInterestsConfig::config_from_json(config).map_err(anyhow::Error::msg)?;
            plugins.spawn(OwnInterestsPlugin, OwnInterestsPluginConfig { store: Arc::clone(store), agent_id, config }).await
        }
        other => anyhow::bail!("unknown runtime hygiene unit {other}"),
    }
}
