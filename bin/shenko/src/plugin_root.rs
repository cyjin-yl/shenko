//! The durable plugin-root lifecycle of an installed definition, plus the
//! zero-restart live WASI self-plugin controller (V1-05).
//!
//! The live plugin registry (`PLUGIN_RUNTIME_SERVICE`) is a projection of this
//! process; the durable record in `Store` is what survives a crash.
//!
//! * `PluginRootLifecyclePlugin` records the retirement of startup-installed
//!   definitions (e.g. `workspace_tools`) when the runtime tears down.
//! * `WasiToolPlugin` + [`install_live_wasi_plugin`] + [`LiveWasiPluginHandle`]
//!   wire the full live self-plugin chain in a single running runtime session
//!   without process restart:
//!   1. Verify exact WASI preview1 binary bytes, ABI, imports, and CAS digest.
//!   2. Import into `Node` and pin the locked environment generation.
//!   3. Commit durable `prepare_plugin_root` bound via `PluginArtifactBinding::StoreCas`.
//!   4. Spawn `WasiToolPlugin` onto the live `Supervisor`, publishing provider,
//!      capability, and help into `PLUGIN_RUNTIME_SERVICE` immediately.
//!   5. Commit durable `publish_plugin_root` and `attach_plugin_root` (rolling
//!      back the live fiber on error so no unattached live provider lingers).
//!   6. Transition provider health to `ProviderHealth::Healthy` only after real
//!      execution succeeds (`mark_verified_healthy`).
//!   7. Retire cleanly on fault (`retire_and_rollback`): withdraw live
//!      registrations through Cordis's cleanup barrier, roll back the Node
//!      environment generation / disable the tool unit, and commit durable
//!      `retire_plugin_root` while keeping CAS bytes and prior receipts readable.

pub mod control;

use std::borrow::Cow;
use std::collections::{HashMap, hash_map::Entry};
use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use cordis_core::{Context, FiberHandle, InjectSpec, Plugin};
use parking_lot::Mutex;
use shenko_kernel::Supervisor;
use shenko_kernel::runtime::{
    CapabilityRegistration, GenerationRegistrations, HelpRegistration, PLUGIN_RUNTIME_SERVICE,
    PluginRuntime, ProviderRegistration,
};
use shenko_node::Node;
use shenko_node::units::{PluginGenerationWitness, PluginLoadSelection};
use shenko_store::Store;
use shenko_types::effect::{
    CancelContract, CheckpointContract, EffectActionKind, EffectContract, EffectContractBuilder,
    ExternalEffect, GuaranteeBasis, IdempotencyGuarantee, LifecycleContract, ResourceAccess,
};
use shenko_types::ids::{EntityId, RuntimeGeneration};
use shenko_types::object::{ArtifactRef, Digest, ObjectRef, SchemaRef, VersionedRef};
use shenko_types::plugin_runtime::{
    OperationEffectView, PluginArtifactBinding, PluginAttachRequest, PluginPrepareRequest,
    PluginPublishRequest, PluginRetireRequest, PluginRootIdentity, PluginRootPhase,
    PluginRootRecord, ProviderHealth,
};
use shenko_wasm::{
    CasToolContentStore, InstalledWasiPlugin, ToolAbi, ToolDescriptor, ToolRecord,
    WasiPluginInstallRequest, declaration_import_problems, install_wasi_plugin,
    retire_wasi_tool_unit, selected_installed_tools, tool_module_with_store,
};
use tokio_util::sync::CancellationToken;

/// One installed definition's retirement.
pub struct PluginRootRetirement {
    /// The store that owns the durable lifecycle record.
    pub store: Arc<Store>,
    /// The installation this retirement belongs to.
    pub installation_id: EntityId,
    /// The process generation that withdrew the definition.
    pub runtime_generation: RuntimeGeneration,
    /// Why the runtime withdrew the definition.
    pub reason: String,
    /// Whether the Node installation still retains the implementation.
    pub artifact_retained: bool,
}

/// Records the retirement of one installed definition when the runtime
/// withdraws it.
pub struct PluginRootLifecyclePlugin;

impl Plugin for PluginRootLifecyclePlugin {
    type Config = PluginRootRetirement;
    type Input = PluginRootRetirement;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("shenko.plugin-root.lifecycle")
    }

    fn inject(&self) -> InjectSpec {
        InjectSpec::none()
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, config: &Self::Input) -> Result<(), Self::ApplyError> {
        let store = Arc::clone(&config.store);
        let installation_id = config.installation_id;
        let runtime_generation = config.runtime_generation.clone();
        let reason = config.reason.clone();
        let artifact_retained = config.artifact_retained;
        ctx.effect_sync(move || {
            store
                .retire_plugin_root(
                    installation_id,
                    &PluginRetireRequest {
                        runtime_generation,
                        reason,
                        artifact_retained,
                        evidence: Vec::new(),
                    },
                )
                .map(|_| ())
                // The cleanup boundary reports a returned error and takes a
                // standard error: the store's own error carries the detail.
                .map_err(std::io::Error::other)
        })
        .map_err(std::io::Error::other)?;
        Ok(())
    }
}

/// Configuration for registering one verified WASI tool plugin live on
/// `PLUGIN_RUNTIME_SERVICE` with generation-scoped teardown.
#[derive(Debug, Clone)]
pub struct WasiToolPluginConfig {
    pub plugin_id: EntityId,
    pub tool_name: String,
    pub version: String,
    pub provider_id: String,
    pub capability_id: String,
    pub description: String,
    pub implementation: VersionedRef,
    pub operations: Vec<OperationEffectView>,
}

/// Cordis plugin that publishes a verified WASI tool into the live
/// `PLUGIN_RUNTIME_SERVICE` and withdraws its exact generation tokens on
/// teardown, without requiring a process restart.
pub struct WasiToolPlugin;

impl Plugin for WasiToolPlugin {
    type Config = WasiToolPluginConfig;
    type Input = WasiToolPluginConfig;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("shenko.wasi-tool.live")
    }

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(PLUGIN_RUNTIME_SERVICE)
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, config: &Self::Input) -> Result<(), Self::ApplyError> {
        let runtime = ctx
            .try_service::<PluginRuntime>()
            .map_err(std::io::Error::other)?;
        let mut regs = GenerationRegistrations::new();

        let provider_handle = runtime
            .register_provider(ProviderRegistration {
                provider_id: config.provider_id.clone(),
                kind: "wasi.tool".into(),
                version: config.version.clone(),
                plugin_id: config.plugin_id,
                implementation: config.implementation.clone(),
                description: config.description.clone(),
                operations: config.operations.clone(),
                capabilities: vec![config.capability_id.clone()],
                // Installed until real execution succeeds (`mark_verified_healthy`).
                health: ProviderHealth::Installed,
            })
            .map_err(std::io::Error::other)?;
        regs.record_provider(provider_handle);

        let capability_handle = match runtime.register_capability(CapabilityRegistration {
            capability_id: config.capability_id.clone(),
            version: config.version.clone(),
            description: config.description.clone(),
            plugin_id: config.plugin_id,
            provider_id: Some(config.provider_id.clone()),
            enabled: true,
        }) {
            Ok(handle) => handle,
            Err(error) => {
                regs.withdraw(&runtime);
                return Err(std::io::Error::other(error));
            }
        };
        regs.record_capability(capability_handle);

        let help_handle = match runtime.register_help(HelpRegistration {
            capability_id: config.capability_id.clone(),
            version: config.version.clone(),
            purpose: config.description.clone(),
            key_methods: vec![format!("wasi.exec {}", config.tool_name)],
            applies_when: vec![format!(
                "when the runtime needs WASI tool `{}` ({})",
                config.tool_name, config.version
            )],
            does_not_apply_when: vec![
                "when the plugin installation is retired or detached".into(),
            ],
            schema_help: Some(format!(
                "delegate:wasi.exec:2 {{\"tool\":\"{}@{}\",\"args\":[],\"mount_profile\":\"read_only\"}}",
                config.tool_name, config.version
            )),
            limitations: vec![
                "executes strictly inside WasmRuntime under admitted WASI preview1 capabilities"
                    .into(),
            ],
            recovery: Some(
                "retire the plugin installation to withdraw live registration and roll back the environment generation".into(),
            ),
            implementation: config.implementation.clone(),
        }) {
            Ok(handle) => handle,
            Err(error) => {
                regs.withdraw(&runtime);
                return Err(std::io::Error::other(error));
            }
        };
        regs.record_help(help_handle);

        let held = Arc::new(Mutex::new(regs));
        let runtime_for_drop = Arc::clone(&runtime);
        ctx.effect_sync(move || {
            let mut guard = held.lock();
            let _ = guard.withdraw(&runtime_for_drop);
            Ok::<(), std::io::Error>(())
        })
        .map_err(std::io::Error::other)?;
        Ok(())
    }
}

