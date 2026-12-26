//! The native task handler contract: what a plugin puts on the capability
//! shelf.
//!
//! A handler describes one native definition, declares its effect contracts
//! and capabilities, executes an invocation and reconciles an unknown outcome
//! from the original handle. The types here
//! name only protocol data from `shenko-types`, so a plugin that provides a
//! handler depends on the kernel interface and not on the subject or the
//! ledger. Registration, dispatch and the durable receipts stay with the
//! runtime that owns the registry.
use anyhow::{Result, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use shenko_types::{
    agent::CallContext,
    effect::{EffectContract, EffectContractBuilder},
    egress::EgressDeclarationDraft,
    ids::EntityId,
    operation::{AuthorityRef, OperationRecord},
    plugin_runtime::NativeCapabilityDeclaration,
    task::{ImplementationRef, TaskInvocation, TaskRecord},
};
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct NativeTaskDescriptor {
    pub kind: String,
    pub definition_version: u32,
    pub implementation_ref: ImplementationRef,
    pub role_revision: String,
    pub authority_refs: Vec<String>,
    /// Model-facing usage shown only while this definition is installed.
    pub prompt_section: Option<String>,
}

impl NativeTaskDescriptor {
    /// The versioned identity of this definition's implementation.
    ///
    /// One construction, so the live provider view, the effect contract of
    /// an operation and the artifact digest in the ledger all name the same
    /// implementation of the same definition.
    pub fn implementation(&self) -> shenko_types::object::VersionedRef {
        shenko_types::object::VersionedRef {
            artifact: shenko_types::object::ArtifactRef {
                digest: self.implementation_ref.artifact_digest.clone(),
                locator: format!("native:{}", self.kind),
            },
            symbol: format!("native.{}.execute", self.kind),
            schema: shenko_types::object::SchemaRef {
                name: format!("native-task/{}", self.kind),
                major: self.definition_version,
                digest: crate::native_artifact::native_schema_digest(
                    &format!("native-task/{}", self.kind), self.definition_version),
            },
        }
    }
}

#[derive(Clone)]
pub struct NativeTaskInvocation {
    /// Stop this local execution lifetime. This is not evidence that a
    /// provider stopped; original T1/E1 and Unknown remain on their ledger.
    pub cancellation: CancellationToken,
    pub context: CallContext,
    pub task_invocation: TaskInvocation,
    pub task: TaskRecord,
    pub operation_id: EntityId,
    pub authority: AuthorityRef,
    pub input: serde_json::Value,
    /// The shared native runtime as seen by a finite model child. It is
    /// present only for handlers that may call other handlers; a tool
    /// subtask receives the same runtime, so a nested child keeps working.
    pub child_tools: Option<Arc<dyn ChildToolRuntime>>,
}

/// One tool call a finite model child asks the shared native runtime for.
/// The call names a registered native definition; the runtime owns the
/// authority, the execution and the receipts.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChildToolCall {
    /// The child's own call identity, stable across a restart.
    pub call_id: String,
    /// The durable subtask identity this call runs as.
    pub task_id: EntityId,
    pub kind: String,
    pub definition_version: u32,
    pub input: serde_json::Value,
}

/// What the shared runtime actually did with one tool call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildToolOutcome {
    pub call_id: String,
    pub kind: String,
    pub definition_version: u32,
    pub task_id: EntityId,
    pub operation_id: EntityId,
    /// `succeeded`, `failed`, `cancelled`, `unknown` or `unavailable`.
    pub outcome: String,
    pub result: Option<serde_json::Value>,
    pub evidence_ref: Option<shenko_types::object::ObjectRef>,
}

/// How a tool appears as a command in a model child's shell. The options come
/// from the properties of the tool's input schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShellCommand {
    pub name: String,
    /// The input properties filled by the plain arguments, in order. The last
    /// one takes the rest of the line, or piped input when there is none.
    #[serde(default)]
    pub positional: Vec<String>,
}

