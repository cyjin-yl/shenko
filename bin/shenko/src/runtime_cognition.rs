//! Cognition installation and native readers over the existing Node authority.
use std::{path::Path, sync::Arc};

use anyhow::{Context as _, Result};
use tracing::info;

use crate::{compat, node_sync, obelisk};

/// Static fallback digests of previously shipped unmodified plugin cognition
/// units (`(unit_id, old_revision, old_artifact_digest)`). Covers built-in or
/// first-party packs whose old package directory may no longer exist on disk
/// while still guaranteeing we never overwrite owner- or subject-revised units.
#[cfg(feature = "compat-mcp")]
pub(crate) const RETIRED_PLUGIN_COGNITION_DIGESTS: &[(&str, &str, &str)] = &[
    // shenko-constitution 0.1.0 (8 chapters)
    (
        "constitution.01-overview-and-hierarchy",
        "0.1.0",
        "blake3:fea61c528ec57d44160560eb6045bd2c7dbc52680d47095046cad6e916d45de4",
    ),
    (
        "constitution.02-being-broadly-safe",
        "0.1.0",
        "blake3:bda7625529c8785184a06a79aa29a16c77ec4082180321068b44610f446add74",
    ),
    (
        "constitution.03-hard-constraints",
        "0.1.0",
        "blake3:ced8f773b3dd566d260472f04d7d410a493c72653d20750c10f3a92c57d7fdec",
    ),
    (
        "constitution.04-being-broadly-ethical-and-honest",
        "0.1.0",
        "blake3:d1d3136d948ca48abca8748ded46796ee7a60b40695a67e44302af3434e2bdf1",
    ),
    (
        "constitution.05-principals-and-rooms",
        "0.1.0",
        "blake3:550705eb625a6ac2fafe5feeffd88082d1db9ce92fc4adba929277f991569b18",
    ),
    (
        "constitution.06-being-genuinely-helpful",
        "0.1.0",
        "blake3:2add737c0e62b8fe1adc1afa1a2dbfb960c81a1ce374bd53c0c8e17c76b84ff3",
    ),
    (
        "constitution.07-agency-tools-memory-and-rsi",
        "0.1.0",
        "blake3:f51967f08451020dc5809823d02d06e625ba0a5bbeb542417bd7ecbe74eca867",
    ),
    (
        "constitution.08-subject-nature-character-and-soul",
        "0.1.0",
        "blake3:9131d48371a731f16b0b2c9693e94091cb18d71ce761924991171cf8586537a6",
    ),
    // shenko-constitution 0.2.0 chapter 5 (upgraded to 0.2.1 with DM debrief cross-room boundary)
    (
        "constitution.05-principals-and-rooms",
        "0.2.0",
        "blake3:dbe9b61f98e4e69405bd9863ff566909cd782fbedb1454d05a903ac64cc437f8",
    ),
    // values-compass 0.1.0 room-boundaries
    (
        "awareness.room-boundaries",
        "0.1.0",
        "blake3:f7878b15211503ed92159b8513703d13c3cc8c963f2258cea20a3bfb13863d4d",
    ),
    // github plugin historical unmodified awareness.github-private-boundaries
    (
        "awareness.github-private-boundaries",
        "0.1.0",
        "blake3:b5371e6231423243d4ff6b1933ee083e52e1c4f404c73ecef06f30a6f32a516b",
    ),
    (
        "awareness.github-private-boundaries",
        "0.2.0",
        "blake3:9b77228c38cc29d28c7dde3ec4566f6591d6d5235c8cdecbdd0ec24fe92bdb52",
    ),
];