fn wasi_effect_contract(plugin_id: EntityId, implementation: VersionedRef) -> EffectContract {
    EffectContractBuilder::new(plugin_id, implementation, "wasi.exec.v2", 2)
        .resource(
            "wasm_module",
            "installed_tool_unit",
            ResourceAccess::Execute,
        )
        .resource(
            "managed_home_mounts",
            "mount_profile",
            ResourceAccess::ReadWrite,
        )
        .action(EffectActionKind::Cancel)
        .idempotency(IdempotencyGuarantee::None)
        .external_effect(ExternalEffect {
            kind: "guest_process".into(),
            description: "executes verified WASI preview1 module bytes inside WasmRuntime".into(),
            reversible: false,
            compensation_possible: false,
        })
        .cancel(CancelContract {
            can_cancel_before_start: true,
            can_cancel_in_flight: true,
            cancel_confirms_stopped: false,
            may_have_partial_effect: true,
        })
        .checkpoint(CheckpointContract {
            capturable: vec!["guest epoch checkpoint".into()],
            excluded: vec!["host mounts outside the declared closure".into()],
            coordinated: false,
            consistency: "guest_epoch".into(),
        })
        .lifecycle(LifecycleContract {
            on_upgrade: "an in-flight guest is not re-run; the attempt stays queryable".into(),
            on_uninstall:
                "live registration withdraws immediately and historical receipts stay readable"
                    .into(),
            on_crash: "in-flight attempt stays unknown until reconciled".into(),
            receipt_readable_after_removal: true,
        })
        .basis(GuaranteeBasis::ClaimOnly)
        .build()
}

fn wasi_tool_config(
    plugin_id: EntityId,
    tool_name: String,
    version: String,
    description: String,
    implementation: VersionedRef,
) -> WasiToolPluginConfig {
    let provider_id = format!("wasi.tool.{tool_name}");
    let capability_id = format!("wasi.tool.{tool_name}");
    WasiToolPluginConfig {
        plugin_id,
        tool_name,
        version: version.clone(),
        provider_id,
        capability_id,
        description: description.clone(),
        implementation: implementation.clone(),
        operations: vec![OperationEffectView {
            operation_name: "wasi.exec.v2".into(),
            effect_contract: wasi_effect_contract(plugin_id, implementation),
        }],
    }
}

struct SpawnAndPublishWasiTool<'a> {
    supervisor: &'a Supervisor,
    store: &'a Store,
    identity: &'a PluginRootIdentity,
    config: WasiToolPluginConfig,
    runtime_generation: &'a RuntimeGeneration,
    artifact: PluginArtifactBinding,
    reason: String,
    evidence: Vec<ObjectRef>,
}

/// Prepare, publish and attach one verified WASI tool on the live runtime.
/// The caller owns the returned fiber; a publication failure withdraws it
/// before returning so no unattached provider remains discoverable.
async fn spawn_and_publish_wasi_tool(
    request: SpawnAndPublishWasiTool<'_>,
) -> Result<(EntityId, FiberHandle)> {
    let SpawnAndPublishWasiTool { supervisor, store, identity, config, runtime_generation,
        artifact, reason, evidence } = request;
    let installation_id = identity.installation_id();
    store.prepare_plugin_root(
        identity,
        &PluginPrepareRequest {
            runtime_generation: runtime_generation.clone(),
            artifact,
            reason,
            evidence: evidence.clone(),
        },
    )?;
    let fiber = supervisor
        .spawn(WasiToolPlugin, config)
        .await
        .context("spawn live WasiToolPlugin onto Supervisor")?;
    let hook_digest = supervisor.hooks.snapshot().graph_digest().clone();
    let commit_result = (|| -> Result<()> {
        store.publish_plugin_root(
            installation_id,
            &PluginPublishRequest {
                runtime_generation: runtime_generation.clone(),
                observed_registry_revision: supervisor.runtime.revision(),
                observed_capability_revision: supervisor.runtime.capability_revision(),
                observed_hook_graph_digest: Some(hook_digest),
                reason: "published verified WASI tool to PLUGIN_RUNTIME_SERVICE".to_string(),
                evidence: evidence.clone(),
            },
        )?;
        store.attach_plugin_root(
            installation_id,
            &PluginAttachRequest {
                runtime_generation: runtime_generation.clone(),
                observed_registry_revision: supervisor.runtime.revision(),
                observed_capability_revision: supervisor.runtime.capability_revision(),
                reason: format!(
                    "attached verified WASI tool in runtime generation {}",
                    runtime_generation.0
                ),
                evidence,
            },
        )?;
        Ok(())
    })();
    if let Err(error) = commit_result {
        let rollback = supervisor.uninstall(&fiber).await;
        return Err(match rollback {
            Ok(()) => error,
            Err(rollback) => error.context(format!(
                "withdrawing unattached WASI tool also failed: {rollback}"
            )),
        });
    }
    Ok((installation_id, fiber))
}

/// Live handle to a WASI self-plugin that was verified in CAS, durably
/// `prepare -> publish -> attach`ed, and registered live on `Supervisor` without
/// restarting the process.
pub struct LiveWasiPluginHandle {
    pub installation_id: EntityId,
    pub plugin_id: EntityId,
    pub provider_id: String,
    pub capability_id: String,
    pub installed: InstalledWasiPlugin,
    pub runtime_generation: RuntimeGeneration,
    pub fiber: FiberHandle,
}

impl LiveWasiPluginHandle {
    /// Promote this live provider's health from `Installed` to `Healthy` after
    /// real execution through `WasiExecHandler` / `WasmRuntime` succeeded.
    pub fn mark_verified_healthy(&self, supervisor: &Supervisor) -> Result<()> {
        supervisor
            .runtime
            .set_provider_health(&self.provider_id, ProviderHealth::Healthy)
            .map_err(|error| anyhow::anyhow!("set live WASI provider healthy: {error}"))
    }

    /// Cleanly retire this live plugin on fault or explicit withdrawal:
    /// 1. Uninstall the Cordis fiber (immediately withdrawing provider,
    ///    capability, and help from `PLUGIN_RUNTIME_SERVICE`).
    /// 2. Roll back Node's environment generation (if there was a prior one)
    ///    and disable the tool unit while keeping artifact bytes retained.
    /// 3. Commit durable `PluginRootPhase::Retired` in `Store` while keeping
    ///    prior operation contracts and evidence receipts readable.
    pub async fn retire_and_rollback(
        &self,
        supervisor: &Supervisor,
        store: &Store,
        node: &mut Node,
        reason: impl Into<String>,
        evidence: Vec<ObjectRef>,
    ) -> Result<PluginRootRecord> {
        let reason = reason.into();
        // Freeze both Node fences in one read snapshot before the cleanup
        // await. The final mutation must use these exact original fences.
        let retirement = node.prepare_unit_retirement(&self.installed.unit_id)?;
        anyhow::ensure!(
            retirement.revision() == self.installed.version
                && retirement.artifact_digest() == &self.installed.unit_artifact_digest,
            "TOOL_RETIRE_VERSION_CHANGED: current tool identity differs from the owned live fiber"
        );
        let active = retirement.environment().map(|selector| selector.generation);
        let rollback = if active == self.installed.active_environment_generation {
            self.installed.previous_environment_generation
        } else {
            None
        };
        supervisor
            .uninstall(&self.fiber)
            .await
            .context("withdraw live WASI tool plugin fiber")?;
        retire_wasi_tool_unit(node, &retirement, rollback)
            .context("retire WASI tool unit and roll back Node environment")?;
        let retired = store.retire_plugin_root(
            self.installation_id,
            &PluginRetireRequest {
                runtime_generation: self.runtime_generation.clone(),
                reason,
                artifact_retained: true,
                evidence,
            },
        )?;
        Ok(retired)
    }
}

