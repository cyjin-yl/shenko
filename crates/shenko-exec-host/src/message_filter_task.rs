//! Plugin-owned external message filter and independent filter-health task.
//! Dry-run, promotion, disable, release and health all use the same durable
//! Store contract; no rule text is compiled into the kernel.

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
use shenko_store::Store;
use shenko_store::message_filter::MessageFilterCandidate;
use shenko_types::ids::*;
use shenko_types::effect::{
    CancelContract, CheckpointContract, EffectActionKind, EffectContract,
    EffectContractBuilder, ExternalEffect, GuaranteeBasis, IdempotencyGuarantee,
    LifecycleContract, ResourceAccess,
};
use shenko_types::object::Digest;
use shenko_types::operation::{OperationOutcome, OperationRecord};
use shenko_types::task::{ImplementationRef, TaskRecord};
use std::sync::Arc;

use crate::research_task::{record_outcome, run_recorded};

const KIND: &str = "message.filter";
const CONTRACT: &[u8] = b"shenko.host.message-filter/v1: plugin-owned durable rules over the subject's own external inbox; dry-run before promotion; quarantined originals remain replayable; health evidence uses an internal control lane";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum FilterOp {
    Preview,
    Apply,
    Disable,
    Release,
    Health,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct FilterInput {
    op: FilterOp,
    #[serde(default)]
    rule_id: Option<EntityId>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    source_glob: Option<String>,
    #[serde(default)]
    sender_glob: Option<String>,
    #[serde(default)]
    contains: Option<String>,
    #[serde(default)]
    event_ids: Vec<EntityId>,
    #[serde(default)]
    sample_limit: Option<usize>,
}

impl FilterInput {
    fn candidate(&self) -> Result<MessageFilterCandidate> {
        Ok(MessageFilterCandidate {
            name: self.name.clone().unwrap_or_else(|| "message-filter".into()),
            source_glob: self.source_glob.clone(),
            sender_glob: self.sender_glob.clone(),
            contains: self.contains.clone(),
        })
    }
}

pub struct MessageFilterHandler {
    store: Arc<Store>,
}

impl MessageFilterHandler {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    fn plugin_id() -> EntityId {
        EntityId(uuid::Uuid::from_u128(0x7f6e5d4c3b2a419887650fedcba98765))
    }

    fn freeze(input: &serde_json::Value) -> Result<FilterInput> {
        let input = FilterInput::deserialize(input)?;
        match input.op {
            FilterOp::Preview | FilterOp::Apply => {
                let candidate = input.candidate()?;
                ensure!(
                    candidate.source_glob.is_some()
                        || candidate.sender_glob.is_some()
                        || candidate.contains.is_some(),
                    "message filter preview/apply needs at least one condition"
                );
                if input.op == FilterOp::Apply {
                    ensure!(
                        input.rule_id.is_some(),
                        "message filter apply needs rule_id"
                    );
                }
            }
            FilterOp::Disable => ensure!(
                input.rule_id.is_some(),
                "message filter disable needs rule_id"
            ),
            FilterOp::Release => ensure!(
                !input.event_ids.is_empty(),
                "message filter release needs event_ids"
            ),
            FilterOp::Health => {}
        }
        Ok(input)
    }

    fn write(
        store: &Store,
        agent_id: EntityId,
        frozen: &FilterInput,
    ) -> Result<(serde_json::Value, OperationOutcome)> {
        match frozen.op {
            FilterOp::Preview => {
                let matches = store.preview_message_filter(
                    agent_id,
                    &frozen.candidate()?,
                    frozen.sample_limit.unwrap_or(8),
                )?;
                Ok((
                    serde_json::json!({"schema_version": 1, "op": "preview", "matches": matches}),
                    OperationOutcome::Succeeded,
                ))
            }
            FilterOp::Apply => {
                let rule_id = frozen
                    .rule_id
                    .context("message filter apply needs rule_id")?;
                let decision_ref = store
                    .cas
                    .seal_object(
                        &serde_json::to_vec(frozen)?,
                        "application/json",
                        "message_filters",
                        "MessageFilterRequest",
                        1,
                    )?
                    .object;
                let rule = store.upsert_message_filter_rule(
                    agent_id,
                    rule_id,
                    &frozen.candidate()?,
                    &decision_ref,
                )?;
                let evaluated = store.apply_message_filters(agent_id)?;
                Ok((
                    serde_json::json!({
                        "schema_version": 1, "op": "apply", "rule": rule, "evaluated": evaluated,
                    }),
                    OperationOutcome::Succeeded,
                ))
            }
            FilterOp::Disable => {
                let rule_id = frozen
                    .rule_id
                    .context("message filter disable needs rule_id")?;
                let changed = store.disable_message_filter_rule(agent_id, rule_id)?;
                Ok((
                    serde_json::json!({"schema_version": 1, "op": "disable", "rule_id": rule_id, "changed": changed}),
                    OperationOutcome::Succeeded,
                ))
            }
            FilterOp::Release => {
                let released = store.release_message_filter_events(agent_id, &frozen.event_ids)?;
                Ok((
                    serde_json::json!({"schema_version": 1, "op": "release", "released": released}),
                    OperationOutcome::Succeeded,
                ))
            }
            FilterOp::Health => {
                let report =
                    store.message_filter_health(agent_id, frozen.sample_limit.unwrap_or(8))?;
                let emitted = store.emit_message_filter_health(&report)?;
                Ok((
                    serde_json::json!({
                        "schema_version": 1, "op": "health", "report": report, "notice_emitted": emitted,
                    }),
                    OperationOutcome::Succeeded,
                ))
            }
        }
    }
}

#[async_trait]
impl NativeTaskHandler for MessageFilterHandler {
    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<FilterInput>()
    }

    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: KIND.into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-message-filter/1".into(),
            authority_refs: vec!["store.message_filter.own_subject/v1".into()],
            prompt_section: Some(
                "message.filter/v1 管理主体自己的外部消息过滤规则。preview：{\"op\":\"preview\",\"name\":\"候选\",\"source_glob\":\"napcat\",\"sender_glob\":\"*\",\"contains\":\"…\",\"sample_limit\":8} 只返回有界命中样例，不写入；apply 额外给 rule_id 才提升为启用规则；disable 给 rule_id 会停用并释放该规则隔离的原文；release 给 event_ids 可回放指定原文；health 返回接入计数、coverage、隔离来源、最近改动和有界样例，异常时走内部控制事件通知主体。规则是数据，不是内核写死的关键词；通配符误屏蔽时先看 health，再缩小/撤销规则并回放合法队列。"
                    .into(),
            ),
        })
    }

    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        Ok(vec![EffectContractBuilder::new(
            descriptor.implementation_ref.plugin_id,
            descriptor.implementation(),
            "message.filter.v1",
            descriptor.definition_version,
        )
        .resource("message_filter_rules", "own_subject_external_inbox", ResourceAccess::ReadWrite)
        .resource("quarantined_message_events", "own_subject_event_ids", ResourceAccess::ReadWrite)
        .action(EffectActionKind::Cancel)
        .idempotency(IdempotencyGuarantee::BestEffort)
        .external_effect(ExternalEffect {
            kind: "message_filter_state".into(),
            description: "apply/disable changes durable filtering; release makes selected original events eligible to re-enter subject input; health may emit an internal control notice".into(),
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
            capturable: vec!["frozen rule/event selection and committed receipts".into()],
            excluded: vec!["already delivered subject inputs and external senders".into()],
            coordinated: false,
            consistency: "receipt evidence only".into(),
        })
        .lifecycle(LifecycleContract {
            on_upgrade: "re-drive only the frozen idempotent rule/event write; do not duplicate released input".into(),
            on_uninstall: "new calls are withdrawn; rules, quarantined originals and receipts remain durable".into(),
            on_crash: "reconcile the original rule/event ids before release or promotion is repeated".into(),
            receipt_readable_after_removal: true,
        })
        .basis(GuaranteeBasis::ClaimOnly)
        .build()])
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let frozen = Self::freeze(&invocation.input)?;
        let agent_id = invocation.task.agent_id;
        run_recorded(
            &self.store,
            &invocation,
            CONTRACT,
            Self::plugin_id(),
            "message.filter.v1",
            "message_filter_execute",
            "message-filter-observation-v1",
            "message_filter_own_subject",
            &frozen,
            move |store, frozen| Self::write(store, agent_id, frozen),
        )
    }

    async fn reconcile(
        &self,
        task: &TaskRecord,
        operation_id: EntityId,
    ) -> Result<OperationRecord> {
        let operation = self.store.external_operation(operation_id)?;
        ensure!(
            operation.task_id == task.task_id && operation.operation_name == "message.filter.v1",
            "original_operation_contract_mismatch"
        );
        if operation.state == shenko_types::operation::OperationState::Resolved {
            return Ok(operation);
        }
        let attempt = self.store.external_operation_attempt(operation_id)?;
        if operation.state != shenko_types::operation::OperationState::InFlight
            || attempt.dispatch_stage != shenko_types::operation::AttemptDispatchStage::Armed
        {
            return Ok(operation);
        }
        let frozen = read_frozen(&self.store, &operation)?;
        let (result, outcome) = Self::write(&self.store, task.agent_id, &frozen)?;
        record_outcome(
            &self.store,
            &operation,
            &attempt,
            "message.filter.v1",
            &result,
            outcome,
            shenko_types::operation::EffectStatus::Complete,
        )
    }
}

fn read_frozen(store: &Store, operation: &OperationRecord) -> Result<FilterInput> {
    let object = &operation.final_input_ref;
    let bytes = store.cas.read_object(&object.digest)?;
    ensure!(
        bytes.len() as u64 == object.bytes
            && Digest::blake3(&bytes) == object.digest
            && operation.input_digest == object.digest,
        "message_filter_frozen_input_mismatch"
    );
    serde_json::from_slice(&bytes).context("message filter frozen input decode")
}