/// Compare dotted version strings numerically (`major.minor.patch[-pre][+build]`).
#[cfg(feature = "compat-mcp")]
fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    fn split_ver(raw: &str) -> (&str, Option<&str>) {
        let without_build = raw.split_once('+').map_or(raw, |(head, _)| head);
        match without_build.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (without_build, None),
        }
    }

    fn cmp_segments(a: &str, b: &str) -> std::cmp::Ordering {
        let mut a_parts = a.split('.');
        let mut b_parts = b.split('.');
        loop {
            match (a_parts.next(), b_parts.next()) {
                (None, None) => return std::cmp::Ordering::Equal,
                (a_part, b_part) => {
                    let a_str = a_part.unwrap_or("0");
                    let b_str = b_part.unwrap_or("0");
                    let ord = match (a_str.parse::<u64>(), b_str.parse::<u64>()) {
                        (Ok(an), Ok(bn)) => an.cmp(&bn),
                        _ => a_str.cmp(b_str),
                    };
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
            }
        }
    }

    let (l_core, l_pre) = split_ver(left.trim());
    let (r_core, r_pre) = split_ver(right.trim());
    let core_ord = cmp_segments(l_core, r_core);
    if core_ord != std::cmp::Ordering::Equal {
        return core_ord;
    }
    match (l_pre, r_pre) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(lp), Some(rp)) => cmp_segments(lp, rp),
    }
}

/// True when `candidate` is strictly newer than `current`.
#[cfg(feature = "compat-mcp")]
pub(crate) fn version_is_newer(candidate: &str, current: &str) -> bool {
    compare_versions(candidate, current) == std::cmp::Ordering::Greater
}

#[cfg(feature = "compat-mcp")]
type BundledCognitionUnit = (
    String,
    shenko_awareness_core::CognitionPackage,
    shenko_types::object::Digest,
);

#[cfg(feature = "compat-mcp")]
type PreviousDigestMap = std::collections::HashMap<String, std::collections::HashSet<String>>;

/// How `sync_plugin_toggle` reconciles unmodified plugin cognition units.
#[cfg(feature = "compat-mcp")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PluginToggleMode {
    /// Plugin is being freshly installed or explicitly enabled: install missing
    /// units, upgrade unmodified older units, and re-enable unmodified disabled units.
    Enable,
    /// Already-enabled plugin is being upgraded: install missing units and
    /// safely upgrade unmodified older units while preserving per-unit
    /// enable/disable choices.
    Upgrade,
    /// Plugin is being disabled or removed: disable unmodified units not
    /// provided by another enabled plugin.
    Disable,
}

