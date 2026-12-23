//! Native SSH child installed from explicit node-local capabilities.
//! Selection records intent; the installer supplies the real endpoint and
//! signer. T1 precedes authentication/dispatch. Recovery only queries the
//! original sealed operation; neither a completed channel nor a released local
//! connection slot proves arbitrary remote effects complete.
use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use serde::Deserialize;
use shenko_exec_ssh::{NativeSshFileTargetConfig, NativeSshInstallation,
    SelectedSshOutcome, SshAction, SshTaskRunner, native_transport::NativeCommandLimits};
use shenko_node::Node;
use shenko_store::Store;
use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
use shenko_types::{ids::EntityId, operation::OperationRecord,
    task::{ImplementationRef, TaskRecord}};
use std::{collections::BTreeMap, path::Path, sync::{Arc, Mutex}, time::Duration};


#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SshInput {
    /// One of the target_ids listed in the ssh.native description.
    target_id: String,
    /// decision_id returned by node.selection.record. Required only for a
    /// target listed with a node; leave it out for a plain machine.
    #[serde(default)]
    decision_id: Option<EntityId>,
    action: SshAction,
    /// Limit for connecting, running and reading the result.
    #[serde(default = "default_timeout")]
    #[schemars(range(min = 1, max = 3600))]
    timeout_secs: u64,
}
fn default_timeout() -> u64 { 30 }


pub struct NativeSshTaskHandler {
    store: Arc<Store>,
    node: Mutex<Node>,
    targets: BTreeMap<String, NativeSshInstallation>,
    /// Configured targets that cannot be used, with the reason for each.
    unavailable: BTreeMap<String, String>,
    // Local transport capacity only, never a remote-effect/resource lease.
    slots: tokio::sync::Semaphore,
}

impl NativeSshTaskHandler {
    pub fn new(store: Arc<Store>, node: Node, targets: Vec<NativeSshInstallation>) -> Result<Self> {
        ensure!(!targets.is_empty() && targets.len() <= 128, "ssh_installation_target_count_invalid");
        let mut installed = BTreeMap::new();
        for target in targets {
            ensure!(target.seal().ledger_id == store.ledger.ledger_id(), "ssh_installation_ledger_mismatch");
            ensure!(installed.insert(target.target_id().to_owned(), target).is_none(), "ssh_installation_duplicate_target");
        }
        Ok(Self::with_targets(store, node, installed, BTreeMap::new()))
    }

    fn with_targets(store: Arc<Store>, node: Node, targets: BTreeMap<String, NativeSshInstallation>,
        unavailable: BTreeMap<String, String>) -> Self
    {
        Self { store, node: Mutex::new(node), targets, unavailable, slots: tokio::sync::Semaphore::new(4) }
    }

    pub fn unavailable(&self) -> &BTreeMap<String, String> { &self.unavailable }

    /// Runtime-owner-selected file only: no HOME/env/key enumeration. Config
    /// contains public identities and explicit local file locations, not keys.
    /// Loading it does not authenticate, connect, or certify a remote Node ID.
    /// A target that cannot be installed is kept with its reason; a target_id
    /// configured twice is used for neither entry.
    pub fn from_file(store: Arc<Store>, node: Node, path: &Path) -> Result<Self> {
        let mut targets = BTreeMap::new();
        let mut unavailable = BTreeMap::new();
        for config in NativeSshFileTargetConfig::read_installation_file(path)? {
            let (id, installed) = match config {
                Ok(config) => (config.target_id.clone(), config.install(&store).map_err(|error| format!("{error:#}"))),
                Err(entry) => (entry.target_id, Err(entry.reason)),
            };
            if targets.remove(&id).is_some() || unavailable.contains_key(&id) {
                unavailable.insert(id, "target_id is configured more than once".into());
                continue;
            }
            match installed {
                Ok(target) => { targets.insert(id, target); }
                Err(reason) => { unavailable.insert(id, reason); }
            }
        }
        Ok(Self::with_targets(store, node, targets, unavailable))
    }

    fn installed(&self, target_id: &str) -> Result<&NativeSshInstallation> {
        self.targets.get(target_id).with_context(|| match self.unavailable.get(target_id) {
            Some(reason) => format!("ssh_target_unavailable: {target_id}: {reason}"),
            None => format!("ssh_target_not_installed: installed target_ids: {}",
                self.targets.keys().map(String::as_str).collect::<Vec<_>>().join(", ")),
        })
    }

    fn plugin_id() -> EntityId {
        "4d275d62-f194-4d28-9338-ceb58b90a2b0".parse().expect("fixed native SSH plugin UUID")
    }
    fn limits(timeout_secs: u64) -> Result<NativeCommandLimits> {
        ensure!((1..=3600).contains(&timeout_secs), "ssh_transport_deadline_invalid");
        Ok(NativeCommandLimits { deadline: Duration::from_secs(timeout_secs),
            shutdown_grace: Duration::from_millis(100), stdout_bytes: 2 * 1024 * 1024,
            stderr_bytes: 1024 * 1024 })
    }
    fn ensure_task(&self, task: &TaskRecord) -> Result<()> {
        ensure!(task.kind == "ssh.native" && task.definition_version == 1
            && task.implementation_ref.plugin_id == Self::plugin_id()
            && task.implementation_ref.artifact_digest == shenko_kernel::native_artifact::native_artifact_digest()?,
            "ssh_task_implementation_mismatch");
        let subject = self.store.installation_binding()?.subject.context("ssh_subject_not_initialized")?;
        let node = self.node.lock().map_err(|_| anyhow::anyhow!("ssh_node_observation_poisoned"))?;
        let identity = node.local_identity()?.context("ssh_node_subject_missing")?;
        ensure!(subject.agent_id == task.agent_id && identity.agent_id == subject.agent_id
            && identity.branch_id == subject.branch_id && identity.origin_proof == subject.origin_proof,
            "ssh_node_subject_binding_stale");
        Ok(())
    }
}

