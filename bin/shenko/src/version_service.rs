//! Production admission for the bounded COW version-service child.

use anyhow::{Context as _, Result, ensure};
use shenko_exec_host::{VersionServiceConfig, VersionServiceHandler};
use shenko_kernel::Supervisor;
use shenko_store::Store;
use shenko_subject::NativeTaskHandlerPlugin;
use shenko_wasm::{HOME_GUEST_PATH, MountMode, mount_key};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

pub async fn install(supervisor: &Supervisor, store: &Arc<Store>, data_dir: &Path) -> Result<()> {
    let home = shenko_seed::bootstrap::validate_home_for_exec(data_dir)?;
    let direct_home = home
        .mounts
        .iter()
        .find(|mount| {
            mount.guest_path == HOME_GUEST_PATH
                && mount.mode == MountMode::ReadWrite
                && mount.writable
                && !mount.versioned
        })
        .context("VERSION_SERVICE_UNAVAILABLE: no direct writable /home mount")?;
    let cow_mounts: Vec<_> = home
        .mounts
        .iter()
        .filter(|mount| mount.mode == MountMode::CopyOnWrite && mount.versioned && mount.writable)
        .collect();
    if cow_mounts.is_empty() {
        return Ok(());
    }
    let workspace = cow_mounts[0]
        .workspace
        .clone()
        .unwrap_or_else(|| "main".into());
    ensure!(
        cow_mounts
            .iter()
            .all(|mount| mount.workspace.clone().unwrap_or_else(|| "main".into()) == workspace),
        "VERSION_SERVICE_UNAVAILABLE: one native definition cannot admit several COW workspaces"
    );
    let mut mount_bases = BTreeMap::new();
    for mount in &cow_mounts {
        mount_bases.insert(mount_key(&mount.guest_path), mount.source.clone());
    }
    let checkpoint_mounts = home
        .mounts
        .iter()
        .filter(|mount| mount.persistent && !mount.versioned)
        .map(|mount| (mount.guest_path.clone(), mount.source.clone()))
        .collect::<Vec<_>>();
    ensure!(
        !checkpoint_mounts.is_empty(),
        "VERSION_SERVICE_UNAVAILABLE: no direct persistent checkpoint mounts"
    );
    let branches_dir = direct_home
        .source
        .join("workspaces")
        .join(&workspace)
        .join("branches");
    let mut branches = BTreeSet::new();
    if let Ok(read) = std::fs::read_dir(&branches_dir) {
        for entry in read.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                if let Some(name) = entry.file_name().to_str() {
                    branches.insert(name.to_string());
                }
            }
        }
    }
    let handler = VersionServiceHandler::new(
        Arc::clone(store),
        VersionServiceConfig {
            home: direct_home.source.clone(),
            workspace,
            allowed_sources: branches.clone(),
            allowed_targets: branches,
            fork_prefix: "child-".into(),
            mount_bases,
            checkpoint_mounts,
            installation_id: home.installation_id,
            max_candidates: 32,
            max_diff_entries: 200_000,
        },
    )?;
    supervisor
        .spawn(NativeTaskHandlerPlugin, Arc::new(handler))
        .await?;
    Ok(())
}