/// Names a tool command cannot take: `tool` and `browser`, and every keyword,
/// builtin and text command of the shell in `crates/shenko-wasm/ports/bash-wasi`.
/// `history` is intentionally excluded: each sandbox run is a stateless single
/// command with no shell history, leaving `history` available for `history.query`.
const SHELL_NAMES: &str = "tool browser \
    if then else elif fi case esac for select while until do done in function time coproc \
    alias bg break builtin caller cd command compgen complete compopt continue declare dirs disown \
    echo enable eval exec exit export false fc fg getopts hash help jobs kill let local \
    logout mapfile popd printf pushd pwd read readarray readonly return set shift shopt source \
    suspend test times trap true type typeset ulimit umask unalias unset wait \
    awk base64 basename bash cat chmod clear column comm cp cut date diff dirname du egrep env \
    expand expr fgrep file find fold grep gunzip gzip head hostname html-to-markdown join jq ln ls \
    md5sum mkdir mktemp mv nl od paste printenv readlink rev rg rm rmdir sed seq sh sha1sum \
    sha256sum sleep sort split stat strings tac tail tee timeout touch tr tree unexpand uniq wc \
    which whoami xargs yes zcat";

impl ShellCommand {
    /// Whether this command can stand beside the shell's own commands.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.name.len() <= 64
                && self.name.starts_with(|first: char| first.is_ascii_lowercase())
                && self.name.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
                }),
            "command name {:?} must be lowercase letters, digits, - and _",
            self.name
        );
        ensure!(
            !SHELL_NAMES.split_whitespace().any(|name| name == self.name),
            "command name {} belongs to the shell",
            self.name
        );
        Ok(())
    }
}

/// One registered tool as the shell of a model child sees it.
#[derive(Debug, Clone, Serialize)]
pub struct ShellTool {
    pub kind: String,
    pub version: u32,
    pub command: Option<ShellCommand>,
    pub input_schema: serde_json::Value,
}

/// The shared native runtime as seen by a finite model child. A child may
/// only call handlers that are actually registered: the runtime owns their
/// authority and their durable effects.
#[async_trait]
pub trait ChildToolRuntime: Send + Sync + 'static {
    /// The declaration of every allowed tool that is actually
    /// registered. An allowed tool the registry does not have is not
    /// offered: the child's catalog is the runtime's truth, not a wish.
    fn offered_tools(
        &self,
        allowed: &[shenko_types::output::ModelChildTool],
    ) -> Vec<shenko_types::tool::OfferedTool>;

    /// What the subject itself can call, for a shell it started itself.
    fn subject_tools(&self) -> Vec<shenko_types::output::ModelChildTool>;

    /// The same tools with their input schema and shell command.
    fn shell_tools(&self, allowed: &[shenko_types::output::ModelChildTool]) -> Vec<ShellTool>;

    /// Every currently installed tool definition on this node (read-only discovery
    /// metadata; never grants authority).
    fn installed_tools(&self) -> Vec<shenko_types::output::ModelChildTool> {
        Vec::new()
    }

    async fn call_tool(
        &self,
        call: &ChildToolCall,
        parent: &TaskRecord,
        authority: &AuthorityRef,
        cancellation: CancellationToken,
    ) -> anyhow::Result<ChildToolOutcome>;
}

/// 插件在执行前明确识别的调用参数错误。只标注参数解析和校验，不能覆盖存储或执行失败。
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct NativeInputError(pub String);

impl NativeInputError {
    pub fn invalid(error: impl std::fmt::Display) -> Self {
        Self(error.to_string())
    }
}