#[async_trait]
impl NativeTaskHandler for NativeSshTaskHandler {
    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        let mut names = self.targets.iter().map(|(id, target)| match target.seal().registered_node_id {
            Some(node) => format!("{id}（node {node}，需要 decision_id）"),
            None => format!("{id}（普通机器，不传 decision_id）"),
        }).collect::<Vec<_>>().join("、");
        if names.is_empty() { names = "无".into(); }
        let unavailable = self.unavailable.iter().map(|(id, reason)| format!("{id}（{reason}）")).collect::<Vec<_>>().join("、");
        if !unavailable.is_empty() { names = format!("{names}。已配置但不可用: {unavailable}"); }
        Ok(NativeTaskDescriptor { kind: "ssh.native".into(), definition_version: 1,
            implementation_ref: ImplementationRef { plugin_id: Self::plugin_id(), artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?, registry_revision: 0 },
            role_revision: "native-russh-installer/1".into(),
            // Existing task/delegation evidence, not a synthetic policy grant.
            authority_refs: vec!["ssh.native.installed_capability/v1".into()],
            prompt_section: Some(format!("在已配置的机器上执行一个 SSH 动作。target_id: {names}。action 是 exec(argv,stdin_b64)、upload(path,data_b64) 或 download(path)；argv 不经过 shell，需要 shell 语法时用 [\"sh\",\"-c\",\"...\"]。标明 node 的目标需要 node.selection.record 返回的 decision_id，它只是选择记录，不是授权。不传 host、account 或私钥。执行前自行评估风险和收益。结果带 exit_code、输出和 reason：退出码只说明命令已运行到结束，不证明任意命令业务成功；effect_status 为 none 且失败表示动作没有开始，可以重新调用；超时或断线后结果未知时系统会查询原操作，不要重复同一动作。")) })
    }

    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<SshInput>()
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        // Match the existing native handler contract rather than trusting a
        // detached task snapshot with a different live invocation/context.
        let ctx = &invocation.task_invocation;
        let task = self.store.external_task(ctx.task_id)?;
        self.ensure_task(&task)?;
        ensure!(invocation.task.task_id == task.task_id
            && invocation.task.task_revision == task.task_revision
            && invocation.context.task_id == Some(ctx.task_id)
            && invocation.context.expected_task_revision == Some(ctx.task_revision.0)
            && invocation.context.invocation_id == Some(ctx.invocation_id)
            && invocation.context.controller_epoch == ctx.epoch
            && invocation.context.software_generation == ctx.software_generation,
            "ssh_trusted_invocation_mismatch");
        let input: SshInput = serde_json::from_value(invocation.input)
            .map_err(|error| anyhow::anyhow!("ssh_task_input_invalid: {error}"))?;
        let installation = self.installed(&input.target_id)?;
        let limits = Self::limits(input.timeout_secs)?;
        // No queue extends the operation deadline and no hidden fallback target.
        let _slot = self.slots.try_acquire().map_err(|_| anyhow::anyhow!("ssh_local_transport_capacity_unavailable"))?;
        let runner = SshTaskRunner { store: &self.store };
        let outcome = match (installation.seal().registered_node_id, input.decision_id) {
            (Some(_), Some(decision_id)) => runner.execute_selected_installed(&self.node,
                &invocation.task_invocation, invocation.operation_id, "native-task",
                invocation.authority, decision_id, installation, input.action, limits).await?,
            (None, None) => runner.execute_plain_installed(&invocation.task_invocation,
                invocation.operation_id, invocation.authority,
                installation, input.action, limits).await?,
            (Some(node), None) => anyhow::bail!(
                "ssh_decision_id_required: this target is node {node}; record the choice with node.selection.record and pass its decision_id"),
            (None, Some(_)) => anyhow::bail!(
                "ssh_decision_id_unexpected: this target is a plain machine; call it without decision_id"),
        };
        match outcome {
            SelectedSshOutcome::Observed(observed) => Ok(observed.operation),
            SelectedSshOutcome::Unavailable(reason) => anyhow::bail!("ssh_selected_target_unavailable:{reason:?}"),
        }
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        self.ensure_task(task)?;
        let runner = SshTaskRunner { store: &self.store };
        let operation = self.store.external_operation(operation_id)?;
        ensure!(operation.task_id == task.task_id, "ssh_original_task_mismatch");
        if operation.state == shenko_types::operation::OperationState::Resolved {
            return Ok(operation);
        }
        let target = runner.original_target_id(operation_id)?;
        let installation = self.installed(&target)?;
        let _slot = self.slots.try_acquire().map_err(|_| anyhow::anyhow!("ssh_local_transport_capacity_unavailable"))?;
        Ok(runner.query_installed(operation_id, installation, Self::limits(default_timeout())?).await?.operation)
    }
}
