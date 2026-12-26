//! Cognition installation and native readers over the existing Node authority.
use std::{path::Path, sync::Arc};

use anyhow::{Context as _, Result};
use tracing::info;

use crate::{compat, node_sync, obelisk};

/// Parse every cognition Markdown unit declared by one installed plugin package,
/// returning each parsed package together with its exact artifact digest.
#[cfg(feature = "compat-mcp")]
pub(crate) fn plugin_cognition_packages(
    plugin: &shenko_compat::package::InstalledPackage,
    data_dir: &Path,
) -> Result<Vec<(shenko_awareness_core::CognitionPackage, shenko_types::object::Digest)>> {
    let directory = plugin.directory(data_dir)?;
    let mut parsed = Vec::new();
    for path in &plugin.package.manifest.provides.cognition {
        let entry = directory.join(path);
        let unit = std::fs::read_to_string(&entry)
            .map_err(anyhow::Error::from)
            .and_then(|text| shenko_awareness_core::parse_cognition_entry(&text, &entry));
        match unit {
            Ok(unit) => match unit.export() {
                Ok((_, digest)) => parsed.push((unit, digest)),
                Err(error) => tracing::error!(
                    plugin = plugin.package.manifest.id,
                    path,
                    error = %format!("{error:#}"),
                    "cognition unit of a plugin could not be hashed"
                ),
            },
            Err(error) => tracing::error!(
                plugin = plugin.package.manifest.id,
                path,
                error = %format!("{error:#}"),
                "cognition unit of a plugin was not installed"
            ),
        }
    }
    Ok(parsed)
}

/// Sync the units of one plugin after an explicit plugin install/enable/disable/remove.
///
/// Unmodified units (whose current installed digest still matches the plugin's
/// bundled Markdown) follow the plugin's enable state; subject-revised versions
/// (different artifact digest) are never overwritten or toggled.
#[cfg(feature = "compat-mcp")]
pub(crate) fn sync_plugin_toggle(
    cognition: &shenko_awareness_core::CognitionCatalog,
    plugin: &shenko_compat::package::InstalledPackage,
    data_dir: &Path,
    enabled: bool,
    other_enabled_units: &std::collections::HashSet<String>,
) -> Result<Vec<String>> {
    let installed: std::collections::HashMap<String, shenko_awareness_core::CognitionUnit> = cognition
        .units()?
        .into_iter()
        .map(|unit| (unit.unit_id.clone(), unit))
        .collect();
    let cognition_root = shenko_awareness_core::cognition_package_root(data_dir);
    let mut changed = Vec::new();
    for (unit, digest) in plugin_cognition_packages(plugin, data_dir)? {
        if enabled {
            match installed.get(&unit.unit_id) {
                None => {
                    cognition.install(&unit, &cognition_root)?;
                    changed.push(unit.unit_id.clone());
                    info!(plugin = plugin.package.manifest.id, unit = %unit.unit_id, "cognition unit of a plugin installed");
                }
                Some(current) if current.artifact_digest == digest.0 && !current.enabled => {
                    cognition.set_enabled(&unit.unit_id, true)?;
                    changed.push(unit.unit_id.clone());
                    info!(plugin = plugin.package.manifest.id, unit = %unit.unit_id, "cognition unit of a plugin re-enabled");
                }
                Some(_) => {}
            }
        } else if !other_enabled_units.contains(&unit.unit_id)
            && let Some(current) = installed.get(&unit.unit_id)
            && current.artifact_digest == digest.0
            && current.enabled
        {
            cognition.set_enabled(&unit.unit_id, false)?;
            changed.push(unit.unit_id.clone());
            info!(plugin = plugin.package.manifest.id, unit = %unit.unit_id, "cognition unit of a disabled/removed plugin disabled");
        }
    }
    Ok(changed)
}