/// A transient local admission refusal before any external operation was armed.
/// The runtime must confirm that the invocation's stable operation ID has no
/// record before parking it for retry. This is neither an operation outcome
/// nor permission to replay an existing T1/attempt.
#[derive(Debug)]
pub struct NativeTaskDeferred(pub &'static str);

impl std::fmt::Display for NativeTaskDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for NativeTaskDeferred {}

/// A handler declared one effect boundary but attempted to dispatch another.
///
/// This is a typed admission/settlement refusal, not a provider outcome. It
/// never grants authority and never turns an uncertain external effect into a
/// successful or failed operation.
#[derive(Debug, thiserror::Error)]
#[error("native effect contract mismatch for {operation_name}: {field} expected {expected}, got {actual}")]
pub struct NativeEffectContractMismatch {
    pub operation_name: String,
    pub field: &'static str,
    pub expected: String,
    pub actual: String,
}

impl NativeEffectContractMismatch {
    fn new(
        operation_name: impl Into<String>,
        field: &'static str,
        expected: impl std::fmt::Display,
        actual: impl std::fmt::Display,
    ) -> Self {
        Self {
            operation_name: operation_name.into(),
            field,
            expected: expected.to_string(),
            actual: actual.to_string(),
        }
    }
}

#[async_trait]
pub trait NativeTaskHandler: Send + Sync + 'static {
    fn descriptor(&self) -> Result<NativeTaskDescriptor>;

    /// 接受开放 JSON 对象的插件可保留此形状；有类型的插件由自己的输入类型生成参数。
    /// 每个 handler 仍在取得执行权限前执行原有的输入和作用域校验。
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type":"object", "additionalProperties":true})
    }

    /// The command this tool gets in a model child's shell. Without one it is
    /// still called as `tool <kind> '<json>'`.
    fn shell_command(&self) -> Option<ShellCommand> { None }

    /// Whether the subject calls this tool itself, without a model child in
    /// between. A tool that changes something outside answers no.
    fn subject_calls_directly(&self) -> bool { false }

    /// An executor owning work outside its async future (blocking guests,
    /// threads, resident sessions), or nested executors, must opt in. It
    /// propagates `invocation.cancellation` to that work and joins it before
    /// returning, including when cancellation raced with completion.
    /// Other handlers may stop their local future; this never proves that a
    /// remote effect stopped or permits an Unknown attempt to be replayed.
    fn joins_execution_on_cancel(&self) -> bool { false }

    /// The effect contract of this definition's operations.
    ///
    /// A declaration is bound to the implementation that produced it, so the
    /// recovery planner reads the real boundary of the operation it is about
    /// to run. A definition with no external effect may leave this empty; the
    /// runtime then publishes the definition without an effect contract
    /// instead of pretending one exists.
    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        Ok(Vec::new())
    }

    /// The capabilities this definition offers while it is installed.
    ///
    /// The declaration is a description of what the implementation can
    /// actually do; it never grants a permission and never becomes a
    /// keyword filter over the subject's requests.
    fn capabilities(&self) -> Vec<NativeCapabilityDeclaration> {
        Vec::new()
    }

    /// Optional implementation-authored detail for the selected capability's
    /// three-layer usability package. The registry still supplies the stable
    /// index and schema identity when this is absent.
    fn capability_usability(&self, _capability_id: &str) -> Option<shenko_types::plugin_runtime::CapabilityUsability> {
        None
    }

    /// The egress this definition performs while it is installed, one
    /// declaration per capability it offers.
    ///
    /// The installing generation binds each draft to this definition's own
    /// plugin identity and registers it with the root policy; the handler
    /// therefore states a scope but never the identity it is judged under. A
    /// declaration that names a capability this definition does not offer is
    /// refused at install time, so a permission cannot outlive the thing it
    /// was meant for. An empty list declares no egress: it is not a promise
    /// that a request would be allowed, and the root policy refuses every
    /// attempt the definition did not declare.
    fn egress_declarations(&self) -> Vec<EgressDeclarationDraft> {
        Vec::new()
    }

    /// Receive the root policy authority of one declaration this definition
    /// authored, in the generation that installed it.
    ///
    /// A handler that performs egress keeps the authority and passes it to
    /// [`crate::policy::PluginPolicyRegistry::admit`] before each attempt; the
    /// authority becomes stale when the declaration is withdrawn or replaced,
    /// so a retired definition cannot keep using its old scope. A handler that
    /// declared egress but binds no authority simply has none to admit with,
    /// and its attempts are refused instead of silently falling back to a
    /// broader path.
    fn bind_egress(
        &self,
        _plugin_id: EntityId,
        _authority: &crate::policy::EgressAuthority,
    ) -> Result<()> {
        Ok(())
    }

    /// T1 and external effects belong to the handler. The returned operation is
    /// evidence, not authority to mark the task complete by itself.
    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord>;

    /// Recovery may query the original provider handle/receipt. It receives no
    /// new CallContext and must never arm another attempt.
    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId)
    -> Result<OperationRecord>;

    /// Own the complete local reconciliation lifetime. The default may drop
    /// its query future on cancellation. A handler owning blocking work,
    /// nested executors or receipt writers must override this method,
    /// propagate cancellation and join that work before returning. A final
    /// original receipt remains eligible for settlement after cancellation;
    /// stopping a local wait never proves that a remote effect stopped.
    async fn reconcile_with_cancellation(
        &self,
        task: &TaskRecord,
        operation_id: EntityId,
        cancellation: CancellationToken,
    ) -> Result<Option<OperationRecord>> {
        tokio::select! {
            biased;
            _result = self.reconcile(task, operation_id) => _result.map(Some),
            _ = cancellation.cancelled() => Ok(None),
        }
    }
}

