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
use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use shenko_types::{
    agent::CallContext,
    effect::EffectContract,
    egress::EgressDeclarationDraft,
    ids::EntityId,
    operation::{AuthorityRef, OperationRecord},
    plugin_runtime::NativeCapabilityDeclaration,
    task::{ImplementationRef, TaskInvocation, TaskRecord},
};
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
#[derive(Debug, Clone, Serialize, Deserialize)]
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

/// The shared native runtime as seen by a finite model child. A child may
/// only call handlers that are actually registered: the runtime owns their
/// authority and their durable effects.
#[async_trait]
pub trait ChildToolRuntime: Send + Sync + 'static {
    /// The installed description of every allowed tool that is actually
    /// registered. An allowed tool the registry does not have is not
    /// offered: the child's catalog is the runtime's truth, not a wish.
    fn describe_tools(
        &self,
        allowed: &[shenko_types::output::ModelChildTool],
    ) -> Vec<(String, u32, String)>;

    async fn call_tool(
        &self,
        call: &ChildToolCall,
        parent: &TaskRecord,
        authority: &AuthorityRef,
        cancellation: CancellationToken,
    ) -> anyhow::Result<ChildToolOutcome>;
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

#[async_trait]
pub trait NativeTaskHandler: Send + Sync + 'static {
    fn descriptor(&self) -> Result<NativeTaskDescriptor>;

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

/// One runtime-owned lifetime for both delegated tasks and inline child tools.
/// Cancellation cannot drop an opted-in executor while it still owns a guest
/// or nested tool. Its final receipt remains eligible for evidence ingress.
pub async fn execute_native_handler(
    handler: &dyn NativeTaskHandler, invocation: NativeTaskInvocation,
) -> Result<OperationRecord> {
    let cancellation = invocation.cancellation.clone();
    anyhow::ensure!(!cancellation.is_cancelled(), "native execution stopped before handler entry");
    if handler.joins_execution_on_cancel() {
        return handler.execute(invocation).await;
    }
    tokio::select! {
        biased;
        _result = handler.execute(invocation) => _result,
        _ = cancellation.cancelled() => anyhow::bail!("native local wait stopped; reconcile the original operation"),
    }
}
