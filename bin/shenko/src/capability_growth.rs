//! Live capability-growth backend: isolated build -> verified WASI install.

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use shenko_exec_host::{
    BuildProvider, WasiPluginBuildSpec,
    capability_growth::{CapabilityGrowthBackend, CapabilityGrowthBuildRequest},
};
use shenko_kernel::Supervisor;
use shenko_node::PackageDeclaration;
use shenko_store::Store;
use shenko_types::plugin_runtime::PluginRootPhase;
use shenko_wasm::WasiPluginInstallRequest;
use std::{path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;

use crate::{node_sync, plugin_root};

pub struct LiveCapabilityGrowthBackend {
    store: Arc<Store>,
    data_dir: PathBuf,
    supervisor: Supervisor,
}

impl LiveCapabilityGrowthBackend {
    pub fn new(store: Arc<Store>, data_dir: PathBuf, supervisor: &Supervisor) -> Self {
        Self {
            store,
            data_dir,
            supervisor: Supervisor {
                lifecycle: supervisor.lifecycle.clone(),
                plugins: supervisor.plugins.clone(),
                runtime: supervisor.runtime.clone(),
                hooks: supervisor.hooks.clone(),
                policy: supervisor.policy.clone(),
                errors: supervisor.errors.clone(),
            },
        }
    }
}

#[async_trait]
impl CapabilityGrowthBackend for LiveCapabilityGrowthBackend {
    async fn build_install(
        &self,
        request: &CapabilityGrowthBuildRequest,
        cancellation: &CancellationToken,
    ) -> Result<serde_json::Value> {
        ensure!(
            !cancellation.is_cancelled(),
            "capability growth cancelled before build"
        );
        let builder = BuildProvider::new(request.repo_root.clone())
            .with_worktree_parent(self.data_dir.join("builds").join("worktrees"));
        let workspace = builder
            .create_worktree(
                &format!("capability-growth/{}", shenko_types::ids::EntityId::new()),
                "HEAD",
            )
            .await?;
        let spec = WasiPluginBuildSpec {
            plugin_name: request.plugin_name.clone(),
            version: request.version.clone(),
            package: request.package.clone(),
            binary_name: request.binary_name.clone(),
            target: request.target.clone(),
            release: request.release,
            target_parent: Some(self.data_dir.join("builds").join("targets")),
            extra_args: request.extra_args.clone(),
        };
        let receipt = builder.build_wasi_plugin(&workspace, &spec).await?;
        if let Some(expected) = &request.expected_digest {
            ensure!(
                expected == &receipt.artifact_digest,
                "built artifact digest differs from the requested identity"
            );
        }
        if let Some(expected) = &request.expected_sha256 {
            ensure!(
                expected == &receipt.artifact_sha256,
                "built artifact sha256 differs from the requested provenance"
            );
        }
        if cancellation.is_cancelled() {
            let _ = builder.remove_worktree(&workspace).await;
            anyhow::bail!("capability growth cancelled after build; candidate was not installed");
        }
        let capabilities: PackageDeclaration = serde_json::from_value(request.capabilities.clone())
            .context("invalid capability declaration for built plugin")?;
        let mut node = node_sync::open_node(&self.data_dir, &self.store)?;
        let installed = plugin_root::install_live_wasi_plugin(
            &self.supervisor,
            &self.store,
            &mut node,
            &self.data_dir.join("tools"),
            &WasiPluginInstallRequest {
                name: request.plugin_name.clone(),
                version: request.version.clone(),
                entrypoint: request.entrypoint.clone(),
                source: shenko_wasm::ToolSource {
                    uri: request.source_uri.clone(),
                    release: request.source_release.clone(),
                    provenance: request.source_provenance.clone(),
                },
                license: request.license.clone(),
                expected_digest: Some(receipt.artifact_digest.clone()),
                expected_sha256: Some(receipt.artifact_sha256.clone()),
                artifact_path: receipt.artifact_path.clone(),
                capabilities,
                sync_environment: request.sync_environment,
            },
            request.description.clone(),
            Vec::new(),
        )
        .await?;
        let retirement = self
            .supervisor
            .spawn(
                plugin_root::PluginRootLifecyclePlugin,
                plugin_root::PluginRootRetirement {
                    store: Arc::clone(&self.store),
                    installation_id: installed.installation_id,
                    runtime_generation: installed.runtime_generation.clone(),
                    reason: "the runtime withdrew a capability-growth candidate".into(),
                    artifact_retained: true,
                },
            )
            .await?;
        drop(retirement);
        if let Err(error) = builder.remove_worktree(&workspace).await {
            tracing::warn!(%error, "capability-growth candidate installed but worktree cleanup failed");
        }
        ensure!(
            self.store
                .plugin_root_record(installed.installation_id)?
                .is_some_and(|record| record.phase == PluginRootPhase::Attached),
            "installed capability-growth candidate is not durably attached"
        );
        Ok(serde_json::json!({
            "build": receipt,
            "installation_id": installed.installation_id,
            "plugin_id": installed.plugin_id,
            "unit_id": installed.installed.unit_id,
            "artifact_digest": installed.installed.digest,
        }))
    }
}
