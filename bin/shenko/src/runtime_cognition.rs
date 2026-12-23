//! Cognition installation and native readers over the existing Node authority.
use std::{path::Path, sync::Arc};

use anyhow::{Context as _, Result};
use tracing::info;

use crate::{compat, node_sync, obelisk};

/// How often the running service compares its registries and its Node with the
/// facts it last rendered.
const REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// The registries that `self://runtime/capabilities` and the native contracts
/// are rendered from.
pub(crate) struct RuntimeFacts {
    pub(crate) runtime: Arc<shenko_kernel::PluginRuntime>,
    pub(crate) native_child: Arc<shenko_subject::NativeChildService>,
    pub(crate) cognition: Arc<shenko_awareness_core::CognitionCatalog>,
    pub(crate) self_knowledge: Arc<shenko_awareness_core::SelfKnowledgeProvider>,
}

impl RuntimeFacts {
    fn refresh(&self) -> Result<()> {
        let (direct, child_only) = self.native_child.definitions_by_caller();
        self.self_knowledge.install_runtime_capabilities(&direct, &child_only, &self.cognition.units()?);
        let contracts: Vec<shenko_awareness_core::SelfContractRecord> = self.native_child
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
        self.self_knowledge.install_contracts(&contracts);
        // The live agent-visible capability catalog names what this
        // process currently offers; the snapshot is a registry view, not
        // a product list.
        self.self_knowledge.install_agent_capabilities(&self.runtime.agent_capabilities());
        Ok(())
    }

    /// What the rendered facts depend on. The Node token also covers a unit
    /// that another process imported, enabled or disabled.
    fn token(&self) -> Result<(u64, u64, (i64, u64))> {
        Ok((self.native_child.registry_revision(), self.runtime.revision(),
            self.cognition.node().lock().change_token()?))
    }

    /// Render again whenever an adapter generation, a provider or an
    /// installed unit changes, until `cancel` ends the run.
    pub(crate) fn watch(self, cancel: &tokio_util::sync::CancellationToken) -> tokio::task::JoinHandle<()> {
        let facts = Arc::new(self);
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let mut rendered = None;
            loop {
                let reader = Arc::clone(&facts);
                // Node reads can wait for a writer in another process.
                let pass = tokio::task::spawn_blocking(move || -> Result<_> {
                    let token = reader.token()?;
                    if rendered != Some(token) { reader.refresh()?; }
                    Ok(token)
                }).await.map_err(anyhow::Error::from).and_then(std::convert::identity);
                match pass {
                    Ok(token) => rendered = Some(token),
                    Err(error) => tracing::warn!(error = %format!("{error:#}"),
                        "runtime capability facts could not be read; keeping the previous view"),
                }
                if cancel.run_until_cancelled(tokio::time::sleep(REFRESH_INTERVAL)).await.is_none() { break; }
            }
        })
    }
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
    // A shipped seed is bootstrap material, not authority over this
    // installation. A unit that is already installed keeps its own
    // version, its enable state and its observations.
    let installed_units: std::collections::HashSet<String> = cognition
        .units()?
        .into_iter()
        .map(|unit| unit.unit_id)
        .collect();
    for package in shenko_awareness_core::seed_packages()? {
        if installed_units.contains(&package.unit_id) {
            info!(unit = %package.unit_id, revision = %package.revision, "cognition seed already installed; keeping the installation's own version");
            continue;
        }
        cognition.install(&package, &cognition_root)?;
        info!(unit = %package.unit_id, revision = %package.revision, "cognition seed installed");
    }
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
    RuntimeFacts {
        runtime: Arc::clone(&supervisor.runtime),
        native_child: Arc::clone(native_child),
        cognition: Arc::clone(&cognition),
        self_knowledge: Arc::clone(self_knowledge),
    }.refresh()?;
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