/// Install the units that came with the enabled plugins, and disable unmodified
/// units whose plugin is currently disabled. A unit that is already installed
/// keeps its own version and individual enable/disable choice while its plugin
/// stays enabled, like the shipped seeds.
#[cfg(feature = "compat-mcp")]
pub(crate) fn install_from_plugins(
    cognition: &shenko_awareness_core::CognitionCatalog,
    node: &parking_lot::Mutex<shenko_node::Node>,
    data_dir: &Path,
) -> Result<()> {
    let (packages, _) = shenko_compat::package::installed_packages(&node.lock())?;
    let installed: std::collections::HashMap<String, shenko_awareness_core::CognitionUnit> = cognition
        .units()?
        .into_iter()
        .map(|unit| (unit.unit_id.clone(), unit))
        .collect();
    let cognition_root = shenko_awareness_core::cognition_package_root(data_dir);
    let mut enabled_unit_ids = std::collections::HashSet::new();
    for plugin in packages.iter().filter(|plugin| plugin.enabled) {
        for (unit, _) in plugin_cognition_packages(plugin, data_dir)? {
            enabled_unit_ids.insert(unit.unit_id.clone());
            if !installed.contains_key(&unit.unit_id) {
                cognition.install(&unit, &cognition_root)?;
                info!(plugin = plugin.package.manifest.id, unit = %unit.unit_id, "cognition unit of a plugin installed");
            }
        }
    }
    for plugin in packages.iter().filter(|plugin| !plugin.enabled) {
        for (unit, digest) in plugin_cognition_packages(plugin, data_dir)? {
            if !enabled_unit_ids.contains(&unit.unit_id)
                && let Some(current) = installed.get(&unit.unit_id)
                && current.artifact_digest == digest.0
                && current.enabled
            {
                cognition.set_enabled(&unit.unit_id, false)?;
                info!(plugin = plugin.package.manifest.id, unit = %unit.unit_id, "cognition unit of a disabled plugin disabled");
            }
        }
    }
    Ok(())
}

