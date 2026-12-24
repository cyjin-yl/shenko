//! Progressive plugin discovery, version-bound teaching and use auditing.

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use shenko_kernel::{
    runtime::PluginRuntime,
    task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation},
};
use shenko_node::Node;
use shenko_store::Store;
use shenko_types::{
    capability::{PLUGIN_GUIDE_SCHEMA_VERSION, PluginGuideRecord},
    ids::EntityId,
    object::{Digest, ObjectRef},
    operation::{
        AttemptDispatchStage, EffectStatus, OperationOutcome, OperationRecord, OperationState,
    },
    plugin_runtime::NativeCapabilityDeclaration,
    task::{ImplementationRef, TaskOutcome},
};
use std::{collections::BTreeMap, sync::Arc};

use crate::recorded::{RecordedAsync, run_recorded_async};

const CONTRACT: &[u8] = b"shenko.plugin.learning/v1: bounded discovery, version-bound guides and native-use audit; no external effects";
const MAX_LIMIT: usize = 128;

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
enum LearningInput {
    List {
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Get {
        plugin_kind: String,
        #[serde(default)]
        definition_version: Option<u32>,
        #[serde(default)]
        artifact_digest: Option<Digest>,
    },
    Teach(Box<TeachInput>),
    Audit {
        #[serde(default)]
        limit: Option<usize>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct TeachInput {
    #[serde(default)]
    guide_id: Option<EntityId>,
    #[serde(default)]
    expected_revision: Option<u64>,
    plugin_kind: String,
    definition_version: u32,
    artifact_digest: Digest,
    title: String,
    purpose: String,
    #[serde(default)]
    use_when: Vec<String>,
    #[serde(default)]
    not_when: Vec<String>,
    #[serde(default)]
    examples: Vec<String>,
    #[serde(default)]
    limitations: Vec<String>,
    #[serde(default)]
    recovery: Vec<String>,
    #[serde(default)]
    verification_scope: serde_json::Value,
    #[serde(default)]
    source_refs: Vec<ObjectRef>,
}

pub struct PluginLearningHandler {
    store: Arc<Store>,
    node: Arc<Mutex<Node>>,
    runtime: Arc<PluginRuntime>,
}

impl PluginLearningHandler {
    pub fn new(store: Arc<Store>, node: Arc<Mutex<Node>>, runtime: Arc<PluginRuntime>) -> Self {
        Self {
            store,
            node,
            runtime,
        }
    }

    fn plugin_id() -> EntityId {
        EntityId(uuid::Uuid::from_u128(0x7d957cbb0ad44f8f9d775e846d848f30))
    }

    fn guide(
        &self,
        agent_id: EntityId,
        plugin_kind: &str,
        version: Option<u32>,
        digest: Option<&Digest>,
    ) -> Result<Option<PluginGuideRecord>> {
        let guides = self
            .store
            .list_plugin_guides(agent_id, Some(plugin_kind), MAX_LIMIT)?;
        Ok(guides.into_iter().find(|guide| {
            version.is_none_or(|version| guide.definition_version == version)
                && digest.is_none_or(|digest| guide.artifact_digest == *digest)
        }))
    }

    fn list(
        &self,
        agent_id: EntityId,
        query: Option<&str>,
        limit: usize,
    ) -> Result<serde_json::Value> {
        let query = query.unwrap_or_default().to_ascii_lowercase();
        let mut cards = Vec::new();
        for capability in self.runtime.view().capabilities {
            let capability_id = capability.capability_id.clone();
            let help = self.runtime.help(&capability_id);
            let purpose = help
                .as_ref()
                .map(|help| help.purpose.clone())
                .unwrap_or_else(|| capability.description.clone());
            if !query.is_empty()
                && !format!(
                    "{} {} {}",
                    capability.capability_id, capability.version, purpose
                )
                .to_ascii_lowercase()
                .contains(&query)
            {
                continue;
            }
            cards.push(serde_json::json!({
                "plugin_kind": capability.capability_id,
                "version": capability.version,
                "artifact_digest": help.as_ref().map(|help| help.implementation.artifact.digest.clone()),
                "purpose": purpose,
                "enabled": capability.enabled,
                "source": "live",
                "guide_id": self.guide(agent_id, &capability_id, None, None)?.map(|guide| guide.guide_id),
            }));
        }
        let node = self.node.lock();
        for tool in shenko_wasm::selected_installed_tools(&node)? {
            let plugin_kind = format!("wasi.tool.{}", tool.name);
            if !query.is_empty()
                && !format!("{} {} {}", plugin_kind, tool.version, tool.name)
                    .to_ascii_lowercase()
                    .contains(&query)
            {
                continue;
            }
            cards.push(serde_json::json!({
                "plugin_kind": plugin_kind,
                "version": tool.version,
                "artifact_digest": tool.digest,
                "purpose": format!("Installed WASI tool {}", tool.name),
                "enabled": tool.enabled,
                "source": "node",
                "guide_id": self.guide(agent_id, &plugin_kind, None, None)?.map(|guide| guide.guide_id),
            }));
        }
        cards.truncate(limit);
        Ok(serde_json::json!({"cards": cards, "next": null}))
    }

    fn get(
        &self,
        agent_id: EntityId,
        plugin_kind: &str,
        version: Option<u32>,
        digest: Option<&Digest>,
    ) -> Result<serde_json::Value> {
        if let Some(capability) = self.runtime.capability(plugin_kind) {
            if version.is_some_and(|version| capability.version != version.to_string()) {
                ensure!(false, "requested plugin version is not the live version");
            }
            let help = self.runtime.help(plugin_kind);
            let guide = self.guide(agent_id, plugin_kind, version, digest)?;
            return Ok(serde_json::json!({
                "plugin_kind": plugin_kind,
                "version": capability.version,
                "capability": capability,
                "help": help,
                "guide": guide,
            }));
        }
        let node = self.node.lock();
        let tool = shenko_wasm::selected_installed_tools(&node)?
            .into_iter()
            .find(|tool| format!("wasi.tool.{}", tool.name) == plugin_kind)
            .context("installed plugin not found")?;
        if version.is_some_and(|version| version != 1) {
            ensure!(
                false,
                "requested plugin version is not the selected version"
            );
        }
        if digest.is_some_and(|digest| digest != &tool.digest) {
            ensure!(
                false,
                "requested artifact digest is not the selected artifact"
            );
        }
        let guide = self.guide(agent_id, plugin_kind, version, digest)?;
        Ok(serde_json::json!({
            "plugin_kind": plugin_kind,
            "version": tool.version,
            "tool": tool,
            "guide": guide,
        }))
    }

    fn teach(&self, agent_id: EntityId, input: TeachInput) -> Result<serde_json::Value> {
        let TeachInput {
            guide_id,
            expected_revision,
            plugin_kind,
            definition_version,
            artifact_digest,
            title,
            purpose,
            use_when,
            not_when,
            examples,
            limitations,
            recovery,
            verification_scope,
            source_refs,
        } = input;
        let now = Utc::now();
        let (guide_id, revision, created_at) = if let Some(guide_id) = guide_id {
            let existing = self
                .store
                .list_plugin_guides(agent_id, Some(&plugin_kind), MAX_LIMIT)?
                .into_iter()
                .find(|guide| guide.guide_id == guide_id)
                .context("plugin guide update target missing")?;
            ensure!(
                expected_revision == Some(existing.revision),
                "stale plugin guide revision"
            );
            ensure!(
                existing.definition_version == definition_version
                    && existing.artifact_digest == artifact_digest,
                "plugin guide update cannot change its version binding"
            );
            (guide_id, existing.revision + 1, existing.created_at)
        } else {
            ensure!(
                expected_revision.is_none(),
                "new plugin guide cannot have expected_revision"
            );
            (EntityId::new(), 0, now)
        };
        let guide = PluginGuideRecord {
            schema_version: PLUGIN_GUIDE_SCHEMA_VERSION,
            guide_id,
            agent_id,
            plugin_kind,
            definition_version,
            artifact_digest,
            title,
            purpose,
            use_when,
            not_when,
            examples,
            limitations,
            recovery,
            verification_scope,
            source_refs,
            revision,
            created_at,
            updated_at: now,
        };
        self.store.record_plugin_guide(&guide)?;
        Ok(serde_json::to_value(guide)?)
    }

    fn audit(&self, agent_id: EntityId, limit: usize) -> Result<serde_json::Value> {
        let results = self.store.list_native_task_results(agent_id, limit)?;
        let mut groups: BTreeMap<(String, String), (usize, Vec<ObjectRef>)> = BTreeMap::new();
        for result in results {
            let Some(task) = self.store.get_task(result.task_id)? else {
                continue;
            };
            let outcome = match result.outcome {
                TaskOutcome::Succeeded => "succeeded",
                TaskOutcome::Failed { .. } => "failed",
                TaskOutcome::Cancelled => "cancelled",
                TaskOutcome::Interrupted => "unknown",
            };
            let entry = groups.entry((task.kind, outcome.to_string())).or_default();
            entry.0 += 1;
            if entry.1.len() < 3 {
                entry.1.push(result.evidence_ref);
            }
        }
        let groups = groups.into_iter().map(|((kind, outcome), (count, evidence_refs))| {
            serde_json::json!({"plugin_kind": kind, "outcome": outcome, "count": count, "evidence_refs": evidence_refs})
        }).collect::<Vec<_>>();
        Ok(serde_json::json!({
            "groups": groups,
            "adoption": "observations only; write a version-bound guide with op=teach after independent validation",
        }))
    }

    async fn apply(&self, agent_id: EntityId, input: LearningInput) -> Result<serde_json::Value> {
        match input {
            LearningInput::List { query, limit } => {
                self.list(agent_id, query.as_deref(), limit.unwrap_or(32))
            }
            LearningInput::Get {
                plugin_kind,
                definition_version,
                artifact_digest,
            } => self.get(
                agent_id,
                &plugin_kind,
                definition_version,
                artifact_digest.as_ref(),
            ),
            LearningInput::Teach(input) => self.teach(agent_id, *input),
            LearningInput::Audit { limit } => self.audit(agent_id, limit.unwrap_or(128)),
        }
    }
}

#[async_trait]
impl NativeTaskHandler for PluginLearningHandler {
    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<LearningInput>()
    }

    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: "plugin.learning".into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-plugin-learning/1".into(),
            authority_refs: vec!["store.plugin_guides.read_write.own_subject/v1".into()],
            prompt_section: Some(
                "plugin.learning/v1 发现、读取并学习已安装插件。list 返回短能力索引；get 按 plugin_kind 读取确切版本 help 和 guide；teach 写入绑定 plugin_kind/version/artifact_digest 的使用说明；audit 汇总真实 native task 结果与证据。说明不是权限，未验证的使用效果必须写入 verification_scope，不得把安装成功当成自然任务成功。"
                    .into(),
            ),
        })
    }

    fn capabilities(&self) -> Vec<NativeCapabilityDeclaration> {
        vec![NativeCapabilityDeclaration {
            capability_id: "plugin.learning".into(),
            version: "1".into(),
            description: "Discover installed plugins, read exact-version help, teach version-bound guides and audit real use.".into(),
            usage: Some("list/get/teach/audit".into()),
        }]
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let input: LearningInput = serde_json::from_value(invocation.input.clone())?;
        let limit = match &input {
            LearningInput::List { limit, .. } | LearningInput::Audit { limit } => {
                limit.unwrap_or(32).min(MAX_LIMIT)
            }
            _ => 0,
        };
        ensure!(
            limit > 0
                || !matches!(
                    &input,
                    LearningInput::List { .. } | LearningInput::Audit { .. }
                ),
            "limit must be positive"
        );
        let agent_id = invocation.task.agent_id;
        run_recorded_async(
            RecordedAsync {
                store: &self.store,
                invocation: &invocation,
                contract: CONTRACT,
                plugin_id: Self::plugin_id(),
                operation_name: "plugin.learning.v1",
                symbol: "plugin.learning.execute",
                schema_name: "plugin-learning-input-v1",
                capability_level: "store_only",
                frozen: &input,
            },
            move |frozen| {
                let frozen = frozen.clone();
                async move {
                    Ok((
                        self.apply(agent_id, frozen).await?,
                        OperationOutcome::Succeeded,
                    ))
                }
            },
        )
        .await
    }

    async fn reconcile(
        &self,
        task: &shenko_types::task::TaskRecord,
        operation_id: EntityId,
    ) -> Result<OperationRecord> {
        let operation = self.store.external_operation(operation_id)?;
        ensure!(
            operation.task_id == task.task_id && operation.operation_name == "plugin.learning.v1",
            "original_operation_contract_mismatch"
        );
        if operation.state == OperationState::Resolved {
            return Ok(operation);
        }
        let attempt = self.store.external_operation_attempt(operation_id)?;
        if operation.state != OperationState::InFlight
            || attempt.dispatch_stage != AttemptDispatchStage::Armed
        {
            return Ok(operation);
        }
        let frozen: LearningInput = serde_json::from_slice(
            &self
                .store
                .cas
                .read_object(&operation.final_input_ref.digest)?,
        )?;
        let result = self.apply(task.agent_id, frozen).await?;
        crate::research_task::record_outcome(
            &self.store,
            &operation,
            &attempt,
            "plugin.learning.v1",
            &result,
            OperationOutcome::Succeeded,
            EffectStatus::Complete,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixture::store_with_subject;
    use shenko_kernel::runtime::CapabilityRegistration;
    use shenko_node::Request;

    #[tokio::test]
    async fn discovery_teaching_and_audit_share_version_bound_facts() -> anyhow::Result<()> {
        let (dir, store, agent_id, _authority, _root) = store_with_subject("plugin-learning")?;
        let mut node = Node::open(&dir.join("node"))?;
        node.handle(Request::Initialize {
            node_id: EntityId::new(),
            identity: None,
        })?;
        let runtime = Arc::new(PluginRuntime::new());
        runtime.register_capability(CapabilityRegistration {
            capability_id: "test.plugin".into(),
            version: "1".into(),
            description: "A test capability".into(),
            plugin_id: EntityId::new(),
            provider_id: None,
            enabled: true,
        })?;
        let handler = PluginLearningHandler::new(
            Arc::clone(&store),
            Arc::new(Mutex::new(node)),
            Arc::clone(&runtime),
        );

        let listed = handler.list(agent_id, Some("test"), 8)?;
        assert_eq!(listed["cards"][0]["plugin_kind"], "test.plugin");
        assert_eq!(listed["cards"][0]["version"], "1");

        let digest = Digest::blake3(b"test-plugin-artifact");
        let taught = handler.teach(
            agent_id,
            TeachInput {
                guide_id: None,
                expected_revision: None,
                plugin_kind: "test.plugin".into(),
                definition_version: 1,
                artifact_digest: digest.clone(),
                title: "Use the test plugin".into(),
                purpose: "Complete a bounded test task".into(),
                use_when: vec!["The task matches the declared capability".into()],
                not_when: vec!["A different artifact is installed".into()],
                examples: vec!["{\"op\":\"list\"}".into()],
                limitations: vec!["No external effects".into()],
                recovery: vec!["Read the exact-version help".into()],
                verification_scope: serde_json::json!({"natural_tasks": 0, "status": "unverified"}),
                source_refs: Vec::new(),
            },
        )?;
        let guide_id: EntityId = serde_json::from_value(taught["guide_id"].clone())?;
        let got = handler.get(agent_id, "test.plugin", Some(1), Some(&digest))?;
        assert_eq!(got["guide"]["guide_id"], guide_id.to_string());
        assert_eq!(got["guide"]["artifact_digest"], digest.to_string());
        assert_eq!(got["guide"]["verification_scope"]["status"], "unverified");

        let listed = handler.list(agent_id, None, 8)?;
        assert_eq!(listed["cards"][0]["guide_id"], guide_id.to_string());
        let audit = handler.audit(agent_id, 8)?;
        assert!(
            audit["groups"]
                .as_array()
                .is_some_and(|groups| groups.is_empty())
        );
        assert!(
            audit["adoption"]
                .as_str()
                .unwrap_or_default()
                .contains("observations only")
        );
        std::fs::remove_dir_all(dir).ok();
        Ok(())
    }
}