/// Execute the full live WASI self-plugin install & attachment sequence in the
/// current runtime session without restarting the process:
///
/// 1. Verify WASI preview1 binary bytes, ABI, imports, and CAS digest; import
///    into `Node` and pin the locked environment generation.
/// 2. Durable `prepare_plugin_root` with `PluginArtifactBinding::StoreCas`.
/// 3. Live `supervisor.spawn(WasiToolPlugin, ...)` publishing provider,
///    capability, and help onto `PLUGIN_RUNTIME_SERVICE`.
/// 4. Durable `publish_plugin_root` and `attach_plugin_root` recording the
///    observed registry/capability revisions and hook graph digest. If either
///    durable commit fails, the live fiber is uninstalled before returning.
pub async fn install_live_wasi_plugin(
    supervisor: &Supervisor,
    store: &Arc<Store>,
    node: &mut Node,
    tools_root: &Path,
    request: &WasiPluginInstallRequest,
    description: impl Into<String>,
    evidence: Vec<ObjectRef>,
) -> Result<LiveWasiPluginHandle> {
    let description = description.into();
    let installed = install_wasi_plugin(node, store, tools_root, request)?;
    let runtime_generation = supervisor.lifecycle.generation.clone();
    let provider_id = format!("wasi.tool.{}", installed.name);
    let capability_id = format!("wasi.tool.{}", installed.name);
    let plugin_id = EntityId::derived(
        "shenko.wasi-plugin/v1",
        format!("{}@{}", installed.unit_id, installed.version).as_bytes(),
    );
    let implementation = VersionedRef {
        artifact: ArtifactRef {
            digest: installed.digest.clone(),
            locator: installed.cas_object.locator.clone(),
        },
        symbol: "_start".into(),
        schema: SchemaRef {
            name: "wasi.preview1.command".into(),
            major: 1,
            digest: Digest::blake3(b"wasi.preview1.command/1"),
        },
    };
    let identity = PluginRootIdentity {
        unit_id: installed.unit_id.clone(),
        unit_revision: installed.version.clone(),
        unit_artifact_digest: installed.digest.clone(),
        plugin_id,
        implementation: implementation.clone(),
        provider_ids: vec![provider_id.clone()],
        capability_ids: vec![capability_id.clone()],
    };
    let config = wasi_tool_config(
        plugin_id,
        installed.name.clone(),
        installed.version.clone(),
        description,
        implementation,
    );
    let (installation_id, fiber) = spawn_and_publish_wasi_tool(
        SpawnAndPublishWasiTool {
            supervisor,
            store,
            identity: &identity,
            config,
            runtime_generation: &runtime_generation,
            artifact: PluginArtifactBinding::StoreCas {
                object: installed.cas_object.clone(),
            },
            reason: format!(
                "verified WASI preview1 artifact {}@{} in CAS ({})",
                installed.name, installed.version, installed.digest
            ),
            evidence,
        },
    )
    .await?;

    Ok(LiveWasiPluginHandle {
        installation_id,
        plugin_id,
        provider_id,
        capability_id,
        installed,
        runtime_generation,
        fiber,
    })
}

/// One installed WASI tool adopted from the Node installation authority at
/// startup. The fiber owns only this process generation's registrations;
/// historical operation and evidence rows remain in the Store after retirement.
pub struct InstalledWasiPluginHandle {
    pub installation_id: EntityId,
    pub plugin_id: EntityId,
    pub provider_id: String,
    pub capability_id: String,
    pub unit_id: String,
    pub unit_revision: String,
    pub artifact_digest: Digest,
    pub runtime_generation: RuntimeGeneration,
    pub fiber: FiberHandle,
    live: bool,
}

/// Stable identity of one live Node-authoritative WASI tool. The watcher
/// returns these after its initial reconciliation so startup can report the
/// adopted set without exposing ownership of the fibers.
#[derive(Debug, Clone)]
pub struct InstalledWasiPluginSnapshot {
    pub installation_id: EntityId,
    pub plugin_id: EntityId,
    pub provider_id: String,
    pub capability_id: String,
    pub unit_id: String,
    pub unit_revision: String,
    pub artifact_digest: Digest,
}

impl From<&InstalledWasiPluginHandle> for InstalledWasiPluginSnapshot {
    fn from(handle: &InstalledWasiPluginHandle) -> Self {
        Self {
            installation_id: handle.installation_id,
            plugin_id: handle.plugin_id,
            provider_id: handle.provider_id.clone(),
            capability_id: handle.capability_id.clone(),
            unit_id: handle.unit_id.clone(),
            unit_revision: handle.unit_revision.clone(),
            artifact_digest: handle.artifact_digest.clone(),
        }
    }
}

/// Load one selected, enabled WASI preview1 tool from the Node installation
/// authority and publish it through the same durable/live lifecycle used by a
/// fresh self-plugin install.
///
/// The Node loader is the read boundary: it resolves the active environment
/// pin (or the current enabled version when no generation is active), re-hashes
/// the retained unit bytes and returns the exact descriptor/artifact receipt.
/// `tool_module_with_store` then resolves inline or chunked module bytes and
/// re-inspects the real WASM ABI/imports. A selected corrupt or mismatched tool
/// fails startup instead of being published under an authored claim.
struct PreparedInstalledWasiPlugin {
    identity: PluginRootIdentity,
    config: WasiToolPluginConfig,
    runtime_generation: RuntimeGeneration,
    record: ToolRecord,
    load_receipt: ObjectRef,
}

fn prepare_installed_wasi_plugin(
    store: &Store,
    node: &Node,
    record: ToolRecord,
    runtime_generation: RuntimeGeneration,
) -> Result<PreparedInstalledWasiPlugin> {
    let content = CasToolContentStore::new(&store.cas);
    let expected = record
        .environment
        .as_ref()
        .map(|environment| PluginGenerationWitness {
            generation: environment.generation,
            digest: environment.digest.clone(),
            selector_revision: environment.selector_revision,
        });
    let selection = if expected.is_some() {
        PluginLoadSelection::Environment { expected }
    } else {
        PluginLoadSelection::Current { expected: None }
    };
    let loaded = node.load_installed_plugin_code(&record.unit_id, selection)?;
    let descriptor: ToolDescriptor = serde_json::from_value(
        loaded
            .descriptor()
            .config
            .get("tool")
            .cloned()
            .with_context(|| {
                format!(
                    "PLUGIN_LOAD_DESCRIPTOR:{}: missing tool manifest",
                    record.unit_id
                )
            })?,
    )
    .with_context(|| {
        format!(
            "PLUGIN_LOAD_DESCRIPTOR:{}: invalid tool manifest",
            record.unit_id
        )
    })?;
    ensure!(
        descriptor.name == record.name
            && descriptor.version == record.version
            && descriptor.abi == record.abi
            && descriptor.artifact.clone().unwrap_or_else(|| {
                shenko_wasm::ToolArtifactRef::node_inline(record.digest.clone(), 0, None)
            }) == record.artifact,
        "PLUGIN_LOAD_BINDING:{}: loaded descriptor disagrees with the selected tool record",
        record.unit_id
    );
    let (bytes, inspection) = tool_module_with_store(node, &record, &content)?;
    let module_digest = Digest::blake3(&bytes);
    ensure!(
        module_digest == record.artifact.digest && inspection.runnable,
        "PLUGIN_LOAD_HASH:{}: resolved module bytes do not match the selected artifact",
        record.unit_id
    );
    let capability_problems =
        declaration_import_problems(&record.capabilities.normalized(), &inspection.imports);
    ensure!(
        capability_problems.is_empty(),
        "PLUGIN_LOAD_BINDING:{}: {}",
        record.unit_id,
        capability_problems.join("; ")
    );
    let load_receipt = store
        .cas
        .seal_object(
            &serde_json::to_vec(loaded.receipt())?,
            "application/json",
            "plugin-load",
            "node-plugin-load-receipt",
            1,
        )?
        .object;
    let plugin_id = EntityId::derived(
        "shenko.wasi-plugin/v1",
        format!("{}@{}", record.unit_id, module_digest).as_bytes(),
    );
    let provider_id = format!("wasi.tool.{}", record.name);
    let capability_id = format!("wasi.tool.{}", record.name);
    let implementation = VersionedRef {
        artifact: ArtifactRef {
            digest: module_digest.clone(),
            locator: format!(
                "node-unit:{}@{}#{}",
                record.unit_id, record.version, module_digest
            ),
        },
        symbol: "_start".into(),
        schema: SchemaRef {
            name: "wasi.preview1.command".into(),
            major: 1,
            digest: Digest::blake3(b"wasi.preview1.command/1"),
        },
    };
    let identity = PluginRootIdentity {
        unit_id: record.unit_id.clone(),
        unit_revision: record.version.clone(),
        unit_artifact_digest: loaded.receipt().artifact_digest.clone(),
        plugin_id,
        implementation: implementation.clone(),
        provider_ids: vec![provider_id.clone()],
        capability_ids: vec![capability_id.clone()],
    };
    let config = wasi_tool_config(
        plugin_id,
        record.name.clone(),
        record.version.clone(),
        format!("Installed WASI tool {}@{}", record.name, record.version),
        implementation,
    );
    Ok(PreparedInstalledWasiPlugin {
        identity,
        config,
        runtime_generation,
        record,
        load_receipt,
    })
}