pub(crate) async fn install(
    supervisor: &shenko_kernel::Supervisor,
    store: &Arc<shenko_store::Store>,
    data_dir: &Path,
    native_child: &Arc<shenko_subject::NativeChildService>,
    self_knowledge: &Arc<shenko_awareness_core::SelfKnowledgeProvider>,
) -> Result<Arc<shenko_awareness_core::CognitionCatalog>> {
    // Cognition units are installed capability, not kernel business
    // logic: perception, awareness, Skill and code share one
    // installation authority — the Node's unit store. The
    // catalog is a read model over it; the shipped seeds plus any
    // authored packages under data_dir/cognition install through it.
    // Nothing here dispatches on keywords; every installed unit's
    // short card travels as bounded advisory text and the model reads
    // the body it actually wants at an exact version.
    let cognition_node = Arc::new(parking_lot::Mutex::new(node_sync::open_node(
        data_dir,
        store,
    )?));
    let cognition = Arc::new(shenko_awareness_core::CognitionCatalog::new(
        Arc::clone(&cognition_node),
    ));
    let cognition_root = shenko_awareness_core::cognition_package_root(data_dir);
    install_seed_packages(&cognition, &cognition_root)?;
    for unit in shenko_awareness_core::install_dir(&cognition, &cognition_root)? {
        info!(unit = %unit, "cognition unit installed");
    }
    // Legacy location kept for one release: packages authored under
    // data_dir/awareness install into the same authority.
    let legacy_awareness = data_dir.join("awareness");
    if legacy_awareness.is_dir() {
        for unit in shenko_awareness_core::install_dir(&cognition, &legacy_awareness)? {
            info!(unit = %unit, "legacy awareness unit installed");
        }
    }
    // One native generation owns recurring passive acquisition and archival.
    // Readiness means its first finite batch completed; a failed source is
    // disclosed as Unavailable, independently of installation read failures.
    let _perception_owner = supervisor.spawn(
        shenko_exec_host::RuntimePerceptionPlugin, Arc::clone(&cognition),
    ).await?;
    // Publish the one catalog so any plugin — including a finite
    // child's handler — discloses the same installed units. Publishing
    // grants nothing: a reader still has to be able to make the call
    // the index names, and the index says so when it cannot.
    let _cognition_catalog_plugin = supervisor
        .spawn(
            shenko_awareness_core::CognitionCatalogHost,
            Arc::clone(&cognition),
        )
        .await?;
    let _cognition_hook_plugin = supervisor
        .spawn(
            shenko_awareness_core::CognitionHookPlugin,
            Arc::clone(&cognition),
        )
        .await?;
    // Optional ecosystem adapters. MCP and Agent Skills are two
    // independent units over the same installation authority: each is
    // resident only while its own unit is enabled, and neither brings
    // a third-party service, Skill, dependency or account with it.
    let _compat_plugins = compat::spawn_adapters(
        supervisor,
        Arc::clone(store),
        Arc::clone(&cognition_node),
        data_dir,
    )
    .await?;
    let _obelisk_plugin = obelisk::spawn(supervisor, Arc::clone(store), Arc::clone(&cognition_node), data_dir).await?;
    // Exact-version unit reads and authored unit writes are native
    // children on the same Cordis root: the subject can inspect what
    // it has and write down what it actually learned, with the
    // judgement and evidence recorded as its own durable facts.
    let cognition_read_handler: Arc<dyn shenko_kernel::task::NativeTaskHandler> =
        Arc::new(shenko_exec_host::CognitionReadHandler::new(
            Arc::clone(store),
            Arc::clone(&cognition),
        ));
    let _native_cognition_read_plugin = supervisor
        .spawn(
            shenko_subject::NativeTaskHandlerPlugin,
            cognition_read_handler,
        )
        .await?;
    let cognition_write_handler: Arc<dyn shenko_kernel::task::NativeTaskHandler> =
        Arc::new(shenko_exec_host::CognitionWriteHandler::new(
            Arc::clone(store),
            Arc::clone(&cognition),
            cognition_root.clone(),
            Some(Arc::clone(self_knowledge)),
        ));
    let _native_cognition_write_plugin = supervisor
        .spawn(
            shenko_subject::NativeTaskHandlerPlugin,
            cognition_write_handler,
        )
        .await?;
    // A version that is already installed is judged here instead of
    // being written again: after a sandbox self-test the subject cites
    // the trial attempt of the exact artifacts it measured, and no
    // second artifact is installed under the same revision.
    let cognition_judge_handler: Arc<dyn shenko_kernel::task::NativeTaskHandler> =
        Arc::new(shenko_exec_host::CognitionJudgeHandler::new(
            Arc::clone(store),
            Arc::clone(&cognition),
            Some(Arc::clone(self_knowledge)),
        ));
    let _native_cognition_judge_plugin = supervisor
        .spawn(
            shenko_subject::NativeTaskHandlerPlugin,
            cognition_judge_handler,
        )
        .await?;
    // The discovery index and the registered evidence of one unit are
    // reads over the same installation authority: the model pages
    // through the cards and cites what this installation actually
    // recorded.
    let cognition_list_handler: Arc<dyn shenko_kernel::task::NativeTaskHandler> =
        Arc::new(shenko_exec_host::CognitionQueryHandler::list(
            Arc::clone(store),
            Arc::clone(&cognition),
        ));
    let _native_cognition_list_plugin = supervisor
        .spawn(
            shenko_subject::NativeTaskHandlerPlugin,
            cognition_list_handler,
        )
        .await?;
    let cognition_evidence_handler: Arc<dyn shenko_kernel::task::NativeTaskHandler> =
        Arc::new(shenko_exec_host::CognitionQueryHandler::evidence(
            Arc::clone(store),
            Arc::clone(&cognition),
        ));
    let _native_cognition_evidence_plugin = supervisor
        .spawn(
            shenko_subject::NativeTaskHandlerPlugin,
            cognition_evidence_handler,
        )
        .await?;
    // Record what actually registered so self-knowledge answers from
    // the real registries instead of a stale product feature list.
    self_knowledge.install_runtime_capabilities(
        &native_child.installed_definitions(),
        &cognition.units()?,
    );
    let contracts: Vec<shenko_awareness_core::SelfContractRecord> = native_child
        .installed_descriptors()
        .into_iter()
        .map(|descriptor| -> Result<_> {
            let contract_digest = shenko_types::object::Digest::blake3(
                &serde_json::to_vec(&serde_json::json!({
                    "kind": descriptor.kind,
                    "definition_version": descriptor.definition_version,
                    "role_revision": descriptor.role_revision,
                    "authority_refs": descriptor.authority_refs,
                }))
                .context("native descriptor contract JSON")?,
            );
            Ok(shenko_awareness_core::SelfContractRecord {
                capability_id: descriptor.kind.clone(),
                contract: format!("self://runtime/contracts/{}", descriptor.kind),
                contract_digest: contract_digest.0,
                implementation: descriptor.implementation(),
                documentation: vec![],
                recovery: vec![],
                conformance_cases: vec![],
            })
        })
        .collect::<Result<Vec<_>>>()?;
    self_knowledge.install_contracts(&contracts);
    // The live agent-visible capability catalog names what this
    // process currently offers; the snapshot is a registry view, not
    // a product list. Providers that register later (e.g. the broker)
    // refresh the view with a second, idempotent call below.
    self_knowledge.install_agent_capabilities(&supervisor.runtime.agent_capabilities());
    // the build manifest and the source index are runtime
    // facts of this artifact, not of the repository's main branch.
    self_knowledge.install_manifest_resource();
    if let Ok(source_root) = std::env::var("SHENKO_SOURCE_ROOT") {
        let revision = option_env!("SHENKO_SOURCE_REVISION").unwrap_or("unbound");
        match self_knowledge.install_source_index(Path::new(&source_root), revision) {
            Ok(indexed) => info!(indexed, source_root, "self-knowledge source index installed"),
            Err(error) => tracing::warn!(
                error = %error,
                source_root,
                "source index unavailable; self-knowledge reports the manifest only"
            ),
        }
    }
    Ok(cognition)
}