/// Validate the declaration before it reaches the live registry or a worker.
///
/// The contract identity is derived from the same plugin, operation, version
/// and implementation as the descriptor. A handler cannot publish a contract
/// for another artifact or reuse one operation identity for two declarations.
pub fn validated_effect_contracts(handler: &dyn NativeTaskHandler) -> Result<Vec<EffectContract>> {
    let descriptor = handler.descriptor()?;
    let contracts = handler.effect_contracts()?;
    let implementation = descriptor.implementation();
    let mut operations = BTreeSet::new();
    for contract in &contracts {
        let operation_name = contract.operation_name.clone();
        ensure!(
            operations.insert((operation_name.clone(), contract.operation_version)),
            NativeEffectContractMismatch::new(
                operation_name,
                "operation identity",
                "unique operation name and version",
                "duplicate declaration",
            )
        );
        ensure!(
            contract.plugin_id == descriptor.implementation_ref.plugin_id,
            NativeEffectContractMismatch::new(
                operation_name,
                "plugin_id",
                descriptor.implementation_ref.plugin_id,
                contract.plugin_id,
            )
        );
        ensure!(
            contract.implementation == implementation,
            NativeEffectContractMismatch::new(
                operation_name,
                "implementation",
                format!("{implementation:?}"),
                format!("{:?}", contract.implementation),
            )
        );
        ensure!(
            contract.operation_version == descriptor.definition_version,
            NativeEffectContractMismatch::new(
                operation_name,
                "operation_version",
                descriptor.definition_version,
                contract.operation_version,
            )
        );
        let expected_id = EffectContractBuilder::new(
            contract.plugin_id,
            implementation.clone(),
            operation_name.clone(),
            contract.operation_version,
        )
        .build()
        .contract_id;
        ensure!(
            contract.contract_id == expected_id,
            NativeEffectContractMismatch::new(
                operation_name,
                "contract_id",
                expected_id,
                contract.contract_id,
            )
        );
    }
    Ok(contracts)
}