async fn publish_installed_wasi_plugin(
    supervisor: &Supervisor,
    store: &Store,
    prepared: PreparedInstalledWasiPlugin,
) -> Result<InstalledWasiPluginHandle> {
    let PreparedInstalledWasiPlugin {
        identity,
        config,
        runtime_generation,
        record,
        load_receipt,
    } = prepared;
    let plugin_id = identity.plugin_id;
    let provider_id = config.provider_id.clone();
    let capability_id = config.capability_id.clone();
    let (installation_id, fiber) = spawn_and_publish_wasi_tool(
        SpawnAndPublishWasiTool {
            supervisor,
            store,
            identity: &identity,
            config,
            runtime_generation: &runtime_generation,
            artifact: PluginArtifactBinding::InstallationUnit { retained: true },
            reason: format!(
                "Node loader verified selected WASI tool {}@{} ({})",
                record.name, record.version, identity.implementation.artifact.digest
            ),
            evidence: vec![load_receipt],
        },
    )
    .await?;
    Ok(InstalledWasiPluginHandle {
        installation_id,
        plugin_id,
        provider_id,
        capability_id,
        unit_id: record.unit_id,
        unit_revision: record.version,
        artifact_digest: record.digest,
        runtime_generation,
        fiber,
        live: true,
    })
}

async fn withdraw_installed_wasi_plugin(
    supervisor: &Supervisor,
    store: &Store,
    handle: &mut InstalledWasiPluginHandle,
) -> Result<()> {
    if handle.live {
        supervisor
            .uninstall(&handle.fiber)
            .await
            .context("withdraw installed WASI tool fiber")?;
        handle.live = false;
    }
    if store
        .plugin_root_record(handle.installation_id)?
        .is_some_and(|record| record.phase != PluginRootPhase::Retired)
    {
        store.retire_plugin_root(
            handle.installation_id,
            &PluginRetireRequest {
                runtime_generation: handle.runtime_generation.clone(),
                reason: "the Node selection withdrew the installed WASI tool".to_string(),
                artifact_retained: true,
                evidence: Vec::new(),
            },
        )?;
    }
    Ok(())
}

async fn reconcile_installed_wasi_plugins(
    supervisor: &Supervisor,
    store: &Store,
    node: &Mutex<Node>,
    active: &mut HashMap<String, InstalledWasiPluginHandle>,
) -> Result<Vec<InstalledWasiPluginSnapshot>> {
    let records = {
        let node = node.lock();
        selected_installed_tools(&node)?
    };
    let selected = records
        .into_iter()
        .filter(|record| record.abi == ToolAbi::WasiPreview1)
        .map(|record| (record.unit_id.clone(), record))
        .collect::<HashMap<_, _>>();

    let unit_ids = active.keys().cloned().collect::<Vec<_>>();
    for unit_id in unit_ids {
        let matches = selected.get(&unit_id).is_some_and(|record| {
            active.get(&unit_id).is_some_and(|handle| {
                handle.live
                    && handle.unit_revision == record.version
                    && handle.artifact_digest == record.digest
            })
        });
        if !matches {
            let handle = active
                .get_mut(&unit_id)
                .context("installed WASI handle disappeared during reconciliation")?;
            withdraw_installed_wasi_plugin(supervisor, store, handle).await?;
            active.remove(&unit_id);
        }
    }

    for (unit_id, record) in selected {
        if let Entry::Vacant(entry) = active.entry(unit_id) {
            let prepared = {
                let node = node.lock();
                prepare_installed_wasi_plugin(
                    store,
                    &node,
                    record,
                    supervisor.lifecycle.generation.clone(),
                )?
            };
            let handle = publish_installed_wasi_plugin(supervisor, store, prepared).await?;
            entry.insert(handle);
        }
    }
    Ok(active
        .values()
        .map(InstalledWasiPluginSnapshot::from)
        .collect())
}