/// Install shipped cognition seeds while respecting existing installations:
/// already-installed units keep their own version and enable state unless the
/// installed revision is explicitly listed in [`shenko_awareness_core::RETIRED_SEEDS`].
pub(crate) fn install_seed_packages(
    cognition: &shenko_awareness_core::CognitionCatalog,
    cognition_root: &Path,
) -> Result<()> {
    let installed_units: std::collections::HashMap<String, (String, bool)> = cognition
        .units()?
        .into_iter()
        .map(|unit| (unit.unit_id, (unit.revision, unit.enabled)))
        .collect();
    for mut package in shenko_awareness_core::seed_packages()? {
        if let Some((revision, was_enabled)) = installed_units.get(&package.unit_id) {
            if !shenko_awareness_core::RETIRED_SEEDS
                .contains(&(package.unit_id.as_str(), revision.as_str()))
            {
                info!(
                    unit = %package.unit_id,
                    revision = %revision,
                    "cognition seed already installed; keeping the installation's own version"
                );
                continue;
            }
            package.enabled = *was_enabled;
        }
        cognition.install(&package, cognition_root)?;
        info!(unit = %package.unit_id, revision = %package.revision, "cognition seed installed");
    }
    Ok(())
}

#[cfg(test)]
mod seed_upgrade_tests {
    use super::install_seed_packages;
    use std::sync::Arc;

    #[test]
    fn retired_seeds_auto_upgrade_while_custom_revisions_are_preserved() {
        let dir = std::env::temp_dir().join(format!(
            "shenko-seed-upgrade-{}",
            shenko_types::ids::EntityId::new()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(
            shenko_store::Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap(),
        );
        let node = Arc::new(parking_lot::Mutex::new(
            crate::node_sync::open_node(&dir, &store).unwrap(),
        ));
        let cognition = shenko_awareness_core::CognitionCatalog::new(Arc::clone(&node));
        let root = shenko_awareness_core::cognition_package_root(&dir);

        // Simulate an older installation with unmodified retired `subject.idle 0.1.0`
        // and a subject-edited custom revision `awareness.rest 0.1.1`.
        let old_idle = shenko_awareness_core::parse_cognition_entry(
            "---\nid: subject.idle\nversion: 0.1.0\nkind: awareness\ncapability_card: old\nprovides: [cap.idle-perception]\n---\n继续。\n",
            std::path::Path::new("seed-awareness/idle-perception/AWARENESS.md"),
        )
        .unwrap();
        let custom_rest = shenko_awareness_core::parse_cognition_entry(
            "---\nid: awareness.rest\nversion: 0.1.1\nkind: awareness\ncapability_card: custom rest\n---\n自定义休息策略。\n",
            std::path::Path::new("seed-awareness/rest/AWARENESS.md"),
        )
        .unwrap();
        cognition.install(&old_idle, &root).unwrap();
        cognition.install(&custom_rest, &root).unwrap();

        install_seed_packages(&cognition, &root).unwrap();

        let units: std::collections::HashMap<_, _> = cognition
            .units()
            .unwrap()
            .into_iter()
            .map(|u| (u.unit_id.clone(), u))
            .collect();
        assert_eq!(units["subject.idle"].revision, "0.3.0");
        assert_eq!(units["awareness.own-time"].revision, "0.2.0");
        assert_eq!(
            units["awareness.rest"].revision, "0.1.1",
            "subject-edited revision must be preserved on startup"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