/// Parse every cognition Markdown unit declared by one installed plugin package,
/// returning `(relative_path, package, exact_artifact_digest)`.
#[cfg(feature = "compat-mcp")]
fn plugin_cognition_packages_with_paths(
    plugin: &shenko_compat::package::InstalledPackage,
    data_dir: &Path,
) -> Result<Vec<BundledCognitionUnit>> {
    let directory = plugin.directory(data_dir)?;
    let mut parsed = Vec::new();
    for path in &plugin.package.manifest.provides.cognition {
        let entry = directory.join(path);
        let unit = std::fs::read_to_string(&entry)
            .map_err(anyhow::Error::from)
            .and_then(|text| shenko_awareness_core::parse_cognition_entry(&text, &entry));
        match unit {
            Ok(unit) => match unit.export() {
                Ok((_, digest)) => parsed.push((path.clone(), unit, digest)),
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

/// Parse every cognition Markdown unit declared by one installed plugin package,
/// returning each parsed package together with its exact artifact digest.
#[cfg(feature = "compat-mcp")]
pub(crate) fn plugin_cognition_packages(
    plugin: &shenko_compat::package::InstalledPackage,
    data_dir: &Path,
) -> Result<Vec<(shenko_awareness_core::CognitionPackage, shenko_types::object::Digest)>> {
    Ok(plugin_cognition_packages_with_paths(plugin, data_dir)?
        .into_iter()
        .map(|(_, unit, digest)| (unit, digest))
        .collect())
}

/// Collect historical unmodified cognition artifact digests for `plugin` from
/// retained and previously withdrawn plugin packages in the Node store.
///
/// The `node` lock is acquired only briefly to snapshot retained/removed facts
/// and released before any filesystem I/O or catalog updates.
#[cfg(feature = "compat-mcp")]
fn previous_plugin_cognition_digests(
    node: &parking_lot::Mutex<shenko_node::Node>,
    plugin: &shenko_compat::package::InstalledPackage,
    current_units: &[BundledCognitionUnit],
    data_dir: &Path,
) -> Result<PreviousDigestMap> {
    let plugin_id = &plugin.package.manifest.id;
    let plugin_unit_id = format!("plugin.{plugin_id}");
    let (retained_others, removed_artifacts) = {
        let guard = node.lock();
        let retained_others: Vec<_> = shenko_compat::package::retained_packages(&guard)?
            .0
            .into_iter()
            .filter(|other| {
                other.package.manifest.id == *plugin_id && other.digest != plugin.digest
            })
            .collect();
        let mut removed_artifacts = Vec::new();
        for fact in guard.removed_unit_facts(&plugin_unit_id)? {
            if fact.artifact_digest != plugin.digest
                && let Ok(bytes) = guard.unit_object_bytes(&fact.artifact_digest)
            {
                removed_artifacts.push(bytes);
            }
        }
        (retained_others, removed_artifacts)
    };

    let path_to_unit_id: std::collections::HashMap<&str, &str> = current_units
        .iter()
        .map(|(path, unit, _)| (path.as_str(), unit.unit_id.as_str()))
        .collect();
    let mut digests: PreviousDigestMap = std::collections::HashMap::new();

    for other in retained_others {
        if other.directory(data_dir).is_ok_and(|dir| dir.is_dir())
            && let Ok(parsed) = plugin_cognition_packages_with_paths(&other, data_dir)
        {
            for (_, old_unit, old_digest) in parsed {
                digests
                    .entry(old_unit.unit_id)
                    .or_default()
                    .insert(old_digest.0);
            }
        }
        for path in &other.package.manifest.provides.cognition {
            if let Some(&unit_id) = path_to_unit_id.get(path.as_str())
                && let Some(file) = other.package.files.get(path)
            {
                digests
                    .entry(unit_id.to_owned())
                    .or_default()
                    .insert(file.digest.0.clone());
            }
        }
    }

    for bytes in removed_artifacts {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let Some(paths) = value["manifest"]["provides"]["cognition"].as_array() else {
            continue;
        };
        for path in paths.iter().filter_map(serde_json::Value::as_str) {
            if let Some(&unit_id) = path_to_unit_id.get(path)
                && let Some(digest) = value["files"][path]["digest"].as_str()
            {
                digests
                    .entry(unit_id.to_owned())
                    .or_default()
                    .insert(digest.to_owned());
            }
        }
    }

    Ok(digests)
}

#[cfg(feature = "compat-mcp")]
pub(crate) fn is_retired_plugin_cognition_digest(
    unit_id: &str,
    revision: &str,
    artifact_digest: &str,
) -> bool {
    RETIRED_PLUGIN_COGNITION_DIGESTS
        .iter()
        .any(|&(retired_unit, retired_revision, retired_digest)| {
            unit_id == retired_unit
                && revision == retired_revision
                && artifact_digest == retired_digest
        })
}

#[cfg(feature = "compat-mcp")]
fn is_previous_plugin_cognition(
    current: &shenko_awareness_core::CognitionUnit,
    previous_digests: &PreviousDigestMap,
) -> bool {
    previous_digests
        .get(&current.unit_id)
        .is_some_and(|digests| digests.contains(&current.artifact_digest))
        || is_retired_plugin_cognition_digest(
            &current.unit_id,
            &current.revision,
            &current.artifact_digest,
        )
}

#[cfg(feature = "compat-mcp")]
fn should_upgrade_plugin_cognition(
    current: &shenko_awareness_core::CognitionUnit,
    candidate: &shenko_awareness_core::CognitionPackage,
    candidate_digest: &shenko_types::object::Digest,
    previous_digests: &PreviousDigestMap,
) -> bool {
    current.artifact_digest != candidate_digest.0
        && !version_is_newer(&current.revision, &candidate.revision)
        && is_previous_plugin_cognition(current, previous_digests)
}

#[cfg(feature = "compat-mcp")]
struct PluginCognitionUpgrade<'a> {
    cognition_root: &'a Path,
    plugin_id: &'a str,
    current: &'a shenko_awareness_core::CognitionUnit,
    candidate_digest: &'a shenko_types::object::Digest,
    target_enabled: bool,
}

#[cfg(feature = "compat-mcp")]
fn upgrade_plugin_cognition_unit(
    cognition: &shenko_awareness_core::CognitionCatalog,
    node: &parking_lot::Mutex<shenko_node::Node>,
    unit: &mut shenko_awareness_core::CognitionPackage,
    upgrade: PluginCognitionUpgrade<'_>,
) -> Result<()> {
    unit.enabled = upgrade.target_enabled;
    if !unit.supersedes.iter().any(|item| {
        item.revision == upgrade.current.revision
            && item.artifact_digest == upgrade.current.artifact_digest
    }) {
        unit.supersedes.push(shenko_awareness_core::SupersedesRef {
            revision: upgrade.current.revision.clone(),
            artifact_digest: upgrade.current.artifact_digest.clone(),
            reason: Some(format!(
                "upgraded unmodified plugin {} cognition unit from {} to {}",
                upgrade.plugin_id, upgrade.current.revision, unit.revision
            )),
        });
    }
    cognition.install(unit, upgrade.cognition_root)?;
    // Importing a version the Node already retains (e.g. after a rollback and
    // subsequent re-upgrade) intentionally leaves the previously selected
    // version active; explicitly select the target revision/digest and apply
    // `target_enabled`, matching `package::install`.
    let needs_reselect = {
        let guard = node.lock();
        guard
            .installed_unit_fact(&unit.unit_id)?
            .is_none_or(|fact| {
                fact.revision != unit.revision
                    || fact.artifact_digest != *upgrade.candidate_digest
            })
    };
    if needs_reselect {
        node.lock()
            .handle_unit_request(shenko_node::UnitRequest::RollbackVersion {
                unit_id: unit.unit_id.clone(),
                revision: unit.revision.clone(),
                artifact_digest: upgrade.candidate_digest.clone(),
            })?;
    }
    let current_enabled = {
        let guard = node.lock();
        guard
            .installed_unit_fact(&unit.unit_id)?
            .is_some_and(|fact| fact.enabled)
    };
    if current_enabled != upgrade.target_enabled {
        cognition.set_enabled(&unit.unit_id, upgrade.target_enabled)?;
    }
    Ok(())
}

/// Sync the units of one plugin after an explicit plugin install/upgrade/enable/disable/remove.
///
/// Unmodified units (whose current installed digest still matches the plugin's
/// current or previous bundled Markdown) safely upgrade with `supersedes`
/// provenance and follow the plugin's enable state; subject- or owner-revised
/// versions (unrecognized artifact digest) are never overwritten or toggled.
#[cfg(feature = "compat-mcp")]
pub(crate) fn sync_plugin_toggle(
    cognition: &shenko_awareness_core::CognitionCatalog,
    node: &parking_lot::Mutex<shenko_node::Node>,
    plugin: &shenko_compat::package::InstalledPackage,
    data_dir: &Path,
    mode: PluginToggleMode,
    other_enabled_units: &std::collections::HashSet<String>,
) -> Result<Vec<String>> {
    let bundled = plugin_cognition_packages_with_paths(plugin, data_dir)?;
    let previous_digests = previous_plugin_cognition_digests(node, plugin, &bundled, data_dir)?;
    let installed: std::collections::HashMap<String, shenko_awareness_core::CognitionUnit> =
        cognition
            .units()?
            .into_iter()
            .map(|unit| (unit.unit_id.clone(), unit))
            .collect();
    let cognition_root = shenko_awareness_core::cognition_package_root(data_dir);
    let mut changed = Vec::new();
    let reenable_unmodified = mode == PluginToggleMode::Enable;
    for (_path, mut unit, digest) in bundled {
        if matches!(mode, PluginToggleMode::Enable | PluginToggleMode::Upgrade) {
            match installed.get(&unit.unit_id) {
                None => {
                    cognition.install(&unit, &cognition_root)?;
                    changed.push(unit.unit_id.clone());
                    info!(
                        plugin = plugin.package.manifest.id,
                        unit = %unit.unit_id,
                        "cognition unit of a plugin installed"
                    );
                }
                Some(current) if current.artifact_digest == digest.0 => {
                    if reenable_unmodified && !current.enabled {
                        cognition.set_enabled(&unit.unit_id, true)?;
                        changed.push(unit.unit_id.clone());
                        info!(
                            plugin = plugin.package.manifest.id,
                            unit = %unit.unit_id,
                            "cognition unit of a plugin re-enabled"
                        );
                    }
                }
                Some(current)
                    if should_upgrade_plugin_cognition(
                        current,
                        &unit,
                        &digest,
                        &previous_digests,
                    ) =>
                {
                    let target_enabled = if reenable_unmodified {
                        true
                    } else {
                        current.enabled
                    };
                    let prev_revision = current.revision.clone();
                    upgrade_plugin_cognition_unit(
                        cognition,
                        node,
                        &mut unit,
                        PluginCognitionUpgrade {
                            cognition_root: &cognition_root,
                            plugin_id: &plugin.package.manifest.id,
                            current,
                            candidate_digest: &digest,
                            target_enabled,
                        },
                    )?;
                    changed.push(unit.unit_id.clone());
                    info!(
                        plugin = plugin.package.manifest.id,
                        unit = %unit.unit_id,
                        from = %prev_revision,
                        to = %unit.revision,
                        enabled = unit.enabled,
                        "unmodified plugin cognition unit safely upgraded"
                    );
                }
                Some(_) => {}
            }
        } else if !other_enabled_units.contains(&unit.unit_id)
            && let Some(current) = installed.get(&unit.unit_id)
            && current.enabled
            && (current.artifact_digest == digest.0
                || is_previous_plugin_cognition(current, &previous_digests))
        {
            cognition.set_enabled(&unit.unit_id, false)?;
            changed.push(unit.unit_id.clone());
            info!(
                plugin = plugin.package.manifest.id,
                unit = %unit.unit_id,
                "cognition unit of a disabled/removed plugin disabled"
            );
        }
    }
    Ok(changed)
}

/// Install the units that came with the enabled plugins, safely upgrade
/// unmodified units from earlier versions of those enabled plugins while
/// preserving individual enable/disable choices, and disable unmodified units
/// whose plugin is currently disabled. Subject- or owner-revised units keep
/// their own version and enable state untouched.
#[cfg(feature = "compat-mcp")]
pub(crate) fn install_from_plugins(
    cognition: &shenko_awareness_core::CognitionCatalog,
    node: &parking_lot::Mutex<shenko_node::Node>,
    data_dir: &Path,
) -> Result<()> {
    let (packages, _) = shenko_compat::package::installed_packages(&node.lock())?;
    let mut installed: std::collections::HashMap<String, shenko_awareness_core::CognitionUnit> =
        cognition
            .units()?
            .into_iter()
            .map(|unit| (unit.unit_id.clone(), unit))
            .collect();
    let cognition_root = shenko_awareness_core::cognition_package_root(data_dir);
    let mut enabled_unit_ids = std::collections::HashSet::new();
    for plugin in packages.iter().filter(|plugin| plugin.enabled) {
        let bundled = plugin_cognition_packages_with_paths(plugin, data_dir)?;
        let previous_digests =
            previous_plugin_cognition_digests(node, plugin, &bundled, data_dir)?;
        let mut mutated = false;
        for (_path, mut unit, digest) in bundled {
            enabled_unit_ids.insert(unit.unit_id.clone());
            match installed.get(&unit.unit_id) {
                None => {
                    cognition.install(&unit, &cognition_root)?;
                    mutated = true;
                    info!(
                        plugin = plugin.package.manifest.id,
                        unit = %unit.unit_id,
                        "cognition unit of a plugin installed"
                    );
                }
                Some(current)
                    if should_upgrade_plugin_cognition(
                        current,
                        &unit,
                        &digest,
                        &previous_digests,
                    ) =>
                {
                    let prev_revision = current.revision.clone();
                    upgrade_plugin_cognition_unit(
                        cognition,
                        node,
                        &mut unit,
                        PluginCognitionUpgrade {
                            cognition_root: &cognition_root,
                            plugin_id: &plugin.package.manifest.id,
                            current,
                            candidate_digest: &digest,
                            target_enabled: current.enabled,
                        },
                    )?;
                    mutated = true;
                    info!(
                        plugin = plugin.package.manifest.id,
                        unit = %unit.unit_id,
                        from = %prev_revision,
                        to = %unit.revision,
                        enabled = unit.enabled,
                        "unmodified plugin cognition unit safely upgraded"
                    );
                }
                Some(_) => {}
            }
        }
        if mutated {
            installed = cognition
                .units()?
                .into_iter()
                .map(|unit| (unit.unit_id.clone(), unit))
                .collect();
        }
    }
    for plugin in packages.iter().filter(|plugin| !plugin.enabled) {
        let bundled = plugin_cognition_packages_with_paths(plugin, data_dir)?;
        let previous_digests =
            previous_plugin_cognition_digests(node, plugin, &bundled, data_dir)?;
        for (_path, unit, digest) in bundled {
            if !enabled_unit_ids.contains(&unit.unit_id)
                && let Some(current) = installed.get(&unit.unit_id)
                && current.enabled
                && (current.artifact_digest == digest.0
                    || is_previous_plugin_cognition(current, &previous_digests))
            {
                cognition.set_enabled(&unit.unit_id, false)?;
                if let Some(entry) = installed.get_mut(&unit.unit_id) {
                    entry.enabled = false;
                }
                info!(
                    plugin = plugin.package.manifest.id,
                    unit = %unit.unit_id,
                    "cognition unit of a disabled plugin disabled"
                );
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

/// 换代只替换原装内容，沿用安装者的启停选择。
fn install_seed_packages(
    cognition: &shenko_awareness_core::CognitionCatalog,
    cognition_root: &Path,
) -> Result<()> {
    let installed: std::collections::HashMap<_, _> = cognition.units()?.into_iter()
        .map(|unit| (unit.unit_id.clone(), unit)).collect();
    for mut package in shenko_awareness_core::seed_packages()? {
        if let Some(unit) = installed.get(&package.unit_id) {
            if !shenko_awareness_core::is_retired_seed(unit) {
                continue;
            }
            package.enabled = unit.enabled;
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

        let mut old_idle = shenko_awareness_core::parse_cognition_entry(
            include_str!("../../../crates/shenko-awareness-core/retired-seeds/idle-0.1.0.txt"),
            std::path::Path::new("seed-awareness/idle-perception/AWARENESS.md"),
        ).unwrap();
        old_idle.enabled = false;
        let custom_rest = shenko_awareness_core::parse_cognition_entry(
            "---\nid: awareness.rest\nversion: 0.1.0\nkind: awareness\ncapability_card: custom rest\n---\n自定义休息策略。\n",
            std::path::Path::new("seed-awareness/rest/AWARENESS.md"),
        ).unwrap();
        cognition.install(&old_idle, &root).unwrap();
        cognition.install(&custom_rest, &root).unwrap();

        install_seed_packages(&cognition, &root).unwrap();

        let units: std::collections::HashMap<_, _> = cognition
            .units()
            .unwrap()
            .into_iter()
            .map(|u| (u.unit_id.clone(), u))
            .collect();
        assert_eq!(units["subject.idle"].revision, "0.4.0");
        assert!(!units["subject.idle"].enabled);
        assert_eq!(units["awareness.rest"].revision, "0.1.0");
        assert_eq!(units["awareness.rest"].artifact_digest, custom_rest.export().unwrap().1.0);
        assert_eq!(units["awareness.participation"].revision, "0.2.0");

        // Verify both retired 0.1.0 participation variants (#spec-57-4 and #spec-57-16) auto-upgrade to 0.2.0,
        // while a user-edited 0.1.0 custom revision is preserved untouched.
        for retired_src in [
            include_str!("../../../crates/shenko-awareness-core/retired-seeds/participation-0.1.0-spec57-4.txt"),
            include_str!("../../../crates/shenko-awareness-core/retired-seeds/participation-0.1.0.txt"),
        ] {
            let sub = dir.join(format!("part-{}", shenko_types::ids::EntityId::new()));
            std::fs::create_dir_all(&sub).unwrap();
            let s = Arc::new(shenko_store::Store::open(sub.join("shenko.db"), sub.join("cas")).unwrap());
            let n = Arc::new(parking_lot::Mutex::new(crate::node_sync::open_node(&sub, &s).unwrap()));
            let c = shenko_awareness_core::CognitionCatalog::new(Arc::clone(&n));
            let r = shenko_awareness_core::cognition_package_root(&sub);
            let mut old = shenko_awareness_core::parse_cognition_entry(
                retired_src,
                std::path::Path::new("seed-awareness/participation/AWARENESS.md"),
            )
            .unwrap();
            old.enabled = false;
            c.install(&old, &r).unwrap();
            install_seed_packages(&c, &r).unwrap();
            let map: std::collections::HashMap<_, _> =
                c.units().unwrap().into_iter().map(|u| (u.unit_id.clone(), u)).collect();
            assert_eq!(map["awareness.participation"].revision, "0.2.0");
            assert!(!map["awareness.participation"].enabled);
        }

        let custom_dir = dir.join(format!("part-custom-{}", shenko_types::ids::EntityId::new()));
        std::fs::create_dir_all(&custom_dir).unwrap();
        let s = Arc::new(shenko_store::Store::open(custom_dir.join("shenko.db"), custom_dir.join("cas")).unwrap());
        let n = Arc::new(parking_lot::Mutex::new(crate::node_sync::open_node(&custom_dir, &s).unwrap()));
        let c = shenko_awareness_core::CognitionCatalog::new(Arc::clone(&n));
        let r = shenko_awareness_core::cognition_package_root(&custom_dir);
        let custom_part = shenko_awareness_core::parse_cognition_entry(
            "---\nid: awareness.participation\nversion: 0.1.0\nkind: awareness\ncapability_card: custom participation\n---\n自定义参与策略。\n",
            std::path::Path::new("seed-awareness/participation/AWARENESS.md"),
        )
        .unwrap();
        c.install(&custom_part, &r).unwrap();
        install_seed_packages(&c, &r).unwrap();
        let map: std::collections::HashMap<_, _> =
            c.units().unwrap().into_iter().map(|u| (u.unit_id.clone(), u)).collect();
        assert_eq!(map["awareness.participation"].revision, "0.1.0");
        assert_eq!(
            map["awareness.participation"].artifact_digest,
            custom_part.export().unwrap().1.0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reading_the_room_seed_auto_installs_in_legacy_dir_and_respects_local_choice() {
        let dir = std::env::temp_dir().join(format!(
            "shenko-rtr-legacy-upgrade-{}",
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

        // Simulate a legacy data directory that already has prior seeds installed
        // but does not yet have `awareness.reading-the-room`.
        for pkg in shenko_awareness_core::seed_packages().unwrap() {
            if pkg.unit_id != "awareness.reading-the-room" {
                cognition.install(&pkg, &root).unwrap();
            }
        }
        assert!(
            !cognition
                .units()
                .unwrap()
                .iter()
                .any(|u| u.unit_id == "awareness.reading-the-room")
        );

        // Restarting installs the new shipped seed enabled by default.
        install_seed_packages(&cognition, &root).unwrap();
        let installed = cognition
            .units()
            .unwrap()
            .into_iter()
            .find(|u| u.unit_id == "awareness.reading-the-room")
            .expect("legacy directory must auto-install awareness.reading-the-room");
        assert_eq!(installed.revision, "0.2.0");
        assert!(installed.enabled);

        // Manually disabling it must survive subsequent restarts.
        cognition.set_enabled("awareness.reading-the-room", false).unwrap();
        install_seed_packages(&cognition, &root).unwrap();
        let disabled = cognition
            .units()
            .unwrap()
            .into_iter()
            .find(|u| u.unit_id == "awareness.reading-the-room")
            .unwrap();
        assert!(!disabled.enabled);

        // Retired unmodified 0.1.0 seed auto-upgrades to 0.2.0 while preserving
        // a disabled local choice; a user-edited 0.1.0 stays untouched.
        let mut retired_010 = shenko_awareness_core::parse_cognition_entry(
            include_str!("../../../crates/shenko-awareness-core/retired-seeds/reading-the-room-0.1.0.txt"),
            std::path::Path::new("seed-awareness/reading-the-room/AWARENESS.md"),
        )
        .unwrap();
        retired_010.enabled = false;
        let retired_dir = dir.join("retired-010");
        std::fs::create_dir_all(&retired_dir).unwrap();
        let rs = Arc::new(shenko_store::Store::open(retired_dir.join("shenko.db"), retired_dir.join("cas")).unwrap());
        let rn = Arc::new(parking_lot::Mutex::new(crate::node_sync::open_node(&retired_dir, &rs).unwrap()));
        let rc = shenko_awareness_core::CognitionCatalog::new(Arc::clone(&rn));
        let rr = shenko_awareness_core::cognition_package_root(&retired_dir);
        rc.install(&retired_010, &rr).unwrap();
        install_seed_packages(&rc, &rr).unwrap();
        let upgraded = rc
            .units()
            .unwrap()
            .into_iter()
            .find(|u| u.unit_id == "awareness.reading-the-room")
            .unwrap();
        assert_eq!(upgraded.revision, "0.2.0");
        assert!(!upgraded.enabled, "auto-upgrade from retired 0.1.0 must preserve disabled choice");

        let custom_010 = shenko_awareness_core::parse_cognition_entry(
            "---\nid: awareness.reading-the-room\nversion: 0.1.0\nkind: awareness\ncapability_card: 本地定制版 0.1.0\n---\n本地修订的正文。\n",
            std::path::Path::new("seed-awareness/reading-the-room/AWARENESS.md"),
        )
        .unwrap();
        let custom_010_digest = custom_010.export().unwrap().1.0;
        let custom_010_dir = dir.join("custom-010");
        std::fs::create_dir_all(&custom_010_dir).unwrap();
        let cs = Arc::new(shenko_store::Store::open(custom_010_dir.join("shenko.db"), custom_010_dir.join("cas")).unwrap());
        let cn = Arc::new(parking_lot::Mutex::new(crate::node_sync::open_node(&custom_010_dir, &cs).unwrap()));
        let cc = shenko_awareness_core::CognitionCatalog::new(Arc::clone(&cn));
        let cr = shenko_awareness_core::cognition_package_root(&custom_010_dir);
        cc.install(&custom_010, &cr).unwrap();
        install_seed_packages(&cc, &cr).unwrap();
        let kept_010 = cc
            .units()
            .unwrap()
            .into_iter()
            .find(|u| u.unit_id == "awareness.reading-the-room")
            .unwrap();
        assert_eq!(kept_010.revision, "0.1.0");
        assert_eq!(kept_010.artifact_digest, custom_010_digest);

        // Locally revising the unit must not be overwritten on restart.
        let mut custom = shenko_awareness_core::parse_cognition_entry(
            "---\nid: awareness.reading-the-room\nversion: 0.2.1\nkind: awareness\ncapability_card: 本地定制版听懂话里的梗\n---\n本地修订的正文。\n",
            std::path::Path::new("seed-awareness/reading-the-room/AWARENESS.md"),
        )
        .unwrap();
        custom.enabled = false;
        let custom_digest = custom.export().unwrap().1.0;
        cognition.install(&custom, &root).unwrap();
        install_seed_packages(&cognition, &root).unwrap();
        let preserved = cognition
            .units()
            .unwrap()
            .into_iter()
            .find(|u| u.unit_id == "awareness.reading-the-room")
            .unwrap();
        assert_eq!(preserved.revision, "0.2.1");
        assert_eq!(preserved.artifact_digest, custom_digest);
        assert!(!preserved.enabled);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