/// Reconcile the live WASI tool set with the Node's selected installation
/// projection. Polling observes writes made by another CLI process as well as
/// in-process changes. The initial reconciliation completes before this
/// function returns, so a corrupt selected tool still fails startup.
pub async fn watch_installed_wasi_plugins(
    supervisor: &Supervisor,
    store: Arc<Store>,
    node: Arc<Mutex<Node>>,
    cancel: CancellationToken,
) -> Result<(
    Vec<InstalledWasiPluginSnapshot>,
    tokio::task::JoinHandle<Result<()>>,
)> {
    // Supervisor is a bundle of Arc authorities. Keep those exact handles in
    // the polling task instead of introducing a second registry or Store.
    let supervisor = Supervisor {
        lifecycle: supervisor.lifecycle.clone(),
        plugins: supervisor.plugins.clone(),
        runtime: supervisor.runtime.clone(),
        hooks: supervisor.hooks.clone(),
        policy: supervisor.policy.clone(),
        errors: supervisor.errors.clone(),
    };
    let shutdown = supervisor.lifecycle.shutdown_token();
    let mut active = HashMap::new();
    let initial =
        match reconcile_installed_wasi_plugins(&supervisor, &store, &node, &mut active).await {
            Ok(snapshots) => snapshots,
            Err(error) => {
                for handle in active.values_mut() {
                    let _ = withdraw_installed_wasi_plugin(&supervisor, &store, handle).await;
                }
                return Err(error);
            }
        };
    let worker_cancel = cancel.clone();
    let worker = tokio::spawn(async move {
        let mut active = active;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // The projection reads every retained unit version. Re-run it only
        // after the Node file changed, or after a failed pass.
        let mut reconciled_at = None;
        loop {
            tokio::select! {
                biased;
                _ = worker_cancel.cancelled() => break,
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {}
            }
            let token = match node.lock().change_token() {
                Ok(token) => token,
                Err(error) => {
                    tracing::warn!(%error, "installed WASI watcher could not read the Node change token; retrying");
                    continue;
                }
            };
            if reconciled_at == Some(token) {
                continue;
            }
            match reconcile_installed_wasi_plugins(&supervisor, &store, &node, &mut active).await {
                Ok(_) => reconciled_at = Some(token),
                Err(error) => {
                    reconciled_at = None;
                    tracing::error!(
                        %error,
                        "installed WASI reconciliation failed; retaining ownership for retry"
                    );
                }
            }
        }
        let mut first_error = None;
        for handle in active.values_mut() {
            if let Err(error) = withdraw_installed_wasi_plugin(&supervisor, &store, handle).await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    });
    Ok((initial, worker))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::ensure;
    use shenko_exec_host::WasiExecHandler;
    use shenko_exec_host::build_provider::BuildProvider;
    use shenko_kernel::task::{ChildToolCall, NativeTaskHandler};
    use shenko_subject::{NativeChildPlugin, NativeChildService, NativeTaskHandlerPlugin};
    use shenko_wasm::ToolSource;
    use shenko_types::commit::CommitRef;
    use shenko_types::ids::{BranchId, ControllerEpoch, LedgerSeq, RecordRevision};
    use shenko_types::operation::{AuthorityRef, OperationOutcome, OperationState};
    use shenko_types::plugin_runtime::PluginRootPhase;
    use shenko_types::subject::{
        GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState,
    };
    use shenko_types::task::TaskRecord;

    fn git_ok(dir: &Path, args: &[&str]) -> Result<String> {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Shenko Test")
            .env("GIT_AUTHOR_EMAIL", "test@shenko.local")
            .env("GIT_COMMITTER_NAME", "Shenko Test")
            .env("GIT_COMMITTER_EMAIL", "test@shenko.local")
            .output()?;
        ensure!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn encode_leb_u32(mut value: u32, out: &mut Vec<u8>) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    fn encode_wasm_section(id: u8, body: &[u8], out: &mut Vec<u8>) {
        out.push(id);
        encode_leb_u32(body.len() as u32, out);
        out.extend_from_slice(body);
    }

    fn encode_wasm_str(text: &str, out: &mut Vec<u8>) {
        encode_leb_u32(text.len() as u32, out);
        out.extend_from_slice(text.as_bytes());
    }

    /// Encode a real runnable WASI preview1 command module that emits `payload`
    /// to stdout via `wasi_snapshot_preview1.fd_write`.
    fn real_wasi_stdout_module(payload: &[u8]) -> Vec<u8> {
        let mut wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        let types = vec![2, 0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f, 0x60, 0, 0];
        encode_wasm_section(1, &types, &mut wasm);

        let mut imports = vec![1];
        encode_wasm_str("wasi_snapshot_preview1", &mut imports);
        encode_wasm_str("fd_write", &mut imports);
        imports.extend_from_slice(&[0x00, 0x00]);
        encode_wasm_section(2, &imports, &mut wasm);

        encode_wasm_section(3, &[1, 1], &mut wasm);
        encode_wasm_section(5, &[1, 0x00, 1], &mut wasm);

        let mut exports = vec![2];
        encode_wasm_str("memory", &mut exports);
        exports.extend_from_slice(&[0x02, 0]);
        encode_wasm_str("_start", &mut exports);
        exports.extend_from_slice(&[0x00, 1]);
        encode_wasm_section(7, &exports, &mut wasm);

        let func_body = vec![0, 0x41, 1, 0x41, 0, 0x41, 1, 0x41, 8, 0x10, 0, 0x1a, 0x0b];
        let mut code = vec![1];
        encode_leb_u32(func_body.len() as u32, &mut code);
        code.extend_from_slice(&func_body);
        encode_wasm_section(10, &code, &mut wasm);

        let mut data_bytes = Vec::with_capacity(16 + payload.len());
        data_bytes.extend_from_slice(&16u32.to_le_bytes());
        data_bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        data_bytes.extend_from_slice(&[0u8; 8]);
        data_bytes.extend_from_slice(payload);
        let mut data = vec![1, 0x00, 0x41, 0, 0x0b];
        encode_leb_u32(data_bytes.len() as u32, &mut data);
        data.extend_from_slice(&data_bytes);
        encode_wasm_section(11, &data, &mut wasm);
        wasm
    }

    fn init_subject_store(
        store: &Store,
        generation: &RuntimeGeneration,
    ) -> Result<(TaskRecord, AuthorityRef)> {
        let ledger_id = store.ledger.ledger_id();
        let agent_id = EntityId::new();
        let genesis_id = EntityId::new();
        let installation_id = EntityId::new();
        let seal = |value: &serde_json::Value| -> Result<ObjectRef> {
            Ok(store
                .cas
                .seal_object(
                    &serde_json::to_vec(value)?,
                    "application/json",
                    "test",
                    "json",
                    1,
                )?
                .object)
        };
        let seed_manifest = seal(&serde_json::json!({ "kind": "seed_manifest" }))?;
        let genesis = SubjectGenesis {
            genesis_id,
            subject_id: agent_id,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: seed_manifest.clone(),
            initial_profile_ref: seal(&serde_json::json!({ "kind": "model_profile" }))?,
            home_manifest_ref: seal(&serde_json::json!({ "kind": "home" }))?,
            bootstrap_event_ref: seal(&serde_json::json!({
                "event": "bootstrap",
                "kind": "genesis",
                "installation_id": installation_id,
                "seed_manifest_ref": seed_manifest,
            }))?,
            created_commit: CommitRef::new(ledger_id, LedgerSeq(0)),
        };
        let first_step_id = EntityId::new();
        let branch_id = BranchId::new();
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id,
            branch_id: branch_id.clone(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: generation.clone(),
            genesis_ref: GenesisRef {
                ledger_id,
                genesis_id,
            },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: CommitRef::new(ledger_id, LedgerSeq(0)),
            next_step_id: first_step_id,
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
        let first_step = SubjectStep {
            step_id: first_step_id,
            branch_id: branch_id.clone(),
            step_no: 1,
            expected_parent_commit: genesis.created_commit,
            controller_epoch: ControllerEpoch(1),
            software_generation: generation.clone(),
            state: SubjectStepState::Planned,
            input_plan_ref: None,
            context_revision: None,
            active_request_id: None,
            active_attempt_id: None,
            model_result_ref: None,
            model_outcome_ref: None,
            decision_ref: None,
            commit_ref: None,
            retry_reason_ref: None,
            record_revision: RecordRevision(0),
            created_by_step_id: None,
        };
        let root_task = TaskRecord::subject_root(
            head.subject_root_task_id,
            agent_id,
            seed_manifest,
            genesis.created_commit,
        );
        store.initialize_genesis_with(&genesis, &head, &first_step, &root_task, None)?;
        store.start_subject_dispatcher()?;
        let authority = AuthorityRef {
            delegation_id: root_task.task_id,
            delegation_revision: RecordRevision(0),
            decision_ref: EntityId(branch_id.0),
        };
        Ok((root_task, authority))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_adopts_selected_node_wasi_plugin_and_retires_durably() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("shenko-node-plugin-startup-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let outcome = async {
            let generation = RuntimeGeneration::new("gen-node-plugin-startup");
            let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
            let (_root_task, _authority) = init_subject_store(&store, &generation)?;
            let mut node = crate::node_sync::open_node(&dir, &store)?;
            let wasm = real_wasi_stdout_module(b"startup_plugin_ok\n");
            let artifact_path = dir.join("startup-plugin.wasm");
            std::fs::write(&artifact_path, &wasm)?;
            let installed = install_wasi_plugin(
                &mut node,
                &store,
                &dir.join("tools"),
                &WasiPluginInstallRequest {
                    name: "startup-plugin".into(),
                    version: "0.1.0".into(),
                    entrypoint: "/tools/startup-plugin".into(),
                    source: ToolSource {
                        uri: format!("file://{}", artifact_path.display()),
                        release: "0.1.0".into(),
                        provenance: "node-startup-loader-test".into(),
                    },
                    license: Some("MIT".into()),
                    expected_digest: Some(Digest::blake3(&wasm)),
                    expected_sha256: None,
                    artifact_path: artifact_path.clone(),
                    capabilities: shenko_node::PackageDeclaration::unrecorded(),
                    sync_environment: true,
                },
            )?;
            drop(node);

            let supervisor = Supervisor::new(generation.clone());
            supervisor.publish_services().await?;
            let node = Arc::new(Mutex::new(crate::node_sync::open_node(&dir, &store)?));
            let cancel = CancellationToken::new();
            let (handles, watcher) = watch_installed_wasi_plugins(
                &supervisor,
                Arc::clone(&store),
                Arc::clone(&node),
                cancel.clone(),
            )
            .await?;
            ensure!(
                handles.len() == 1,
                "selected installed tool was not adopted"
            );
            let handle = &handles[0];
            ensure!(handle.unit_id == installed.unit_id);
            let runtime = supervisor.context().try_service::<PluginRuntime>()?;
            ensure!(
                runtime
                    .capability(&handle.capability_id)
                    .is_some_and(|entry| entry.enabled)
            );
            ensure!(runtime.provider(&handle.provider_id).is_some());
            ensure!(runtime.help(&handle.capability_id).is_some());
            let attached = store
                .plugin_root_record(handle.installation_id)?
                .context("attached plugin-root record missing")?;
            ensure!(attached.phase == PluginRootPhase::Attached);
            ensure!(attached.admits_new_calls(&generation));
            ensure!(store.plugin_root_admissions(handle.installation_id)?.len() == 3);

            // A second Node connection models another CLI process writing
            // the installation authority while this runtime stays live.
            let mut writer = crate::node_sync::open_node(&dir, &store)?;
            writer.handle_unit_request(shenko_node::UnitRequest::SetEnabled {
                unit_id: installed.unit_id.clone(),
                enabled: false,
            })?;
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if runtime.capability(&handle.capability_id).is_none()
                        && store
                            .plugin_root_record(handle.installation_id)?
                            .is_some_and(|record| record.phase == PluginRootPhase::Retired)
                    {
                        return Ok::<(), anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "timed out withdrawing disabled WASI tool: capability={:?}, record={:?}",
                    runtime.capability(&handle.capability_id),
                    store
                        .plugin_root_record(handle.installation_id)
                        .ok()
                        .flatten()
                )
            })??;
            let withdrawn = store
                .plugin_root_record(handle.installation_id)?
                .context("withdrawn plugin-root record missing")?;
            ensure!(withdrawn.phase == PluginRootPhase::Retired);
            ensure!(store.plugin_root_admissions(handle.installation_id)?.len() == 4);

            writer.handle_unit_request(shenko_node::UnitRequest::SetEnabled {
                unit_id: installed.unit_id.clone(),
                enabled: true,
            })?;
            let replacement_generation = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let attached = store.plugin_root_records(Some(PluginRootPhase::Attached), 8)?;
                    if runtime
                        .capability(&handle.capability_id)
                        .is_some_and(|entry| entry.enabled)
                        && attached
                            .iter()
                            .any(|record| record.installation_id == handle.installation_id)
                    {
                        return Ok::<u64, anyhow::Error>(
                            attached
                                .into_iter()
                                .find(|record| record.installation_id == handle.installation_id)
                                .context("replacement plugin-root record missing")?
                                .generation,
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "timed out republishing re-enabled WASI tool: capability={:?}, records={:?}",
                    runtime.capability(&handle.capability_id),
                    store.plugin_root_records(None, 8).ok()
                )
            })??;

            let wasm_v2 = real_wasi_stdout_module(b"startup_plugin_v2\n");
            let artifact_path_v2 = dir.join("startup-plugin-v2.wasm");
            std::fs::write(&artifact_path_v2, &wasm_v2)?;
            let installed_v2 = install_wasi_plugin(
                &mut writer,
                &store,
                &dir.join("tools"),
                &WasiPluginInstallRequest {
                    name: "startup-plugin".into(),
                    version: "0.2.0".into(),
                    entrypoint: "/tools/startup-plugin".into(),
                    source: ToolSource {
                        uri: format!("file://{}", artifact_path_v2.display()),
                        release: "0.2.0".into(),
                        provenance: "node-startup-loader-upgrade-test".into(),
                    },
                    license: Some("MIT".into()),
                    expected_digest: Some(Digest::blake3(&wasm_v2)),
                    expected_sha256: None,
                    artifact_path: artifact_path_v2.clone(),
                    capabilities: shenko_node::PackageDeclaration::unrecorded(),
                    sync_environment: true,
                },
            )?;
            let v2_installation = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let attached = store.plugin_root_records(Some(PluginRootPhase::Attached), 8)?;
                    if runtime
                        .capability(&handle.capability_id)
                        .is_some_and(|entry| entry.enabled && entry.version == "0.2.0")
                        && attached.iter().any(|record| {
                            record.identity.unit_id == installed_v2.unit_id
                                && record.identity.unit_revision == "0.2.0"
                        })
                    {
                        return Ok::<EntityId, anyhow::Error>(
                            attached
                                .into_iter()
                                .find(|record| {
                                    record.identity.unit_id == installed_v2.unit_id
                                        && record.identity.unit_revision == "0.2.0"
                                })
                                .context("v2 plugin-root record missing")?
                                .installation_id,
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "timed out adopting environment-selected v2: capability={:?}, records={:?}",
                    runtime.capability(&handle.capability_id),
                    store.plugin_root_records(None, 8).ok()
                )
            })??;

            cancel.cancel();
            watcher.await??;
            supervisor.stop().await?;
            let retired = store
                .plugin_root_record(handle.installation_id)?
                .context("retired plugin-root record missing")?;
            ensure!(retired.phase == PluginRootPhase::Retired);
            ensure!(retired.generation == replacement_generation);
            ensure!(retired.evidence_retained);
            ensure!(store.plugin_root_admissions(handle.installation_id)?.len() == 8);
            let retired_v2 = store
                .plugin_root_record(v2_installation)?
                .context("retired v2 plugin-root record missing")?;
            ensure!(retired_v2.phase == PluginRootPhase::Retired);
            ensure!(retired_v2.evidence_retained);
            ensure!(store.plugin_root_admissions(v2_installation)?.len() == 4);
            ensure!(store.cas.read_object(&installed.cas_object.digest)? == wasm);
            ensure!(store.cas.read_object(&installed_v2.cas_object.digest)? == wasm_v2);
            Ok(())
        }
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        outcome
    }

    /// Deterministic native-entry lifecycle regression using a generated WASI
    /// stdout fixture. This exercises real Store/Node/Cordis/WasmRuntime effects;
    /// it does not prove a model authored, compiled or improved a plugin.
    #[tokio::test(flavor = "current_thread")]
    async fn native_wasi_plugin_control_installs_executes_and_retires_without_restart() -> Result<()>
    {
        let dir = std::env::temp_dir().join(format!("shenko-v1-05-e2e-{}", EntityId::new()));
        std::fs::create_dir_all(dir.join("home"))?;
        let outcome = async {
            let gen_live = RuntimeGeneration::new("gen-live-v105");
            let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
            let (root_task, authority) = init_subject_store(&store, &gen_live)?;
            let mut node = crate::node_sync::open_node(&dir, &store)?;

            // Boot ONE live runtime session (Supervisor + PLUGIN_RUNTIME_SERVICE + WasiExecHandler).
            let supervisor = Supervisor::new(gen_live.clone());
            supervisor.publish_services().await?;
            supervisor
                .runtime
                .attach_hook_graph(Arc::clone(&supervisor.hooks));
            supervisor
                .spawn(NativeChildPlugin, (Arc::clone(&store), gen_live.clone()))
                .await?;
            let mut home_mount = shenko_wasm::MountSpec::new(
                dir.join("home"),
                "/home",
                shenko_wasm::MountMode::ReadOnly,
                true,
                false,
            );
            home_mount.withdraw_write();
            let wasi_handler: Arc<dyn NativeTaskHandler> = Arc::new(WasiExecHandler::new(
                Arc::clone(&store),
                vec![home_mount],
                dir.clone(),
            ));
            supervisor
                .spawn(NativeTaskHandlerPlugin, wasi_handler)
                .await?;
            control::install(&supervisor, &store, &dir).await?;
            let native_child = supervisor.context().try_service::<NativeChildService>()?;
            let live_runtime = supervisor.context().try_service::<PluginRuntime>()?;

            // 1. Detect capability gap in the live runtime.
            ensure!(live_runtime.capability("wasi.tool.csv-rollup").is_none());
            let gap_call = native_child
                .call_tool(
                    &ChildToolCall {
                        call_id: "gap-detect-1".into(),
                        task_id: EntityId::new(),
                        kind: "wasi.exec".into(),
                        definition_version: 2,
                        input: serde_json::json!({
                            "tool": "csv-rollup",
                            "mount_profile": "read_only"
                        }),
                    },
                    &root_task,
                    &authority,
                )
                .await?;
            ensure!(gap_call.outcome == "failed");
            let gap_err = gap_call
                .result
                .as_ref()
                .and_then(|v| v.get("error"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            ensure!(
                gap_err.contains("TOOL_UNAVAILABLE:csv-rollup"),
                "expected honest capability gap refusal, got: {gap_call:?}"
            );

            // 2. Stage generated WASI fixture bytes in an isolated build output
            //    while preserving a dirty host worktree. No model or compiler
            //    runs in this deterministic regression.
            let host_repo = dir.join("host-repo");
            std::fs::create_dir_all(&host_repo)?;
            std::fs::write(host_repo.join("README.md"), "clean base\n")?;
            git_ok(&host_repo, &["init"])?;
            git_ok(&host_repo, &["add", "."])?;
            git_ok(&host_repo, &["commit", "-m", "base"])?;
            // Dirty host repo: modified tracked file + untracked work-in-progress file.
            std::fs::write(host_repo.join("README.md"), "dirty tracked edit\n")?;
            std::fs::write(host_repo.join("host-wip.txt"), "do not touch\n")?;

            let builder = BuildProvider::new(host_repo.clone())
                .with_worktree_parent(dir.join("isolated-worktrees"));
            let host_before = builder.snapshot_host_worktree().await?;
            ensure!(host_before.dirty, "host repo must start dirty to prove preservation");
            let worktree = builder
                .create_worktree("self-plugin/csv-rollup-v1", "HEAD")
                .await?;
            let (build_id, owned_build_dir) =
                BuildProvider::allocate_owned_build_dir(&dir.join("build-targets"))?;
            let built_wasm_bytes = real_wasi_stdout_module(b"rollup_sum=42\n");
            let built_wasm_path = owned_build_dir.join("csv-rollup.wasm");
            std::fs::write(&built_wasm_path, &built_wasm_bytes)?;
            let build_receipt = builder
                .verify_isolated_wasi_artifact(
                    &worktree,
                    build_id,
                    &owned_build_dir,
                    &built_wasm_path,
                    host_before.clone(),
                )
                .await?;
            ensure!(build_receipt.host_worktree_preserved);
            ensure!(build_receipt.host_before == build_receipt.host_after);
            ensure!(
                build_receipt.imports == vec!["wasi_snapshot_preview1.fd_write".to_string()],
                "unexpected observed WASI imports: {:?}",
                build_receipt.imports
            );
            builder.remove_worktree(&worktree).await?;
            // Host dirty files remain byte-for-byte intact.
            ensure!(std::fs::read_to_string(host_repo.join("README.md"))? == "dirty tracked edit\n");
            ensure!(std::fs::read_to_string(host_repo.join("host-wip.txt"))? == "do not touch\n");

            // 3 & 4. Seal build receipt in CAS, verify exact CAS bytes/digest,
            //    install via durable prepare -> publish -> attach, and discover
            //    LIVE on PLUGIN_RUNTIME_SERVICE without restarting the runtime.
            let build_receipt_ref = store
                .cas
                .seal_object(
                    &serde_json::to_vec(&build_receipt)?,
                    "application/json",
                    "wasm-plugin",
                    "wasi-build-receipt",
                    1,
                )?
                .object;
            let rev_before = live_runtime.revision();
            let install_input = serde_json::json!({
                "action": "install", "name": "csv-rollup", "version": "0.1.0",
                "artifact_path": build_receipt.artifact_path,
                "expected_digest": build_receipt.artifact_digest,
                "expected_sha256": build_receipt.artifact_sha256,
                "source": {
                    "uri": format!("git+file://{}#{}", host_repo.display(), build_receipt.worktree_head_sha),
                    "release": "0.1.0",
                    "provenance": format!("isolated_worktree:{}", build_receipt.build_id),
                },
                "license": "MIT",
                "description": "Deterministic stdout fixture for WASI lifecycle verification",
                "capabilities": {"declared": {}},
                "evidence": [build_receipt_ref.clone()],
            });
            let install_call = native_child.call_tool(
                &ChildToolCall {
                    call_id: "install-plugin-1".into(), task_id: EntityId::new(),
                    kind: "wasi.plugin.control".into(), definition_version: 1,
                    input: install_input.clone(),
                }, &root_task, &authority,
            ).await?;
            ensure!(install_call.outcome == "succeeded", "native install failed: {install_call:?}");
            let install_result = install_call.result.as_ref().context("install result missing")?;
            ensure!(install_result["live"] == true && install_result["runtime_state"] == "live");
            let installation_id: EntityId = serde_json::from_value(install_result["installation_id"].clone())?;
            let installed: InstalledWasiPlugin = serde_json::from_value(install_result["installed"].clone())?;

            // An explicit second call naming the exact live identity observes
            // that installation; it must not reset the environment or publish
            // another fiber/admission.
            let selector_before = node.environment_selector()?.context("active environment missing")?;
            let repeated = native_child.call_tool(
                &ChildToolCall {
                    call_id: "install-plugin-same-identity".into(), task_id: EntityId::new(),
                    kind: "wasi.plugin.control".into(), definition_version: 1,
                    input: install_input.clone(),
                }, &root_task, &authority,
            ).await?;
            ensure!(repeated.outcome == "succeeded", "same identity failed: {repeated:?}");
            ensure!(repeated.result.as_ref().context("repeat result missing")?["reused_live_installation"] == true);
            ensure!(node.environment_selector()?.context("active environment missing")?.generation == selector_before.generation);
            ensure!(store.plugin_root_admissions(installation_id)?.len() == 3);

            // Exact CAS bytes/digest verified; live discovery works with ZERO restart.
            ensure!(installed.cas_object.digest == build_receipt.artifact_digest);
            ensure!(store.cas.read_object(&installed.cas_object.digest)? == built_wasm_bytes);
            ensure!(live_runtime.revision() > rev_before);
            let live_provider = live_runtime
                .provider("wasi.tool.csv-rollup")
                .context("live provider missing after zero-restart attach")?;
            ensure!(live_provider.health == ProviderHealth::Installed);
            ensure!(live_runtime.capability("wasi.tool.csv-rollup").is_some_and(|c| c.enabled));
            ensure!(live_runtime.help("wasi.tool.csv-rollup").is_some());

            let durable_attached = store
                .plugin_root_record(installation_id)?
                .context("durable plugin root record missing")?;
            ensure!(durable_attached.phase == PluginRootPhase::Attached);
            ensure!(durable_attached.admits_new_calls(&gen_live));
            ensure!(store.plugin_root_admissions(installation_id)?.len() == 3);

            // 5. Run the fixture through the existing production WASI executor
            //    in the same session. Fixed stdout is mechanism evidence only.
            let exec_call = native_child
                .call_tool(
                    &ChildToolCall {
                        call_id: "complete-task-1".into(),
                        task_id: EntityId::new(),
                        kind: "wasi.exec".into(),
                        definition_version: 2,
                        input: serde_json::json!({
                            "tool": "csv-rollup",
                            "mount_profile": "read_only"
                        }),
                    },
                    &root_task,
                    &authority,
                )
                .await?;
            ensure!(
                exec_call.outcome == "succeeded",
                "expected WASI plugin execution to succeed, got: {exec_call:?}"
            );
            let exec_result = exec_call.result.as_ref().context("exec result missing")?;
            ensure!(exec_result["exit_code"] == 0);
            ensure!(exec_result["stdout_utf8"] == "rollup_sum=42\n");
            let stdout_ref: ObjectRef = serde_json::from_value(exec_result["stdout_ref"].clone())?;
            ensure!(store.cas.read_object(&stdout_ref.digest)? == b"rollup_sum=42\n");
            let exec_op = store.external_operation(exec_call.operation_id)?;
            ensure!(exec_op.state == OperationState::Resolved);
            ensure!(exec_op.outcome == Some(OperationOutcome::Succeeded));

            // Install success does not invent a health/semantic correctness
            // check. The actual WASI execution has its own original receipt.
            ensure!(live_runtime.provider("wasi.tool.csv-rollup").context("provider missing")?.health == ProviderHealth::Installed);

            // Install another tool before retiring the first. Retirement must
            // preserve this successor environment and its live registrations.
            let stale_retirement = node.prepare_unit_retirement(&installed.unit_id)?;
            let mut successor_input = install_input.clone();
            successor_input["name"] = serde_json::json!("later-fixture");
            let successor = native_child.call_tool(
                &ChildToolCall {
                    call_id: "install-successor-fixture".into(), task_id: EntityId::new(),
                    kind: "wasi.plugin.control".into(), definition_version: 1,
                    input: successor_input.clone(),
                }, &root_task, &authority,
            ).await?;
            ensure!(successor.outcome == "succeeded", "successor install failed: {successor:?}");
            let successor_id: EntityId = serde_json::from_value(successor.result.as_ref().context("successor result missing")?["installation_id"].clone())?;
            let successor_generation = node.environment_selector()?.context("successor environment missing")?.generation;
            // The old guard models another writer winning during Cordis's
            // cleanup await. Both rollback and disable must be refused.
            let stale_error = retire_wasi_tool_unit(
                &mut node, &stale_retirement, installed.previous_environment_generation,
            ).expect_err("stale environment retirement must be refused");
            ensure!(stale_error.to_string().contains("UNIT_RETIRE_ENVIRONMENT_CHANGED"));
            ensure!(node.installed_unit_fact(&installed.unit_id)?.context("original unit missing")?.enabled);
            ensure!(node.environment_selector()?.context("successor environment missing")?.generation == successor_generation);


            // 6. Retire through the same native task surface, retaining all
            // original execution and artifact evidence.
            let cas_artifact_ref = installed.cas_object.clone();
            let retire_call = native_child.call_tool(
                &ChildToolCall {
                    call_id: "retire-plugin-1".into(), task_id: EntityId::new(),
                    kind: "wasi.plugin.control".into(), definition_version: 1,
                    input: serde_json::json!({
                        "action": "retire", "installation_id": installation_id,
                        "reason": "post-execution fixture retirement", "evidence": [build_receipt_ref.clone()],
                    }),
                }, &root_task, &authority,
            ).await?;
            ensure!(retire_call.outcome == "succeeded", "native retirement failed: {retire_call:?}");
            let retired: PluginRootRecord = serde_json::from_value(retire_call.result.as_ref().context("retire result missing")?["record"].clone())?;
            ensure!(retired.phase == PluginRootPhase::Retired);
            ensure!(retired.artifact_retained && retired.evidence_retained);
            ensure!(!retired.admits_new_calls(&gen_live));
            ensure!(
                store.plugin_root_admissions(installation_id)?.len() == 4,
                "prepare + publish + attach + retire must produce 4 durable admissions"
            );
            ensure!(live_runtime.provider("wasi.tool.csv-rollup").is_none());
            ensure!(live_runtime.capability("wasi.tool.csv-rollup").is_none());
            ensure!(live_runtime.help("wasi.tool.csv-rollup").is_none());
            ensure!(node.environment_selector()?.context("successor environment missing")?.generation == successor_generation,
                "retiring an older installation rolled back a later environment");
            ensure!(live_runtime.capability("wasi.tool.later-fixture").is_some_and(|c| c.enabled));
            let successor_exec = native_child.call_tool(
                &ChildToolCall {
                    call_id: "execute-successor-after-retirement".into(), task_id: EntityId::new(),
                    kind: "wasi.exec".into(), definition_version: 2,
                    input: serde_json::json!({"tool":"later-fixture@0.1.0","mount_profile":"read_only"}),
                }, &root_task, &authority,
            ).await?;
            ensure!(successor_exec.outcome == "succeeded", "unrelated successor stopped executing: {successor_exec:?}");


            // Post-retirement calls are refused loudly (both bare name and name@version).
            let post_retire = native_child
                .call_tool(
                    &ChildToolCall {
                        call_id: "after-retire-1".into(),
                        task_id: EntityId::new(),
                        kind: "wasi.exec".into(),
                        definition_version: 2,
                        input: serde_json::json!({
                            "tool": "csv-rollup@0.1.0",
                            "mount_profile": "read_only"
                        }),
                    },
                    &root_task,
                    &authority,
                )
                .await?;
            ensure!(post_retire.outcome == "failed");
            let retire_err = post_retire
                .result
                .as_ref()
                .and_then(|v| v.get("error"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            ensure!(
                retire_err.contains("TOOL_DISABLED")
                    || retire_err.contains("TOOL_RETIRED")
                    || retire_err.contains("TOOL_UNAVAILABLE"),
                "expected post-retirement refusal, got: {post_retire:?}"
            );

            // Historical operation, evidence receipt, stdout CAS bytes, build receipt,
            // and WASI artifact bytes all remain readable after retirement!
            let historic_op = store.external_operation(exec_call.operation_id)?;
            ensure!(historic_op.outcome == Some(OperationOutcome::Succeeded));
            let historic_evidence_ref = exec_call
                .evidence_ref
                .as_ref()
                .context("historical evidence_ref missing")?;
            ensure!(!store.cas.read_object(&historic_evidence_ref.digest)?.is_empty());
            ensure!(store.cas.read_object(&stdout_ref.digest)? == b"rollup_sum=42\n");
            ensure!(store.cas.read_object(&build_receipt_ref.digest)?.len() as u64 == build_receipt_ref.bytes);
            ensure!(store.cas.read_object(&cas_artifact_ref.digest)? == built_wasm_bytes);

            // A version changed by a separate Node writer cannot be disabled
            // by the old live handle. Once retirement is Unknown, a fresh
            // operation must refer back to it instead of repeating cleanup.
            let mut other_node = crate::node_sync::open_node(&dir, &store)?;
            install_wasi_plugin(
                &mut other_node, &store, &dir.join("tools"),
                &WasiPluginInstallRequest {
                    name: "later-fixture".into(), version: "0.2.0".into(),
                    entrypoint: "/tools/later-fixture".into(),
                    source: shenko_wasm::ToolSource {
                        uri: "local://lifecycle-fixture".into(), release: "0.2.0".into(),
                        provenance: "controlled concurrent Node writer".into(),
                    },
                    license: None, expected_digest: Some(build_receipt.artifact_digest.clone()),
                    expected_sha256: None, artifact_path: build_receipt.artifact_path.clone(),
                    capabilities: shenko_node::PackageDeclaration::declared(Default::default()),
                    sync_environment: false,
                },
            )?;
            let pending_retirement = serde_json::json!({"action":"retire","installation_id":successor_id,"reason":"verify original identity fencing"});
            let unknown_retire = native_child.call_tool(
                &ChildToolCall {
                    call_id: "retire-observed-old-version".into(), task_id: EntityId::new(),
                    kind: "wasi.plugin.control".into(), definition_version: 1,
                    input: pending_retirement.clone(),
                }, &root_task, &authority,
            ).await?;
            let unknown_operation = store.external_operation(unknown_retire.operation_id)?;
            ensure!(unknown_operation.outcome.is_none() && unknown_operation.effect_status == shenko_types::operation::EffectStatus::Unknown);
            let repeated_retire = native_child.call_tool(
                &ChildToolCall {
                    call_id: "retire-fresh-operation-must-not-replay".into(), task_id: EntityId::new(),
                    kind: "wasi.plugin.control".into(), definition_version: 1,
                    input: pending_retirement,
                }, &root_task, &authority,
            ).await?;
            ensure!(repeated_retire.outcome == "failed");
            ensure!(repeated_retire.result.as_ref().and_then(|r| r["error"].as_str()).unwrap_or_default().contains("WASI_PLUGIN_RETIRE_PENDING"));
            let later_current = node.installed_unit_fact("tool.later-fixture")?.context("successor unit missing")?;
            ensure!(later_current.revision == "0.2.0" && later_current.enabled);
            ensure!(store.external_operation(unknown_retire.operation_id)?.outcome.is_none());

            // Stop this runtime with the successor still installed, then
            // inspect from a new generation. The retained Node unit is not a
            // live provider, and a new install request cannot replay its work.
            supervisor.stop().await?;
            let restarted = Supervisor::new(RuntimeGeneration::new("gen-reopened-v105"));
            restarted.publish_services().await?;
            restarted.spawn(NativeChildPlugin, (Arc::clone(&store), restarted.lifecycle.generation.clone())).await?;
            control::install(&restarted, &store, &dir).await?;
            let restarted_child = restarted.context().try_service::<NativeChildService>()?;
            let inspected = restarted_child.call_tool(
                &ChildToolCall {
                    call_id: "inspect-after-restart".into(), task_id: EntityId::new(),
                    kind: "wasi.plugin.control".into(), definition_version: 1,
                    input: serde_json::json!({"action":"inspect","installation_id":successor_id}),
                }, &root_task, &authority,
            ).await?;
            ensure!(inspected.outcome == "succeeded", "restart inspection failed: {inspected:?}");
            let inspected_result = inspected.result.as_ref().context("inspection result missing")?;
            ensure!(inspected_result["live"] == false && inspected_result["runtime_state"] == "runtime_absent");
            let before_refused = node.environment_selector()?.context("successor environment missing")?.generation;
            let refused = restarted_child.call_tool(
                &ChildToolCall {
                    call_id: "refuse-reinstall-after-restart".into(), task_id: EntityId::new(),
                    kind: "wasi.plugin.control".into(), definition_version: 1,
                    input: successor_input,
                }, &root_task, &authority,
            ).await?;
            ensure!(refused.outcome == "failed", "restart must not replay installation: {refused:?}");
            ensure!(refused.result.as_ref().and_then(|r| r["error"].as_str()).unwrap_or_default().contains("WASI_PLUGIN_RECONCILIATION_REQUIRED"));
            ensure!(store.plugin_root_admissions(successor_id)?.len() == 3);
            ensure!(node.environment_selector()?.context("successor environment missing")?.generation == before_refused);
            restarted.stop().await?;
            Ok(())
        }
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        outcome
    }
}
