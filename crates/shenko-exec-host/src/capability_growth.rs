//! Durable capability-gap planning, build/install and original-task verification.

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use shenko_kernel::{
    runtime::PluginRuntime,
    task::{
        ChildToolCall, ChildToolRuntime, NativeTaskDescriptor, NativeTaskHandler,
        NativeTaskInvocation,
    },
};
use shenko_node::Node;
use shenko_store::Store;
use shenko_types::{
    capability::{
        CAPABILITY_GAP_SCHEMA_VERSION, CapabilityAttemptOutcome, CapabilityGapAttempt,
        CapabilityGapRecord, CapabilityGapState, CapabilityGrowthPlan, CapabilityGrowthRoute,
        CapabilityReference,
    },
    ids::EntityId,
    object::{Digest, ObjectRef},
    operation::{OperationOutcome, OperationRecord},
    plugin_runtime::NativeCapabilityDeclaration,
    task::{ImplementationRef, TaskRecord},
};
use std::{path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;

use crate::recorded::{RecordedAsync, run_recorded_async};

const CONTRACT: &[u8] = b"shenko.capability.growth/v1: durable gap records, replaceable plans, isolated build/install and original-task verification";
const MAX_LIMIT: usize = 128;

/// The concrete build/install boundary. The composition root implements this
/// with BuildProvider and the live WASI plugin lifecycle; tests can supply a
/// deterministic backend without weakening the durable gap state machine.
#[async_trait]
pub trait CapabilityGrowthBackend: Send + Sync {
    async fn build_install(
        &self,
        request: &CapabilityGrowthBuildRequest,
        cancellation: &CancellationToken,
    ) -> Result<serde_json::Value>;
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CapabilityGrowthBuildRequest {
    pub repo_root: PathBuf,
    pub plugin_name: String,
    pub version: String,
    pub package: Option<String>,
    pub binary_name: String,
    pub target: String,
    pub release: bool,
    pub extra_args: Vec<String>,
    pub entrypoint: String,
    pub source_uri: String,
    pub source_release: String,
    pub source_provenance: String,
    pub license: Option<String>,
    pub expected_digest: Option<Digest>,
    pub expected_sha256: Option<String>,
    pub capabilities: serde_json::Value,
    pub sync_environment: bool,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
enum GrowthInput {
    Record {
        #[serde(default)]
        gap_id: Option<EntityId>,
        original_goal: String,
        desired_capability: String,
        #[serde(default)]
        current_capabilities: Vec<CapabilityReference>,
        #[serde(default)]
        evidence_refs: Vec<ObjectRef>,
        #[serde(default)]
        missing_information: Vec<String>,
        failure_mode: String,
        #[serde(default)]
        affected_task_ids: Vec<EntityId>,
        success_criteria: Vec<String>,
        #[serde(default)]
        preferred_route: Option<CapabilityGrowthRoute>,
    },
    List {
        #[serde(default)]
        state: Option<CapabilityGapState>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Plan {
        gap_id: EntityId,
    },
    BuildInstall {
        gap_id: EntityId,
        request: Box<CapabilityGrowthBuildRequest>,
    },
    Verify {
        gap_id: EntityId,
        call: ChildToolCall,
    },
    Abandon {
        gap_id: EntityId,
        reason: String,
    },
}

/// Replaceable growth policy. It consumes typed gap evidence and the installed
/// inventory; it never parses prose or hard-codes task keywords.
pub trait CapabilityGrowthPolicy: Send + Sync {
    fn plan(&self, gap: &CapabilityGapRecord, installed: &[String]) -> CapabilityGrowthPlan;
}

pub struct DefaultCapabilityGrowthPolicy;

impl CapabilityGrowthPolicy for DefaultCapabilityGrowthPolicy {
    fn plan(&self, gap: &CapabilityGapRecord, installed: &[String]) -> CapabilityGrowthPlan {
        let route = gap.preferred_route.unwrap_or_else(|| {
            if gap.current_capabilities.iter().any(|capability| {
                installed.contains(&capability.kind) || capability.kind == gap.desired_capability
            }) {
                CapabilityGrowthRoute::ConfigureInstalled
            } else if !gap.missing_information.is_empty() {
                CapabilityGrowthRoute::ReadDocumentation
            } else {
                CapabilityGrowthRoute::ComposeExisting
            }
        });
        CapabilityGrowthPlan {
            gap_id: gap.gap_id,
            route,
            rationale: match route {
                CapabilityGrowthRoute::ConfigureInstalled =>
                    "the desired capability is already installed; verify configuration and exact version before adding a new implementation".into(),
                CapabilityGrowthRoute::ReadDocumentation =>
                    "the gap names missing information; read the exact installed version before concluding the interface is absent".into(),
                CapabilityGrowthRoute::ComposeExisting =>
                    "no missing fact is recorded; try a composition of installed primitives before building a new unit".into(),
                other => format!("the agent selected {other:?} from the recorded gap evidence"),
            },
            prerequisites: gap.missing_information.clone(),
            success_criteria: gap.success_criteria.clone(),
        }
    }
}

pub struct CapabilityGrowthHandler {
    store: Arc<Store>,
    node: Arc<Mutex<Node>>,
    runtime: Arc<PluginRuntime>,
    backend: Arc<dyn CapabilityGrowthBackend>,
    policy: Arc<dyn CapabilityGrowthPolicy>,
}

impl CapabilityGrowthHandler {
    pub fn new(
        store: Arc<Store>,
        node: Arc<Mutex<Node>>,
        runtime: Arc<PluginRuntime>,
        backend: Arc<dyn CapabilityGrowthBackend>,
    ) -> Self {
        Self {
            store,
            node,
            runtime,
            backend,
            policy: Arc::new(DefaultCapabilityGrowthPolicy),
        }
    }

    pub fn with_policy(mut self, policy: Arc<dyn CapabilityGrowthPolicy>) -> Self {
        self.policy = policy;
        self
    }

    fn plugin_id() -> EntityId {
        EntityId(uuid::Uuid::from_u128(0xf7d7c4550f2d4f0f9a517f6f7f7f7f7f))
    }

    fn load_gap(&self, agent_id: EntityId, gap_id: EntityId) -> Result<CapabilityGapRecord> {
        let gap = self
            .store
            .get_capability_gap(gap_id)?
            .context("capability gap not found")?;
        ensure!(
            gap.agent_id == agent_id,
            "capability gap belongs to another subject"
        );
        Ok(gap)
    }

    fn save(
        &self,
        gap: &mut CapabilityGapRecord,
        state: CapabilityGapState,
        route: Option<CapabilityGrowthRoute>,
        attempt: Option<CapabilityGapAttempt>,
    ) -> Result<()> {
        gap.state = state;
        gap.route = route;
        gap.revision = gap
            .revision
            .checked_add(1)
            .context("capability gap revision exhausted")?;
        gap.updated_at = Utc::now();
        if let Some(attempt) = attempt {
            ensure!(
                gap.attempts.len() < 64,
                "capability gap attempt bound exceeded"
            );
            gap.attempts.push(attempt);
        }
        gap.validate().map_err(anyhow::Error::msg)?;
        self.store.record_capability_gap(gap)
    }

    fn inventory(&self) -> Result<Vec<String>> {
        let mut installed = self
            .runtime
            .agent_capabilities()
            .into_iter()
            .map(|capability| capability.capability_id)
            .collect::<Vec<_>>();
        let node = self.node.lock();
        installed.extend(
            shenko_wasm::selected_installed_tools(&node)?
                .into_iter()
                .map(|tool| format!("wasi.tool.{}", tool.name)),
        );
        installed.sort();
        installed.dedup();
        Ok(installed)
    }

    async fn apply(
        &self,
        agent_id: EntityId,
        input: GrowthInput,
        child_tools: Option<Arc<dyn ChildToolRuntime>>,
        parent: TaskRecord,
        authority: shenko_types::operation::AuthorityRef,
        cancellation: CancellationToken,
    ) -> Result<serde_json::Value> {
        match input {
            GrowthInput::Record {
                gap_id,
                original_goal,
                desired_capability,
                current_capabilities,
                evidence_refs,
                missing_information,
                failure_mode,
                affected_task_ids,
                success_criteria,
                preferred_route,
            } => {
                let now = Utc::now();
                let gap = CapabilityGapRecord {
                    schema_version: CAPABILITY_GAP_SCHEMA_VERSION,
                    gap_id: gap_id.unwrap_or_else(EntityId::new),
                    agent_id,
                    original_goal,
                    desired_capability,
                    current_capabilities,
                    evidence_refs,
                    missing_information,
                    failure_mode,
                    affected_task_ids,
                    attempts: Vec::new(),
                    success_criteria,
                    state: CapabilityGapState::Open,
                    route: None,
                    preferred_route,
                    revision: 0,
                    created_at: now,
                    updated_at: now,
                };
                gap.validate().map_err(anyhow::Error::msg)?;
                self.store.record_capability_gap(&gap)?;
                Ok(serde_json::to_value(gap)?)
            }
            GrowthInput::List { state, limit } => {
                let limit = limit.unwrap_or(32).min(MAX_LIMIT);
                ensure!(limit > 0, "limit must be positive");
                Ok(
                    serde_json::json!({"gaps": self.store.list_capability_gaps(agent_id, state, limit)?}),
                )
            }
            GrowthInput::Plan { gap_id } => {
                let mut gap = self.load_gap(agent_id, gap_id)?;
                let plan = self.policy.plan(&gap, &self.inventory()?);
                self.save(
                    &mut gap,
                    CapabilityGapState::Planned,
                    Some(plan.route),
                    None,
                )?;
                Ok(serde_json::to_value(plan)?)
            }
            GrowthInput::BuildInstall { gap_id, request } => {
                let mut gap = self.load_gap(agent_id, gap_id)?;
                self.save(
                    &mut gap,
                    CapabilityGapState::Building,
                    Some(CapabilityGrowthRoute::BuildWasi),
                    None,
                )?;
                let receipt = match self.backend.build_install(&request, &cancellation).await {
                    Ok(receipt) => receipt,
                    Err(error) => {
                        self.save(
                            &mut gap,
                            CapabilityGapState::Open,
                            Some(CapabilityGrowthRoute::BuildWasi),
                            Some(CapabilityGapAttempt {
                                route: CapabilityGrowthRoute::BuildWasi,
                                summary: format!("build/install failed: {error:#}"),
                                evidence_refs: Vec::new(),
                                outcome: CapabilityAttemptOutcome::Failed,
                            }),
                        )?;
                        return Err(error);
                    }
                };
                self.save(
                    &mut gap,
                    CapabilityGapState::Verifying,
                    Some(CapabilityGrowthRoute::BuildWasi),
                    Some(CapabilityGapAttempt {
                        route: CapabilityGrowthRoute::BuildWasi,
                        summary: "candidate built and installed; original task verification is still required".into(),
                        evidence_refs: Vec::new(),
                        outcome: CapabilityAttemptOutcome::Succeeded,
                    }),
                )?;
                Ok(serde_json::json!({"gap": gap, "receipt": receipt}))
            }
            GrowthInput::Verify { gap_id, call } => {
                let mut gap = self.load_gap(agent_id, gap_id)?;
                let route = gap.route;
                self.save(&mut gap, CapabilityGapState::Verifying, route, None)?;
                let tools = child_tools
                    .context("original-task verification requires the native child runtime")?;
                let outcome = tools
                    .call_tool(&call, &parent, &authority, cancellation)
                    .await?;
                let succeeded = outcome.outcome == "succeeded";
                self.save(
                    &mut gap,
                    if succeeded {
                        CapabilityGapState::Resolved
                    } else {
                        CapabilityGapState::Open
                    },
                    route,
                    Some(CapabilityGapAttempt {
                        route: route.unwrap_or(CapabilityGrowthRoute::ComposeExisting),
                        summary: format!("original-task verification outcome: {}", outcome.outcome),
                        evidence_refs: outcome.evidence_ref.clone().into_iter().collect(),
                        outcome: if succeeded {
                            CapabilityAttemptOutcome::Succeeded
                        } else {
                            CapabilityAttemptOutcome::Failed
                        },
                    }),
                )?;
                Ok(serde_json::json!({"gap": gap, "verification": outcome}))
            }
            GrowthInput::Abandon { gap_id, reason } => {
                let mut gap = self.load_gap(agent_id, gap_id)?;
                ensure!(!reason.trim().is_empty(), "abandon requires a reason");
                let route = gap.route;
                self.save(
                    &mut gap,
                    CapabilityGapState::Abandoned,
                    route,
                    Some(CapabilityGapAttempt {
                        route: route.unwrap_or(CapabilityGrowthRoute::ComposeExisting),
                        summary: reason,
                        evidence_refs: Vec::new(),
                        outcome: CapabilityAttemptOutcome::Inconclusive,
                    }),
                )?;
                Ok(serde_json::to_value(gap)?)
            }
        }
    }
}

#[async_trait]
impl NativeTaskHandler for CapabilityGrowthHandler {
    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<GrowthInput>()
    }

    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: "capability.growth".into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-capability-growth/1".into(),
            authority_refs: vec!["store.capability_gaps.read_write.own_subject/v1".into()],
            prompt_section: Some(
                "capability.growth/v1 记录可观察能力缺口、选择可替换补全路线、在独立工作区构建/安装 WASI 候选，并通过原阻塞任务验证。record 必须保留 original_goal、desired_capability、failure_mode、success_criteria；plan 只给路线和前置条件；build_install 成功不等于缺口解决；verify 必须调用原任务并依据真实回执 resolved。不得用关键词过滤代替判断，也不得把安装成功冒充原任务成功。"
                    .into(),
            ),
        })
    }

    fn capabilities(&self) -> Vec<NativeCapabilityDeclaration> {
        vec![NativeCapabilityDeclaration {
            capability_id: "capability.growth".into(),
            version: "1".into(),
            description: "Record capability gaps, plan growth, build/install candidates and verify the original blocked task.".into(),
            usage: Some("record/list/plan/build_install/verify/abandon".into()),
        }]
    }

    fn joins_execution_on_cancel(&self) -> bool {
        true
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let input: GrowthInput = serde_json::from_value(invocation.input.clone())?;
        if let GrowthInput::List { limit, .. } = &input {
            ensure!(limit.unwrap_or(32) > 0, "limit must be positive");
        }
        let agent_id = invocation.task.agent_id;
        let child_tools = invocation.child_tools.clone();
        let parent = invocation.task.clone();
        let authority = invocation.authority.clone();
        let cancellation = invocation.cancellation.clone();
        run_recorded_async(
            RecordedAsync {
                store: &self.store,
                invocation: &invocation,
                contract: CONTRACT,
                plugin_id: Self::plugin_id(),
                operation_name: "capability.growth.v1",
                symbol: "capability.growth.execute",
                schema_name: "capability-growth-input-v1",
                capability_level: "local_build_and_native_verification",
                frozen: &input,
            },
            move |frozen| {
                let frozen = frozen.clone();
                async move {
                    let result = self
                        .apply(
                            agent_id,
                            frozen,
                            child_tools,
                            parent,
                            authority,
                            cancellation,
                        )
                        .await?;
                    Ok((result, OperationOutcome::Succeeded))
                }
            },
        )
        .await
    }

    async fn reconcile(
        &self,
        task: &TaskRecord,
        operation_id: EntityId,
    ) -> Result<OperationRecord> {
        let operation = self.store.external_operation(operation_id)?;
        ensure!(
            operation.task_id == task.task_id && operation.operation_name == "capability.growth.v1",
            "original_operation_contract_mismatch"
        );
        // Build/install and original-task verification may have external
        // effects. An armed attempt without its final receipt is not replayed.
        Ok(operation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixture::store_with_subject;
    use shenko_kernel::task::ChildToolOutcome;
    use shenko_node::Request;

    struct FakeBackend;

    #[async_trait]
    impl CapabilityGrowthBackend for FakeBackend {
        async fn build_install(
            &self,
            _request: &CapabilityGrowthBuildRequest,
            _cancellation: &CancellationToken,
        ) -> Result<serde_json::Value> {
            Ok(
                serde_json::json!({"installation_id": EntityId::new(), "artifact_digest": Digest::blake3(b"candidate")}),
            )
        }
    }

    struct FakeTools;

    #[async_trait]
    impl ChildToolRuntime for FakeTools {
        fn offered_tools(
            &self,
            _allowed: &[shenko_types::output::ModelChildTool],
        ) -> Vec<shenko_types::tool::OfferedTool> {
            Vec::new()
        }

        fn subject_tools(&self) -> Vec<shenko_types::output::ModelChildTool> {
            Vec::new()
        }

        fn shell_tools(
            &self,
            _allowed: &[shenko_types::output::ModelChildTool],
        ) -> Vec<shenko_kernel::task::ShellTool> {
            Vec::new()
        }

        async fn call_tool(
            &self,
            call: &ChildToolCall,
            _parent: &TaskRecord,
            _authority: &shenko_types::operation::AuthorityRef,
            _cancellation: CancellationToken,
        ) -> Result<ChildToolOutcome> {
            Ok(ChildToolOutcome {
                call_id: call.call_id.clone(),
                kind: call.kind.clone(),
                definition_version: call.definition_version,
                task_id: call.task_id,
                operation_id: EntityId::new(),
                outcome: "succeeded".into(),
                result: Some(serde_json::json!({"original_task": "completed"})),
                evidence_ref: None,
            })
        }
    }

    #[tokio::test]
    async fn gap_growth_requires_original_task_verification() -> anyhow::Result<()> {
        let (dir, store, agent_id, authority, root) = store_with_subject("capability-growth")?;
        let mut node = Node::open(&dir.join("node"))?;
        node.handle(Request::Initialize {
            node_id: EntityId::new(),
            identity: None,
        })?;
        let handler = CapabilityGrowthHandler::new(
            Arc::clone(&store),
            Arc::new(Mutex::new(node)),
            Arc::new(PluginRuntime::new()),
            Arc::new(FakeBackend),
        );
        let tools: Arc<dyn ChildToolRuntime> = Arc::new(FakeTools);
        let apply = |input| {
            handler.apply(
                agent_id,
                input,
                Some(Arc::clone(&tools)),
                root.clone(),
                authority.clone(),
                CancellationToken::new(),
            )
        };

        let recorded = apply(GrowthInput::Record {
            gap_id: None,
            original_goal: "Complete the blocked task".into(),
            desired_capability: "wasi.tool.candidate".into(),
            current_capabilities: Vec::new(),
            evidence_refs: Vec::new(),
            missing_information: vec!["source repository".into()],
            failure_mode: "no installed tool can perform the observation".into(),
            affected_task_ids: vec![root.task_id],
            success_criteria: vec!["the original task completes with a real receipt".into()],
            preferred_route: Some(CapabilityGrowthRoute::BuildWasi),
        })
        .await?;
        let gap_id: EntityId = serde_json::from_value(recorded["gap_id"].clone())?;
        let planned = apply(GrowthInput::Plan { gap_id }).await?;
        assert_eq!(planned["route"], "build_wasi");

        let built = apply(GrowthInput::BuildInstall {
            gap_id,
            request: Box::new(CapabilityGrowthBuildRequest {
                repo_root: dir.clone(),
                plugin_name: "candidate".into(),
                version: "0.1.0".into(),
                package: None,
                binary_name: "candidate".into(),
                target: "wasm32-wasip1".into(),
                release: true,
                extra_args: Vec::new(),
                entrypoint: "/tools/candidate".into(),
                source_uri: "file://candidate".into(),
                source_release: "0.1.0".into(),
                source_provenance: "capability-growth-test".into(),
                license: Some("MIT".into()),
                expected_digest: None,
                expected_sha256: None,
                capabilities: serde_json::to_value(shenko_node::PackageDeclaration::unrecorded())?,
                sync_environment: true,
                description: "candidate".into(),
            }),
        })
        .await?;
        assert_eq!(built["gap"]["state"], "verifying");
        assert_eq!(built["gap"]["attempts"].as_array().unwrap().len(), 1);

        let verified = apply(GrowthInput::Verify {
            gap_id,
            call: ChildToolCall {
                call_id: "verify-original".into(),
                task_id: EntityId::new(),
                kind: "wasi.exec".into(),
                definition_version: 2,
                input: serde_json::json!({"tool": "candidate"}),
            },
        })
        .await?;
        assert_eq!(verified["gap"]["state"], "resolved");
        assert_eq!(verified["gap"]["attempts"].as_array().unwrap().len(), 2);
        assert_eq!(verified["verification"]["outcome"], "succeeded");
        let gaps = store.list_capability_gaps(agent_id, Some(CapabilityGapState::Resolved), 8)?;
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].gap_id, gap_id);
        std::fs::remove_dir_all(dir).ok();
        Ok(())
    }
}