/// Bind one returned operation to the declaration that admitted it.
///
/// Handlers own the actual resource object and receipt reader. The runtime
/// verifies the stable identities and authority here, before T2 can accept
/// the result. A missing declaration remains the explicit empty-contract
/// case allowed by the trait; production handlers opt in by declaring one.
pub fn validate_operation_effect_contract(
    contracts: &[EffectContract],
    operation: &OperationRecord,
    expected_operation_id: EntityId,
    expected_task_id: EntityId,
    expected_authority: &AuthorityRef,
) -> Result<()> {
    if contracts.is_empty() {
        return Ok(());
    }
    let contract = contracts
        .iter()
        .find(|contract| {
            contract.operation_name == operation.operation_name
                && contract.operation_version == operation.input_schema_version
        })
        .ok_or_else(|| {
            NativeEffectContractMismatch::new(
                operation.operation_name.clone(),
                "operation name/version",
                contracts
                    .iter()
                    .map(|contract| {
                        format!("{}@{}", contract.operation_name, contract.operation_version)
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
                format!("{}@{}", operation.operation_name, operation.input_schema_version),
            )
        })?;
    ensure!(
        operation.operation_id == expected_operation_id,
        NativeEffectContractMismatch::new(
            operation.operation_name.clone(),
            "operation_id",
            expected_operation_id,
            operation.operation_id,
        )
    );
    ensure!(
        operation.task_id == expected_task_id,
        NativeEffectContractMismatch::new(
            operation.operation_name.clone(),
            "task_id",
            expected_task_id,
            operation.task_id,
        )
    );
    ensure!(
        operation.contract_ref.plugin_id == contract.plugin_id,
        NativeEffectContractMismatch::new(
            operation.operation_name.clone(),
            "contract_ref.plugin_id",
            contract.plugin_id,
            operation.contract_ref.plugin_id,
        )
    );
    ensure!(
        operation.contract_ref.artifact_digest == contract.implementation.artifact.digest,
        NativeEffectContractMismatch::new(
            operation.operation_name.clone(),
            "contract_ref.artifact_digest",
            contract.implementation.artifact.digest.clone(),
            operation.contract_ref.artifact_digest.clone(),
        )
    );
    ensure!(
        operation.contract_ref.receipt_reader_ref.artifact.digest
            == contract.implementation.artifact.digest,
        NativeEffectContractMismatch::new(
            operation.operation_name.clone(),
            "receipt_reader artifact",
            contract.implementation.artifact.digest.clone(),
            operation.contract_ref.receipt_reader_ref.artifact.digest.clone(),
        )
    );
    ensure!(
        operation.contract_ref.contract_digest.canonical_blake3_hex().is_some(),
        NativeEffectContractMismatch::new(
            operation.operation_name.clone(),
            "contract_ref.contract_digest",
            "canonical blake3 digest",
            operation.contract_ref.contract_digest.clone(),
        )
    );
    ensure!(
        operation.resource_bindings_ref.digest.canonical_blake3_hex().is_some(),
        NativeEffectContractMismatch::new(
            operation.operation_name.clone(),
            "resource_bindings_ref",
            "sealed blake3 object",
            operation.resource_bindings_ref.digest.clone(),
        )
    );
    ensure!(
        operation.authority_ref.delegation_id == expected_authority.delegation_id
            && operation.authority_ref.delegation_revision
                == expected_authority.delegation_revision
            && operation.authority_ref.decision_ref == expected_authority.decision_ref,
        NativeEffectContractMismatch::new(
            operation.operation_name.clone(),
            "authority_ref",
            format!("{:?}", expected_authority),
            format!("{:?}", operation.authority_ref),
        )
    );
    if let Some(scope) = &operation.checkpoint_scope_ref {
        ensure!(
            !contract.checkpoint.capturable.is_empty()
                && scope.digest.canonical_blake3_hex().is_some(),
            NativeEffectContractMismatch::new(
                operation.operation_name.clone(),
                "checkpoint_scope_ref",
                "a sealed scope covered by the declared checkpoint contract",
                format!("{:?}", scope.digest),
            )
        );
    }
    Ok(())
}

/// One runtime-owned lifetime for both delegated tasks and inline child tools.
/// Cancellation cannot drop an opted-in executor while it still owns a guest
/// or nested tool. Its final receipt remains eligible for evidence ingress.
pub async fn execute_native_handler(
    handler: &dyn NativeTaskHandler, invocation: NativeTaskInvocation,
) -> Result<OperationRecord> {
    let contracts = validated_effect_contracts(handler)?;
    execute_native_handler_with_contracts(handler, invocation, contracts.into()).await
}

/// Execute with the declaration already validated and cached by the live
/// registry. Descriptor/contract construction may read the native artifact,
/// so dispatch must not repeat it for every attempt.
pub async fn execute_native_handler_with_contracts(
    handler: &dyn NativeTaskHandler,
    invocation: NativeTaskInvocation,
    contracts: Arc<[EffectContract]>,
) -> Result<OperationRecord> {
    let expected_operation_id = invocation.operation_id;
    let expected_task_id = invocation.task.task_id;
    let expected_authority = invocation.authority.clone();
    let cancellation = invocation.cancellation.clone();
    anyhow::ensure!(!cancellation.is_cancelled(), "native execution stopped before handler entry");
    let result = if handler.joins_execution_on_cancel() {
        handler.execute(invocation).await
    } else {
        tokio::select! {
            biased;
            _result = handler.execute(invocation) => _result,
            _ = cancellation.cancelled() => anyhow::bail!("native local wait stopped; reconcile the original operation"),
        }
    };
    let operation = result?;
    validate_operation_effect_contract(
        &contracts,
        &operation,
        expected_operation_id,
        expected_task_id,
        &expected_authority,
    )?;
    Ok(operation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_types::effect::{
        CancelContract, CheckpointContract, EffectActionKind, ExternalEffect, GuaranteeBasis,
        IdempotencyGuarantee, LifecycleContract, ResourceAccess,
    };
    use shenko_types::{
        commit::CommitRef,
        ids::{ControllerEpoch, LedgerSeq, RecordRevision, RuntimeGeneration, TaskRevision},
        object::{Digest, ObjectRef, SchemaRef},
        operation::{EffectStatus, OperationContractRef, OperationOutcome, OperationState},
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    const PLUGIN: &str = "native.test.contract";
    const KIND: &str = "test.contract";
    const OPERATION: &str = "test.contract.v1";

    fn descriptor() -> NativeTaskDescriptor {
        NativeTaskDescriptor {
            kind: KIND.into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: EntityId::derived("native-plugin", PLUGIN.as_bytes()),
                artifact_digest: Digest::blake3(b"native-test-contract-artifact"),
                registry_revision: 1,
            },
            role_revision: "native-test-contract/1".into(),
            authority_refs: vec!["test.contract/v1".into()],
            prompt_section: Some("test contract handler".into()),
        }
    }

    fn contract() -> EffectContract {
        let descriptor = descriptor();
        EffectContractBuilder::new(
            descriptor.implementation_ref.plugin_id,
            descriptor.implementation(),
            OPERATION,
            descriptor.definition_version,
        )
        .resource("test_resource", "bound_by_input", ResourceAccess::ReadWrite)
        .action(EffectActionKind::Cancel)
        .idempotency(IdempotencyGuarantee::None)
        .external_effect(ExternalEffect {
            kind: "test_write".into(),
            description: "a test-visible write".into(),
            reversible: false,
            compensation_possible: false,
        })
        .cancel(CancelContract {
            can_cancel_before_start: true,
            can_cancel_in_flight: false,
            cancel_confirms_stopped: false,
            may_have_partial_effect: true,
        })
        .checkpoint(CheckpointContract {
            capturable: vec!["frozen input and committed receipts".into()],
            excluded: vec!["the external test write".into()],
            coordinated: false,
            consistency: "receipt evidence only".into(),
        })
        .lifecycle(LifecycleContract {
            on_upgrade: "do not replay; retain the original receipt".into(),
            on_uninstall: "withdraw new calls; retain the original receipt".into(),
            on_crash: "retain unknown until the original receipt is reconciled".into(),
            receipt_readable_after_removal: true,
        })
        .basis(GuaranteeBasis::ClaimOnly)
        .build()
    }

    fn object_ref(seed: &[u8]) -> ObjectRef {
        ObjectRef {
            digest: Digest::blake3(seed),
            bytes: seed.len() as u64,
            media_type: "application/json".into(),
            store_namespace: "test".into(),
            locator: "test".into(),
            codec: SchemaRef {
                name: "test-object/v1".into(),
                major: 1,
                digest: Digest::blake3(b"test-object-schema"),
            },
        }
    }

    struct FixtureHandler {
        contract: EffectContract,
        mismatch: Option<&'static str>,
        executed: Arc<AtomicBool>,
    }

    #[async_trait]
    impl NativeTaskHandler for FixtureHandler {
        fn descriptor(&self) -> Result<NativeTaskDescriptor> {
            Ok(descriptor())
        }

        fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
            Ok(vec![self.contract.clone()])
        }

        async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
            self.executed.store(true, Ordering::SeqCst);
            let descriptor = descriptor();
            let mut artifact_digest = descriptor.implementation_ref.artifact_digest.clone();
            let mut authority = invocation.authority.clone();
            if self.mismatch == Some("artifact") {
                artifact_digest = Digest::blake3(b"another-artifact");
            }
            if self.mismatch == Some("authority") {
                authority.decision_ref = EntityId::new();
            }
            let output_schema_version = if self.mismatch == Some("output-version") { 2 } else { 1 };
            Ok(OperationRecord {
                record_schema_version: 1,
                operation_id: invocation.operation_id,
                record_revision: RecordRevision(0),
                task_id: invocation.task.task_id,
                logical_key: "test-contract".into(),
                operation_name: OPERATION.into(),
                input_schema_version: 1,
                output_schema_version,
                final_input_ref: object_ref(b"input"),
                input_digest: Digest::blake3(b"input"),
                contract_ref: OperationContractRef {
                    plugin_id: descriptor.implementation_ref.plugin_id,
                    artifact_digest,
                    contract_digest: Digest::blake3(b"test-contract-protocol"),
                    receipt_reader_ref: descriptor.implementation(),
                },
                resource_bindings_ref: object_ref(b"resource"),
                authority_ref: authority,
                acceptance_predicate_ref: object_ref(b"acceptance"),
                retry_contract_ref: object_ref(b"retry"),
                checkpoint_scope_ref: None,
                state: OperationState::Resolved,
                outcome: Some(OperationOutcome::Succeeded),
                outcome_conflict: false,
                effect_status: EffectStatus::Complete,
                retry_of: None,
                compensates: None,
                possible_duplicate_of: vec![],
                prepared_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
                evidence_through: None,
            })
        }

        async fn reconcile(
            &self,
            _task: &TaskRecord,
            _operation_id: EntityId,
        ) -> Result<OperationRecord> {
            Err(anyhow::anyhow!("test reconcile is not used"))
        }
    }

    fn invocation() -> NativeTaskInvocation {
        let descriptor = descriptor();
        let task_id = EntityId::new();
        let commit = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
        let mut task = TaskRecord::subject_root(
            task_id,
            EntityId::new(),
            object_ref(b"task-input"),
            commit,
        );
        task.kind = KIND.into();
        task.definition_version = 1;
        task.implementation_ref = descriptor.implementation_ref.clone();
        let generation = RuntimeGeneration::new("test");
        NativeTaskInvocation {
            cancellation: Default::default(),
            context: CallContext::new_system(generation.clone()),
            task_invocation: TaskInvocation {
                task_id,
                task_revision: TaskRevision(0),
                record_revision: RecordRevision(0),
                invocation_id: EntityId::new(),
                epoch: ControllerEpoch(1),
                software_generation: generation,
                worker_id: EntityId::new(),
                node_id: EntityId::new(),
            },
            task,
            operation_id: EntityId::new(),
            authority: AuthorityRef {
                delegation_id: task_id,
                delegation_revision: RecordRevision(0),
                decision_ref: EntityId::new(),
            },
            input: serde_json::json!({"test": true}),
            child_tools: None,
        }
    }

    #[tokio::test]
    async fn a_declaration_for_another_plugin_is_refused_before_execution() {
        let executed = Arc::new(AtomicBool::new(false));
        let mut declared = contract();
        declared.plugin_id = EntityId::new();
        let handler = FixtureHandler {
            contract: declared,
            mismatch: None,
            executed: executed.clone(),
        };
        let error = execute_native_handler(&handler, invocation()).await.unwrap_err();
        let mismatch = error
            .downcast_ref::<NativeEffectContractMismatch>()
            .expect("typed contract refusal");
        assert_eq!(mismatch.field, "plugin_id");
        assert!(!executed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_returned_operation_bound_to_another_artifact_is_refused() {
        let handler = FixtureHandler {
            contract: contract(),
            mismatch: Some("artifact"),
            executed: Arc::new(AtomicBool::new(false)),
        };
        let error = execute_native_handler(&handler, invocation()).await.unwrap_err();
        let mismatch = error
            .downcast_ref::<NativeEffectContractMismatch>()
            .expect("typed contract refusal");
        assert_eq!(mismatch.field, "contract_ref.artifact_digest");
    }

    #[tokio::test]
    async fn a_returned_operation_bound_to_another_authority_is_refused() {
        let handler = FixtureHandler {
            contract: contract(),
            mismatch: Some("authority"),
            executed: Arc::new(AtomicBool::new(false)),
        };
        let error = execute_native_handler(&handler, invocation()).await.unwrap_err();
        let mismatch = error
            .downcast_ref::<NativeEffectContractMismatch>()
            .expect("typed contract refusal");
        assert_eq!(mismatch.field, "authority_ref");
    }

    #[tokio::test]
    async fn a_matching_operation_is_returned() {
        let handler = FixtureHandler {
            contract: contract(),
            mismatch: None,
            executed: Arc::new(AtomicBool::new(false)),
        };
        let operation = execute_native_handler(&handler, invocation()).await.unwrap();
        assert_eq!(operation.operation_name, OPERATION);
    }

    #[tokio::test]
    async fn an_independent_output_schema_version_is_allowed() {
        let handler = FixtureHandler {
            contract: contract(),
            mismatch: Some("output-version"),
            executed: Arc::new(AtomicBool::new(false)),
        };
        let operation = execute_native_handler(&handler, invocation()).await.unwrap();
        assert_eq!(operation.input_schema_version, 1);
        assert_eq!(operation.output_schema_version, 2);
    }

    #[test]
    fn a_tool_command_cannot_replace_a_shell_command() {
        let valid = |name: &str| ShellCommand { name: name.into(), positional: vec![] }.validate();
        valid("search").unwrap();
        for name in ["grep", "if", "tool", "browser", "", "two words", "../x"] {
            assert!(valid(name).is_err(), "{name:?}");
        }
    }
}
