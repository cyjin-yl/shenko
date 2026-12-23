//! Real finite, durable, multi-step tool-using model children.
//!
//! (委派与对话), (主体—child 双向协作), (child 的独立
//! system prompt / 模型 / 上下文 / 工具 / 输出预算), (递归收敛：父预算
//! 账户、去重), (有限子任务), R106/R107.
//!
//! A model child is NOT one generation with `tools=[]`. It is a bounded agent
//! run:
//!
//! * every model step is its own durable operation with its own T1/E1/T2 on
//!   the shared inference broker and the shared quota gate;
//! * a tool call runs a REAL registered native handler as a durable child
//!   subtask with its own operation, attempt, evidence and T2;
//! * the transcript, the step results, the tool results and the child's final
//!   answer are durable facts, so a restart continues the same run instead of
//!   starting a second one;
//! * the child's own system prompt, model, context, tool choice and output
//!   budget are authored by the delegator. Its per-step output budget is NOT
//!   the delegating step's single-turn cap; only real transport
//!   facts and the child's own total budget bound it;
//! * the run is finite: a step budget, a tool-call budget and a total token
//!   budget. A child never becomes a second infinite primary loop.
//!
//! Tool calls use the product's own control-line protocol
//! (`[tool:kind:version] {json}`), because the shared provider wire does not
//! carry provider-native tool blocks yet. The protocol, the tool catalog and
//! the run's facts are the child's; the authority, the execution and the
//! receipts belong to the shared native runtime.
use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use cordis_core::Context;
use serde::{Deserialize, Serialize};
use shenko_context_policy::{ContributionPlan, ContributionRegistry, ContributionScope, ContributionUsage};
use shenko_broker::{
    broker::{BrokerHandle, DispatchFence, InferenceReceiptSink, InferenceRecoverySource},
    request::*,
};
use shenko_store::{
    Store,
    child::{ChildSubjectMessage, DialogueDelivery, MAX_CHILD_DIALOGUE_BYTES, NATIVE_OPERATION_ID, PeerMessage, PeerSend, memo_uuid},
    external::{
        InferenceSendBinding, MODEL_CHILD_KIND as STORE_MODEL_CHILD_KIND,
        MODEL_CHILD_CONTRIBUTION_STEP_SCHEMA, MODEL_CHILD_QUOTA_OUTPUT_STEP_SCHEMA, MODEL_CHILD_QUOTA_STEP_SCHEMA,
        MODEL_CHILD_RESULT_OPERATION, MODEL_CHILD_STEP_OPERATION,
    },
};
use shenko_types::{
    commit::CommitRef,
    cognition::{CAP_CHILD_ROLE_FRAME, CognitionCall},
    evidence::{DecodeStatus, EvidenceReceipt, ObservationLevel},
    ids::*,
    object::*,
    operation::*,
    output::{
        ModelChildBudget, ModelChildReplyGrant, ModelChildSpec, ModelChildTool, PublicationTarget,
    },
    subject::{BudgetHint, DelegationIntent, PublicationIntent, ReplyGrant},
    task::*,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use uuid::Uuid;

use shenko_kernel::task::{
    ChildToolCall, ChildToolOutcome, ChildToolRuntime, NativeTaskDescriptor, NativeTaskHandler,
    NativeTaskInvocation,
};
use shenko_kernel::hooks::{HookPointId, HookRegistry};
use shenko_kernel::services::CognitionProjectionHandle;
use crate::quota_gate::{
    FrozenQuotaSelection, QuotaGate, QuotaRouteOwner, observe_quota_response, quota_dispatch_gate,
    select_quota_route, settle_quota_terminal,
};
use crate::child_receipt_verdicts::{dispatch_fence, generation_complete};

/// The native definition kind of a model child task. The store admits the
/// very same kind, so the sealed contract and the ledger agree.
pub const MODEL_CHILD_KIND: &str = STORE_MODEL_CHILD_KIND;
const ROLE: &str = "model-child/tool-agent@2";
/// Schema 4 freezes explicit provider routes inherited from S0. Schema 2
/// introduced finite RUN contracts and schema 3 fixed reply-account identity.
const CONTRACT_SCHEMA: u32 = 4;
/// Original-transport-only contracts, before explicit frozen profile routing.
const TRANSPORT_CONTRACT_SCHEMA: u32 = 3;
/// The contract version that still derived the outbound account from the
/// target's audience kind. Sealed contracts of that version keep their own
/// derivation, so a historical run still recovers exactly as it was sealed.
const LEGACY_CONTRACT_SCHEMA: u32 = 2;
/// Public display text retained after decoding the complete model result.
const MAX_STEP_TEXT_BYTES: usize = 64 * 1024;
/// Bounded tool result handed back to the model.
const MAX_TOOL_RESULT_BYTES: usize = 16 * 1024;
/// The whole transcript kept in one step payload.
const MAX_TRANSCRIPT_BYTES: usize = 256 * 1024;

const ROLE_CONTRACT: &str = "运行角色：有明确任务边界的有限模型 child，不是持续主体，也没有第二条无限主动循环。\n\
你可以分多步完成一个明确任务：每一步先判断还需要什么事实或真实效果，需要时用工具调用行请求一个已注册能力，拿到结果后继续下一步，最后给出结论。\n\
工具调用行格式：[tool:kind:版本] {json}；一次输出可以有多行工具调用，按出现顺序执行；一行只写一个 JSON 对象。\n\
工具结果会以 [tool_result:kind:版本] 开头的用户消息交回给你；工具失败、未注册、超出预算或结果未知时同样会给你一条事实消息，不要臆造成功，也不要无意义地重复同一次调用。\n\
可用工具目录（列出本轮已注册且可调用的工具；未列出不等于环境中不存在相应能力）：\n\
本轮没有可调用的工具时，请用你自己的知识与推理完成任务，并如实说明缺少哪些事实。\n\
你不能直接写文件、执行 shell、访问网络或对外发消息，除非它作为已注册工具出现在目录里。\n\
只有在你被明确授权外发时，才可以用 [reply] 正文发出一条消息；目标由授权固定，你不能选择或改投。\n\
每一步有独立的输出预算，整个运行还有总步数、总工具调用和总 token 预算；预算用尽时如实说明还差什么，不要假装完成。\n\
如果你缺少必须由 owner 决定的信息，用 [ask] 写下一个问题结束本轮；owner 的回答会作为同一讨论的下一条用户消息交回给你。\n\
[ask] 会作为一条持久对话消息交给主体；主体处理后可回复同一消息，不要重复发送同一个问题。\n\
需要向主体报告观察、能力缺口或方案时，用 [subject] 写一条持久对话消息；它不是最终结果，也不会替代任务验收。\n\
你运行期间 owner 也可能直接发来 [owner 消息 …]；那是同一讨论里新的用户消息，读懂它再决定下一步，不要把它当成任务说明的重置或新的运行。\n\
你的输出是交回 owner 的结果正文，不是主体控制协议；不得声称未实际执行的工具或外部动作已经完成。\n\
以下是 owner 为你独立编写的完整语义 system prompt：";

/// One message the child addressed to a team peer, parsed from its own output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelChildTell {
    to: String,
    message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ModelChildSubjectTurn {
    Question { message: String },
    Message { message: String },
}

/// The longest a child waits for a peer before it takes its next step.
const PEER_WAIT_LIMIT: chrono::Duration = chrono::Duration::seconds(600);

/// One tool call the child asked for, parsed from its own output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelChildToolCall {
    /// The child's stable call identity (derived, so a restart repeats it).
    pub call_id: String,
    pub kind: String,
    pub definition_version: u32,
    pub input: serde_json::Value,
}

/// One reply the child was granted to send, parsed from its own output. The
/// destination is NOT chosen by the child: the grant names the single target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelChildReply {
    pub body: String,
}

/// The frozen child contract: the sealed RUN, not one generation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrozenModelChild {
    schema_version: u32,
    task_id: EntityId,
    created_by_step_id: EntityId,
    spec: ModelChildSpec,
    provider_binding: ProviderBinding,
    /// Installed routes observed by the delegating S0. Nested children inherit
    /// these exact facts; recovery never consults a newer route catalogue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child_provider_bindings: Option<Vec<ProviderBinding>>,
    software_generation: RuntimeGeneration,
    role_revision: String,
    /// The child's own finite budget.
    budget: ModelChildBudget,
    /// The child's per-step output budget.
    max_tokens: u64,
    /// The outbound authority bound to this child, when one was granted.
    reply_grant: Option<ReplyGrant>,
    /// The single destination that grant names. The child never chooses or
    /// narrows it; the grant owns it.
    reply_target: Option<PublicationTarget>,
    /// The earlier child run this one continues, when the owner answered a
    /// question instead of starting a new discussion.
    continued_from: Option<EntityId>,
    /// Digest of the authored semantic prompt.
    prompt_fingerprint: Digest,
    /// Digest of the authored tool choice.
    toolset_fingerprint: Digest,
}

struct FrozenChildRouting<'a> {
    schema: u32,
    bindings: Option<&'a [ProviderBinding]>,
}

impl FrozenModelChild {
    fn new(
        task_id: EntityId,
        step_id: EntityId,
        spec: ModelChildSpec,
        transport: &ProviderBinding,
        child_provider_bindings: Option<&[ProviderBinding]>,
        generation: RuntimeGeneration,
        continued_from: Option<EntityId>,
    ) -> Result<Self> {
        Self::build(
            task_id,
            step_id,
            spec,
            transport,
            FrozenChildRouting {
                schema: if child_provider_bindings.is_some() { CONTRACT_SCHEMA } else { TRANSPORT_CONTRACT_SCHEMA },
                bindings: child_provider_bindings,
            },
            generation,
            continued_from,
        )
    }

    fn build(
        task_id: EntityId,
        step_id: EntityId,
        spec: ModelChildSpec,
        transport: &ProviderBinding,
        routing: FrozenChildRouting<'_>,
        generation: RuntimeGeneration,
        continued_from: Option<EntityId>,
    ) -> Result<Self> {
        let FrozenChildRouting { schema, bindings: child_provider_bindings } = routing;
        ensure!(
            !spec.goal.trim().is_empty() && spec.goal.len() <= 64 * 1024,
            "invalid model child goal"
        );
        ensure!(
            !spec.system_prompt.trim().is_empty() && spec.system_prompt.len() <= 64 * 1024,
            "invalid child semantic prompt"
        );
        ensure!(
            !spec.model.trim().is_empty()
                && spec.model.len() <= 512
                && !spec.model.chars().any(char::is_control),
            "invalid child model"
        );
        ensure!(spec.max_tokens > 0, "invalid child output budget");
        for context in &spec.context {
            ensure!(
                !context.label.trim().is_empty()
                    && context.label.len() <= 512
                    && !context.text.trim().is_empty()
                    && context.text.len() <= 64 * 1024,
                "invalid child context block"
            );
        }
        for tool in &spec.tools {
            ensure!(
                !tool.kind.is_empty()
                    && tool.kind.len() <= 128
                    && tool
                        .kind
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
                    && tool.definition_version > 0,
                "invalid child tool choice"
            );
        }
        if let Some(answer) = &spec.owner_answer {
            ensure!(
                !answer.trim().is_empty() && answer.len() <= 64 * 1024,
                "invalid owner answer"
            );
        }
        // A team member is addressed by name, so a team needs one; both are
        // short single-line labels that fit inside a [tell:<name>] line.
        if let Some(name) = &spec.name {
            ensure!(ModelChildSpec::valid_label(name), "invalid child name");
        }
        if let Some(team) = &spec.team {
            ensure!(
                ModelChildSpec::valid_label(team),
                "invalid child team label"
            );
            ensure!(
                spec.name.is_some(),
                "a team member needs a name its peers can address"
            );
        }
        let budget = ModelChildBudget::resolve(&spec);
        ensure!(budget.is_finite(), "child budget is not finite");
        ensure!(
            budget.max_total_tokens >= spec.max_tokens,
            "child total budget is below its own per-step output budget"
        );
        ensure!(
            (schema == CONTRACT_SCHEMA) == child_provider_bindings.is_some(),
            "frozen profile routing does not match the child contract schema"
        );
        if let Some(bindings) = child_provider_bindings {
            validate_child_provider_bindings(bindings)?;
        }
        // Resolve only an explicitly named profile from the original S0. Model
        // names are opaque provider input, never a heuristic for transport.
        let selected = match spec.profile_id.as_deref() {
            Some(profile_id) => {
                ensure!(!profile_id.trim().is_empty() && profile_id.len() <= 512
                    && !profile_id.chars().any(char::is_control), "invalid child profile_id");
                child_provider_bindings
                    .ok_or_else(|| anyhow::anyhow!("legacy S0 has no explicit child provider routes"))?
                    .iter().find(|binding| binding.profile_id() == profile_id)
                    .ok_or_else(|| anyhow::anyhow!("child profile_id was not installed in the delegating S0: {profile_id}"))?
            }
            None => transport,
        };
        // A transport default is not a maximum. Preserve the authored request;
        // the broker and provider admit it against actual resource facts.
        let provider_binding = selected.with_model(&spec.model)?;
        if let Some(grant) = spec.reply_grant.as_ref() {
            ensure!(
                schema == LEGACY_CONTRACT_SCHEMA || !grant.contradicts_target_account(),
                "reply grant account contradicts the account of its own publication target"
            );
        }
        let granted_account = spec.reply_grant.as_ref().map(|grant| match schema {
            LEGACY_CONTRACT_SCHEMA => grant
                .account
                .clone()
                .unwrap_or_else(|| grant.target.kind.clone()),
            _ => grant.account_namespace().to_string(),
        });
        let reply_grant = spec.reply_grant.as_ref().map(|grant| ReplyGrant {
            grant_id: derived_id(
                "shenko.model-child.reply-grant",
                &[task_id.to_string().as_str(), grant.target.kind.as_str()],
            ),
            task_id,
            target_provider: grant.target.channel.clone(),
            target_account: granted_account.clone().unwrap_or_default(),
            target_conversation: grant.target.id.to_string(),
            reply_to_event_id: grant.reply_to_event_id.unwrap_or_else(EntityId::nil),
            allowed_message_types: grant.allowed_message_types.clone(),
            expires_at: grant.expires_at,
        });
        let reply_target = spec.reply_grant.as_ref().map(|grant| grant.target.clone());
        let max_tokens = spec.max_tokens;
        let prompt_fingerprint = Digest::blake3(spec.system_prompt.as_bytes());
        let toolset_fingerprint = Digest::blake3(&serde_json::to_vec(&spec.tools)?);
        Ok(Self {
            schema_version: schema,
            task_id,
            created_by_step_id: step_id,
            spec,
            provider_binding,
            child_provider_bindings: child_provider_bindings.map(<[ProviderBinding]>::to_vec),
            software_generation: generation,
            role_revision: ROLE.into(),
            budget,
            max_tokens,
            reply_grant,
            reply_target,
            continued_from,
            prompt_fingerprint,
            toolset_fingerprint,
        })
    }

    fn validate(&self) -> Result<()> {
        let expected = match self.schema_version {
            CONTRACT_SCHEMA | TRANSPORT_CONTRACT_SCHEMA | LEGACY_CONTRACT_SCHEMA => Self::build(
                self.task_id,
                self.created_by_step_id,
                self.spec.clone(),
                &self.provider_binding,
                FrozenChildRouting {
                    schema: self.schema_version,
                    bindings: self.child_provider_bindings.as_deref(),
                },
                self.software_generation.clone(),
                self.continued_from,
            )?,
            other => anyhow::bail!("unsupported model child contract version {other}"),
        };
        ensure!(self == &expected, "frozen model child contract mismatch");
        Ok(())
    }

    /// The tool kinds the child may call. An empty list means a text-only
    /// child: it has no tools at all.
    fn allowed_tools(&self) -> &[ModelChildTool] {
        &self.spec.tools
    }

}

/// A profile id names one exact transport in a frozen catalogue. Duplicates
/// would make selection depend on list order rather than sealed identity.
pub(crate) fn validate_child_provider_bindings(bindings: &[ProviderBinding]) -> Result<()> {
    let mut ids = BTreeSet::new();
    for binding in bindings {
        ensure!(ids.insert(binding.profile_id()), "duplicate frozen child provider profile_id");
        if let ProviderBinding::Profile { profile, .. } = binding { profile.validate()?; }
    }
    Ok(())
}

/// The frozen input of ONE model step. It descends from the sealed child
/// contract and carries the exact payload this step sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrozenModelChildStep {
    schema_version: u32,
    contract_digest: Digest,
    step_index: u32,
    request_id: EntityId,
    provider_binding: ProviderBinding,
    max_tokens: u64,
    payload: InferencePayload,
    payload_fingerprint: Digest,
    /// Historical schema 1 had no contribution collection. Schema 2 always
    /// seals a plan, including an explicitly empty plan. A missing/null plan
    /// must never turn a schema-2 request into an unused contribution.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "read_contribution_plan")]
    contribution_plan: Option<ContributionPlan>,
    /// The owner messages this step carried into its payload. They are bound
    /// to their authored intent identity, so the same message is never read
    /// twice and the sealed bytes prove exactly what this step was told.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dialogue: Vec<DialogueDelivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quota_selection: Option<FrozenQuotaSelection>,
}

fn read_contribution_plan<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<ContributionPlan>, D::Error> {
    // A plan sealed before the cutover spells the sourced-content
    // kind `fact`. The sealed bytes are never rewritten; this reader migrates
    // its parsed copy through the one named migration.
    let mut document = serde_json::Value::deserialize(deserializer)?;
    shenko_types::plugin_runtime::migrate_legacy_contribution_kinds(&mut document);
    ContributionPlan::deserialize(document)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

impl FrozenModelChildStep {
    fn contribution_usage(&self, task_id: EntityId, seal: &ObjectRef) -> Result<Option<ContributionUsage>> {
        let Some(plan) = &self.contribution_plan else { return Ok(None); };
        let scope = ContributionScope { scope_id: task_id, task_id: Some(task_id) };
        ensure!(plan.missing_required.is_empty()
            && plan.contributions.iter().all(|item| item.scope == scope && item.tokens <= item.budget_tokens)
            && plan.contributions.iter().try_fold(0u64, |total, item| total.checked_add(item.tokens)) == Some(plan.total_tokens),
            "sealed child contribution scope/token evidence mismatch");
        if plan.contributions.is_empty() && plan.omitted.is_empty() { return Ok(None); }
        Ok(Some(plan.usage(self.request_id, u64::from(self.step_index), task_id.to_string(), seal.digest.clone())))
    }
}

/// The durable record of one finished model step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelChildStepRecord {
    schema_version: u32,
    task_id: EntityId,
    step_index: u32,
    request_id: EntityId,
    provider_binding: ProviderBinding,
    stop_reason: String,
    /// The recorded child parser's public display text. New records retain
    /// a UTF-8 prefix only after the complete source is decoded.
    /// Controls are stored separately below; readers must not strip or
    /// reinterpret this field, including in archived version-1 records.
    text: String,
    text_truncated: bool,
    tool_calls: Vec<ModelChildToolCall>,
    reply: Option<ModelChildReply>,
    question: Option<String>,
    /// Structural diagnostics of the original control stream. A terminal
    /// provider response with invalid controls is not a completed child run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    protocol_errors: Vec<String>,
    /// The owner messages this step read, kept as durable facts so a restart
    /// and a continued discussion rebuild the same transcript.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dialogue: Vec<DialogueDelivery>,
    usage: Option<TokenUsage>,
    output_ref: Option<ObjectRef>,
    complete: bool,
    /// Messages this step addressed to team peers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tells: Vec<ModelChildTell>,
    /// Ordered durable dialogue turns addressed to the subject. `question`
    /// remains the termination fact; this vector preserves authorship order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    subject_turns: Vec<ModelChildSubjectTurn>,
    /// This step chose to wait for a peer before its next step; the text is
    /// what it waits for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wait: Option<String>,
    /// When the wait began: the durable anchor of its deadline, so a restart
    /// waits only the time that is left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wait_from: Option<chrono::DateTime<chrono::Utc>>,
}

/// Why a model child run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ModelChildTermination {
    /// The child produced a final answer.
    Completed,
    /// The child asked the owner a question and waits for the answer.
    NeedsDecision,
    /// The step budget was exhausted before a final answer.
    StepsExhausted,
    /// The total output budget was exhausted before a final answer.
    BudgetExhausted,
    /// The tool-call budget was exhausted before a final answer.
    ToolBudgetExhausted,
    /// A generation failed its existing terminal acceptance predicate.
    /// Preserve its partial text and E1 without authorizing effects.
    GenerationFailed,
    /// Invalid controls remained when the existing finite repair budget ran out.
    ProtocolInvalid,
    /// The run stopped with an error outside a generation.
    RunStopped,
    /// Interactive input asked the running generation to yield. The original
    /// provider request finished and its transcript/effects remain in E1.
    Cancelled,
}

/// Only the subject's admitted structured control reaches this constructor.
/// The binding is its sealed S0 transport, never mutable runtime environment.
pub(crate) fn prepare_model_delegation(
    task_id: EntityId,
    step_id: EntityId,
    spec: &ModelChildSpec,
    transport: &ProviderBinding,
    child_provider_bindings: Option<&[ProviderBinding]>,
    generation: &RuntimeGeneration,
) -> Result<DelegationIntent> {
    let frozen = FrozenModelChild::new(
        task_id,
        step_id,
        spec.clone(),
        transport,
        child_provider_bindings,
        generation.clone(),
        spec.continue_task_id,
    )?;
    Ok(DelegationIntent {
        intent_id: task_id,
        goal: spec.goal.clone(),
        system_prompt: spec.system_prompt.clone(),
        model: Some(spec.model.clone()),
        capabilities: vec![],
        budget_hint: Some(BudgetHint {
            max_tokens: Some(spec.max_tokens),
            max_duration_secs: None,
        }),
        reply_grant: frozen.reply_grant.clone(),
        definition: Some(NativeTaskDefinition {
            kind: MODEL_CHILD_KIND.into(),
            definition_version: 1,
            input: serde_json::to_value(&frozen)?,
        }),
    })
}

/// Read-only feedback before S1. The Store still consumes the source task's
/// revision and reserves every transfer atomically at final admission.
pub(crate) fn check_continuation_allocations(store: &Store, intents: &[DelegationIntent]) -> Result<()> {
    let mut remaining = BTreeMap::<EntityId, ModelChildBudget>::new();
    for intent in intents {
        let Some(definition) = &intent.definition else { continue };
        if definition.kind != MODEL_CHILD_KIND { continue; }
        let contract: FrozenModelChild = serde_json::from_value(definition.input.clone())?;
        let Some(previous) = contract.continued_from else { continue };
        let balance = match remaining.entry(previous) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(store.model_child_continuation_remaining_budget(previous)?)
            }
        };
        ensure!(contract.budget.max_total_tokens <= balance.max_total_tokens
            && contract.budget.max_tool_calls <= balance.max_tool_calls,
            "continuation {} exceeds source {} durable remaining budget: requested {} tokens / {} tool calls; remaining {} tokens / {} tool calls",
            intent.intent_id, previous, contract.budget.max_total_tokens, contract.budget.max_tool_calls,
            balance.max_total_tokens, balance.max_tool_calls);
        balance.max_total_tokens -= contract.budget.max_total_tokens;
        balance.max_tool_calls -= contract.budget.max_tool_calls;
    }
    Ok(())
}

/// A deterministic identity derived from stable facts. The same facts always
/// produce the same identity, so a restarted child reuses its own steps and
/// tool calls instead of creating a second run.
pub fn derived_id(namespace: &str, parts: &[&str]) -> EntityId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(namespace.as_bytes());
    for part in parts {
        hasher.update(&[0_u8]);
        hasher.update(part.as_bytes());
    }
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    // Shape the derived bytes like a UUIDv5 so the id stays a normal id.
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    EntityId(Uuid::from_bytes(bytes))
}

/// The durable subtask identity of one tool call. It is derived from the
/// call identity alone, so a restarted run and a continued discussion read
/// the very same subtask instead of executing the tool twice.
pub(crate) fn tool_task_id(call_id: &str) -> EntityId {
    derived_id("shenko.model-child.tool", &[call_id])
}

/// Whether the sealed child contract granted exactly this tool.
fn nested_tool_granted(contract: &FrozenModelChild, tool: &ModelChildTool) -> bool {
    contract.allowed_tools().iter().any(|granted| {
        granted.kind == tool.kind && granted.definition_version == tool.definition_version
    })
}

/// Why a tool call never became a durable subtask, when that reason is a
/// deterministic function of durable facts. `None` means this run cannot say:
/// the call may still be waiting for its own evidence.
///
/// A refused call is the child's own escalation attempt, so it must read the
/// real refusal in its next step — never an invented success, and never a
/// silent "unknown" that invites the same escalation again.
fn refused_tool_reason(contract: &FrozenModelChild, call: &ModelChildToolCall) -> Option<String> {
    if !contract
        .allowed_tools()
        .iter()
        .any(|tool| tool.kind == call.kind && tool.definition_version == call.definition_version)
    {
        return Some(format!(
            "unavailable {}",
            serde_json::json!({
                "reason": "this tool is not part of the child's granted tool choice",
                "kind": call.kind,
                "definition_version": call.definition_version,
            })
        ));
    }
    if call.kind != MODEL_CHILD_KIND {
        // Neither a subtask nor a kept answer exists: the run stopped before
        // it made this call, or it is older than kept answers. Either way the
        // tool never executed.
        return Some(format!(
            "unavailable {}",
            serde_json::json!({
                "reason": "this call never reached a tool; nothing was executed",
                "kind": call.kind,
                "definition_version": call.definition_version,
            })
        ));
    }
    let spec: ModelChildSpec = serde_json::from_value(call.input.clone()).ok()?;
    let widened = spec
        .tools
        .iter()
        .filter(|tool| !nested_tool_granted(contract, tool))
        .map(|tool| format!("{}:{}", tool.kind, tool.definition_version))
        .collect::<Vec<_>>();
    if !widened.is_empty() {
        return Some(format!(
            "not_allowed {}",
            serde_json::json!({
                "reason": "a nested model child may not request a tool its own parent was not granted",
                "tools": widened,
            })
        ));
    }
    // A nested spec that is well formed and inside the granted tools either
    // ran as a durable subtask or was refused for its own budget/contract.
    // The budget reason is deterministic too.
    let budget = ModelChildBudget::resolve(&spec);
    if !budget.is_finite() {
        return Some("failed {\"reason\":\"nested model child budget is not finite\"}".to_string());
    }
    None
}

fn plugin_id() -> EntityId {
    "de5bdc7a-ae54-45d5-948c-125f515f866d"
        .parse()
        .expect("fixed model child plugin UUID")
}

/// The delegation grammar the subject reads.
///
/// The outbound authority is described by the versioned publication target
/// itself: `schema_version` 2, an opaque string id and the account
/// namespace. An unversioned target or a numeric id cannot be bound to a
/// channel at all, and the audience kind is not an account.
fn delegation_grammar(profile_id: &str, bindings: &[ProviderBinding]) -> String {
    let routes = child_route_catalog(bindings);
    format!(
        "有限模型 child 已注册（多步有界运行）：[delegate] {{\"goal\":\"…\",\"system_prompt\":\"你为该 child 独立写的完整语义 prompt\",\"model\":\"…\",\"max_tokens\":2048,\
 \"tools\":[{{\"kind\":\"<已注册定义 kind>\",\"definition_version\":1}}],\
 \"context\":[{{\"label\":\"…\",\"text\":\"…\"}}],\
 \"budget\":{{\"max_total_tokens\":8192,\"max_steps\":8,\"max_tool_calls\":8}},\
 \"reply_grant\":{{\"target\":{{\"schema_version\":2,\"channel\":\"…\",\"kind\":\"…\",\"id\":\"…\",\"account\":\"…\"}},\"allowed_message_types\":[\"text\"],\"expires_at\":\"…\"}},\
 \"continue_task_id\":\"<先前已完成的 child 任务 id>\",\"owner_answer\":\"<你对它提问的回答>\",\
 \"name\":\"<你给它起的名字>\",\"team\":\"<团队名>\"}}。\
只有 goal/system_prompt/model/max_tokens 必填；tools 为空即纯文本 child；continue_task_id 与 owner_answer 必须同时出现（继续同一讨论）。\
继续运行只能使用原运行剩下的总 token 与工具调用预算：child 结果里的 continuation.remaining_total_tokens/remaining_tool_calls 给出上限，新 budget 超过它会被拒绝。\
reply_grant 是可选的外发授权：target 必须是已注册通道的版本化目标——schema_version 固定 2，id 是平台不透明字符串（不要写数字），account 是账号命名空间（未知时留空字符串）；kind 是受众类别，不是账号。\
child 每步一次真实 generation，可按 tools 调用**已注册**能力，工具结果回灌下一步；它自己的输出预算不受你本步上限限制，但受实际资源准入与它自己的 budget 限制。\
name 与 team 可选：同一步里 team 相同的 child 是一个团队，彼此按 name 直接交流、可以等同伴的结果，不经你转达；有 team 就必须有 name，名字在团队内唯一。\
同一团队给相同的 system_prompt 和 tools、把各自的分工写进 goal，它们的 prompt 只在最后一行不同，可以共享同一段推理前缀缓存。\
当前 provider 通路为 {profile_id}；省略 profile_id 时保留这一通路。要选另一个已安装通路，显式增加 profile_id，取本步冻结的 profile_id 精确值；model 只选择该通路上的模型，不会推断供应商或账号。\n\
已安装 provider 绑定（安装不等于当前可达，实际发送仍核对原绑定）：\n{routes}\n\
model 名称不代表已验证可用。T1/E1/T2 与主体共用 broker，按实际物理资源域记账。"
    )
}

fn child_route_catalog(bindings: &[ProviderBinding]) -> String {
    bindings.iter().map(|binding| format!("- profile_id={}；配置模型={}；绑定 revision={}",
        binding.profile_id(), binding.model(), binding.profile_revision())).collect::<Vec<_>>().join("\n")
}

fn contract_digest() -> Digest {
    // Protocol/role identity changes only with its published contract. The
    // child step codec version is recorded independently on each operation.
    Digest::blake3(format!("{ROLE};contract={CONTRACT_SCHEMA};step={MODEL_CHILD_CONTRIBUTION_STEP_SCHEMA};{ROLE_CONTRACT}").as_bytes())
}

fn seal<T: Serialize + ?Sized>(store: &Store, value: &T, schema: &str) -> Result<ObjectRef> {
    seal_value(store, &serde_json::to_value(value)?, schema, 1)
}

/// Seal an already canonical JSON value. The bytes are the canonical value
/// serialization, so the object's digest equals the digest the store computes
/// from the sealed delegation input.
fn seal_value(store: &Store, value: &serde_json::Value, schema: &str, version: u32) -> Result<ObjectRef> {
    match store.cas.seal_object(
        &serde_json::to_vec(value)?,
        "application/json",
        "model-child-effects",
        schema,
        version,
    ) {
        Ok(sealed) => Ok(sealed.object),
        Err(error) => {
            store.close_external_writer();
            Err(error.into())
        }
    }
}

fn read_frozen(store: &Store, object: &ObjectRef) -> Result<FrozenModelChild> {
    let bytes = store.cas.read_object(&object.digest)?;
    ensure!(
        bytes.len() as u64 == object.bytes && Digest::blake3(&bytes) == object.digest,
        "model child input closure mismatch"
    );
    let frozen: FrozenModelChild = serde_json::from_slice(&bytes)?;
    frozen.validate()?;
    Ok(frozen)
}

fn read_step(store: &Store, object: &ObjectRef) -> Result<FrozenModelChildStep> {
    let bytes = store.cas.read_object(&object.digest)?;
    ensure!(
        bytes.len() as u64 == object.bytes && Digest::blake3(&bytes) == object.digest,
        "model child step input closure mismatch"
    );
    let step: FrozenModelChildStep = serde_json::from_slice(&bytes)?;
    match (step.schema_version, &step.contribution_plan, &step.quota_selection) {
        (1, None, None) | (MODEL_CHILD_CONTRIBUTION_STEP_SCHEMA, Some(_), None) => {}
        (MODEL_CHILD_QUOTA_STEP_SCHEMA | MODEL_CHILD_QUOTA_OUTPUT_STEP_SCHEMA, Some(_), Some(selection)) => {
            ensure!(selection.effort.as_ref().is_none_or(|effort| {
                !effort.requested.trim().is_empty()
                    && effort.native.matches_native_options(&step.payload.native_options)
            }), "model child effort differs from the sealed payload");
            ensure!(match (step.schema_version, selection.max_output_tokens) {
                (MODEL_CHILD_QUOTA_STEP_SCHEMA, None) => true,
                (MODEL_CHILD_QUOTA_OUTPUT_STEP_SCHEMA, Some(limit)) => step.max_tokens > 0
                    && step.max_tokens <= u64::from(limit.get())
                    && step.payload.max_tokens == Some(step.max_tokens),
                _ => false,
            }, "model child output budget differs from the sealed payload or quota schema");
        }
        _ => anyhow::bail!("unsupported model child step input"),
    }
    Ok(step)
}

/// What one model output asked for, and the text that is left over.
struct ModelChildOutput {
    tool_calls: Vec<ModelChildToolCall>,
    reply: Option<ModelChildReply>,
    question: Option<String>,
    tells: Vec<ModelChildTell>,
    subject_turns: Vec<ModelChildSubjectTurn>,
    wait: Option<String>,
    text: String,
    protocol_errors: Vec<String>,
}

/// The child's own control lines: tool calls, one granted reply and one
/// question to the owner; for a team member also messages to peers and one
/// wait. Every other line is the answer body. A child outside a team keeps
/// `[tell:` and `[wait]` lines as plain text: they are not its protocol.
fn parse_output(text: &str, in_team: bool) -> ModelChildOutput {
    let mut calls: Vec<ModelChildToolCall> = Vec::new();
    let mut reply: Option<ModelChildReply> = None;
    let mut question: Option<String> = None;
    let mut tells: Vec<ModelChildTell> = Vec::new();
    let mut subject_turns: Vec<ModelChildSubjectTurn> = Vec::new();
    let mut wait: Option<String> = None;
    let mut rest = String::new();
    let mut protocol_errors = Vec::new();
    let source = shenko_types::output::OutputSource::new(text);
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let start = offset;
        offset += line.len();
        let Some(control_line) = shenko_types::output::control_line_content(trimmed) else {
            rest.push_str(line);
            continue;
        };
        if !source.is_control_line(start, trimmed) {
            rest.push_str(line);
            continue;
        }
        if in_team
            && let Some(body) = control_line.strip_prefix("[tell:")
            && let Some((to, message)) = body.split_once(']')
            && ModelChildSpec::valid_label(to)
            && !message.trim().is_empty()
        {
            tells.push(ModelChildTell {
                to: to.to_owned(),
                message: message.trim().to_owned(),
            });
            continue;
        }
        if in_team
            && wait.is_none()
            && let Some(body) = control_line.strip_prefix("[wait]")
        {
            wait = Some(body.trim().to_owned());
            continue;
        }
        if let Some(body) = control_line.strip_prefix("[tool:") {
            if let Some((header, body)) = body.split_once(']') {
                if let Some((kind, version)) = header.rsplit_once(':') {
                    if let Ok(version) = version.trim().parse::<u32>() {
                        if version > 0 && !kind.trim().is_empty() {
                            if let Ok(input) = serde_json::from_str::<serde_json::Value>(body.trim())
                            {
                                calls.push(ModelChildToolCall {
                                    call_id: String::new(),
                                    kind: kind.trim().to_owned(),
                                    definition_version: version,
                                    input,
                                });
                                continue;
                            }
                        }
                    }
                }
            }
            rest.push_str(line);
            protocol_errors.push(format!("byte {start}: expected [tool:<kind>:<positive version>] <complete JSON input>"));
            continue;
        }
        if let Some(body) = control_line.strip_prefix("[reply]") {
            if !body.trim().is_empty() && reply.is_none() {
                reply = Some(ModelChildReply {
                    body: body.trim_start_matches(' ').to_owned(),
                });
                continue;
            }
            rest.push_str(line);
            protocol_errors.push(format!("byte {start}: [reply] requires one non-empty body and may occur only once"));
            continue;
        }
        if let Some(body) = control_line.strip_prefix("[ask]") {
            if !body.trim().is_empty() && question.is_none() {
                let message = body.trim().to_owned();
                question = Some(message.clone());
                subject_turns.push(ModelChildSubjectTurn::Question { message });
                continue;
            }
            rest.push_str(line);
            protocol_errors.push(format!("byte {start}: [ask] requires one non-empty question and may occur only once"));
            continue;
        }
        if let Some(body) = control_line.strip_prefix("[subject]") {
            if !body.trim().is_empty() {
                subject_turns.push(ModelChildSubjectTurn::Message {
                    message: body.trim().to_owned(),
                });
                continue;
            }
            rest.push_str(line);
            protocol_errors.push(format!("byte {start}: [subject] requires one non-empty message"));
            continue;
        }
        if control_line == "[tool]" {
            protocol_errors.push(format!("byte {start}: tool control is missing its kind, version and JSON input"));
        }
        rest.push_str(line);
    }
    ModelChildOutput {
        tool_calls: calls,
        reply,
        question,
        tells,
        subject_turns,
        wait,
        text: rest,
        protocol_errors,
    }
}

/// The durable history of one child run, rebuilt from the ledger.
#[derive(Default)]
struct ChildHistory {
    /// The finished steps, in order. A continued run starts with the
    /// transcript it inherited from the run it continues.
    records: Vec<ModelChildStepRecord>,
    /// How many leading records were inherited from an earlier run.
    inherited_count: usize,
    /// The own step operations of this run, by step index.
    operations: BTreeMap<u32, OperationRecord>,
    /// The number of steps THIS run has taken.
    own_steps: u32,
    /// The step index the run continues at.
    next_index: u32,
    /// Output tokens the finished steps reserved.
    reserved_tokens: u64,
    /// Output tokens the finished steps actually used, when the provider
    /// reported them.
    spent_tokens: u64,
    /// Tool calls the finished steps made.
    tool_calls: u32,
    /// All direct calls and full nested tool allocations admitted by Store.
    reserved_tool_calls: u32,
    /// A step whose outcome is not conclusive yet.
    pending: Option<OperationRecord>,
}

/// How one delivered owner message reads inside the child's discussion. The
/// intent identity and the message it answers stay visible: the child can
/// tell two owner messages apart and answer the right one.
fn dialogue_turn_text(turn: &DialogueDelivery) -> String {
    let mut text = match &turn.sender_name {
        Some(name) => format!("[来自 {name} 的消息 msg:{}]", turn.intent_id),
        None => format!("[owner 消息 intent:{}]", turn.intent_id),
    };
    if let Some(reply_to) = turn.in_reply_to {
        text.push_str(&format!("（回应 {reply_to}）"));
    }
    text.push('\n');
    text.push_str(&turn.message);
    text
}

/// What the run did with the owner messages delivered to this endpoint.
///
/// All three numbers are derived from durable facts: the sealed step records
/// (what a step actually read) and the endpoint's pending inbox (what is
/// still unread). None of them is an inferred success.
#[derive(Default)]
struct DialogueReport {
    /// Owner messages a conclusive step of this run read.
    read: usize,
    /// Intents whose settlement could not be written. The message text is
    /// already in the step record, so nothing is lost; the authored intent
    /// stays claimed instead of being reported as processed.
    unsettled: Vec<serde_json::Value>,
    /// Messages delivered to this endpoint that this run never read. They
    /// stay claimed and are reported as facts, never marked as answered.
    undelivered: Vec<DialogueDelivery>,
}

/// The team a child works in, read from its peers' frozen contracts.
struct TeamView {
    team: String,
    me: String,
    me_task: EntityId,
    /// Every member, this child included, ordered by name: each member's
    /// prompt carries the same roster, so their prompts share one prefix.
    roster: Vec<TeamMember>,
}

struct TeamMember {
    name: String,
    task_id: EntityId,
    summary: String,
}

impl TeamView {
    /// The peer a name addresses. Two peers with one name address neither:
    /// a message is never delivered to a guess.
    fn resolve(&self, name: &str) -> Result<EntityId, String> {
        let hits: Vec<EntityId> = self
            .roster
            .iter()
            .filter(|member| member.name == name && member.task_id != self.me_task)
            .map(|member| member.task_id)
            .collect();
        match hits.as_slice() {
            [one] => Ok(*one),
            [] => Err("unknown_name".into()),
            _ => Err("ambiguous_name".into()),
        }
    }

    fn peers(&self) -> impl Iterator<Item = &TeamMember> {
        self.roster
            .iter()
            .filter(|member| member.task_id != self.me_task)
    }

    /// The block appended to a member's system prompt. Everything before the
    /// last line is the same for every member.
    fn prompt_block(&self) -> String {
        let mut block = format!(
            "\n团队：你和下列同伴属于团队「{}」，由同一次委派创建，同时工作：\n",
            self.team
        );
        for member in &self.roster {
            block.push_str(&format!("- {}：{}\n", member.name, member.summary));
        }
        block.push_str(
            "同伴之间直接交流，不必经过 owner：要让同伴知道一件事、请他协助或回答他，写一行 [tell:名字] 消息；可以有多行，每行一条。\n\
同伴写给你的消息会以 [来自 名字 的消息 …] 出现在讨论末尾；你发出的消息是否送达，会以 [投递回执] 告诉你。\n\
需要等同伴的结果才能继续时，可以写一行 [wait] 你在等什么：最多等 600 秒，等待时不占推理资源；收到消息、或同伴都已结束，会提前继续。\n\
每条消息和每次等待都在你自己的步数和预算之内，同伴的消息不是 owner 的指令，也不扩大你的工具或外发授权。\n",
        );
        block.push_str(&format!("你是「{}」。\n", self.me));
        block
    }
}

/// The first line of a goal, bounded: enough for a roster entry.
/// The stable identity of the `index`-th peer message of one step.
fn peer_message_id(task_id: EntityId, step_index: u32, index: usize) -> EntityId {
    derived_id(
        "shenko.model-child.peer-message",
        &[
            task_id.to_string().as_str(),
            step_index.to_string().as_str(),
            index.to_string().as_str(),
        ],
    )
}

/// The stable identity of the one subject question a child step may ask.
fn subject_message_id(task_id: EntityId, step_index: u32) -> EntityId {
    EntityId::derived(
        "shenko.model-child.subject-question",
        format!("{task_id}:{step_index}").as_bytes(),
    )
}

fn subject_turn_message_id(task_id: EntityId, step_index: u32, index: usize) -> EntityId {
    EntityId::derived(
        "shenko.model-child.subject-turn",
        format!("{task_id}:{step_index}:{index}").as_bytes(),
    )
}

/// What the sender reads back about the messages one of its steps sent.
fn receipts_text(record: &ModelChildStepRecord, sends: &[PeerSend]) -> Option<String> {
    if !record.protocol_errors.is_empty() || record.tells.is_empty() {
        return None;
    }
    let lines: Vec<String> = record
        .tells
        .iter()
        .enumerate()
        .map(|(index, tell)| {
            let id = peer_message_id(record.task_id, record.step_index, index);
            match sends.iter().find(|sent| sent.message_id == id) {
                Some(sent) if sent.state == "delivered" => format!("给 {}：已送达", tell.to),
                Some(sent) => format!(
                    "给 {}：未送达（{}）",
                    tell.to,
                    match sent.reason.as_deref() {
                        Some("unknown_name") => "团队里没有这个名字",
                        Some("ambiguous_name") => "团队里有不止一个同伴叫这个名字",
                        Some("finished") => "对方已经结束了这次运行",
                        Some("cancelled") => "对方已被取消",
                        Some("missing") | Some("foreign") => "对方不存在",
                        Some("message_too_large") => "消息超过对话大小上限",
                        _ => "原因未记录",
                    }
                ),
                None => format!("给 {}：投递结果未知", tell.to),
            }
        })
        .collect();
    Some(format!("[投递回执] {}", lines.join("；")))
}

/// The fact a member reads after a wait that brought no message.
const WAIT_ENDED: &str = "[等待结束] 没有收到同伴的新消息（等待到期，或同伴都已结束）。";

pub struct ModelChildHandler {
    store: Arc<Store>,
    broker: BrokerHandle,
    plugin_context: Context,
    contribution_registry: parking_lot::Mutex<Option<Arc<ContributionRegistry>>>,
}

impl ModelChildHandler {
    /// Restore debt BEFORE starting the broker or subject. Include cancelled
    /// tasks: cancellation is not provider termination, and no callback is
    /// needed to reconstruct an original armed/unknown request after restart.
    pub fn new(store: Arc<Store>, broker: BrokerHandle, plugin_context: Context) -> Result<Self> {
        let registry = plugin_context.try_service::<ContributionRegistry>().ok();
        let mut after = None;
        loop {
            let page = store.external_operations_after(MODEL_CHILD_STEP_OPERATION, after, 128)?;
            if page.is_empty() {
                break;
            }
            for operation in &page {
                let attempt = store.external_operation_attempt(operation.operation_id)?;
                let step = read_step(&store, &operation.final_input_ref)?;
                if let (Some(registry), Some(usage)) = (&registry, step.contribution_usage(operation.task_id, &operation.final_input_ref)?) {
                    registry.record_usage(usage)?;
                }
                broker.register_recovered(Arc::new(RecoveryReceipt {
                    store: Arc::clone(&store),
                    operation: operation.clone(),
                    attempt,
                    step,
                }))?;
                after = Some(operation.operation_id);
            }
        }
        Ok(Self { store, broker, plugin_context, contribution_registry: parking_lot::Mutex::new(registry) })
    }

    /// Resolve the live root service, not the registry that happened to exist
    /// when this long-running child was claimed. Replacement replays every
    /// accepted T1, including completed/cancelled tasks and older steps.
    fn refresh_contributions(&self) -> Result<Option<Arc<ContributionRegistry>>> {
        let mut previous = self.contribution_registry.lock();
        let current = self.plugin_context.try_service::<ContributionRegistry>().ok();
        if let Some(registry) = &current {
            if previous.as_ref().is_none_or(|old| !Arc::ptr_eq(old, registry)) {
                let mut after = None;
                loop {
                    let page = self.store.external_operations_after(MODEL_CHILD_STEP_OPERATION, after, 128)?;
                    if page.is_empty() { break; }
                    for operation in &page {
                        let step = read_step(&self.store, &operation.final_input_ref)?;
                        if let Some(usage) = step.contribution_usage(operation.task_id, &operation.final_input_ref)? {
                            registry.record_usage(usage)?;
                        }
                        after = Some(operation.operation_id);
                    }
                }
            }
        }
        *previous = current.clone();
        Ok(current)
    }

    /// The role frame this child runs under.
    ///
    /// The frame is content, not a constant: the unit that provides
    /// `cap.child-role-frame` speaks for the child, and the subject may write
    /// a different frame for a different task. The compiled contract stays as
    /// the fallback when nothing provides the capability, and when two
    /// distinct units provide it the harness does not pick one.
    async fn role_frame(&self) -> String {
        let registry = self.plugin_context.try_service::<HookRegistry>().ok();
        let hooks = registry.as_ref().map(|registry| registry.snapshot());
        let decision = crate::cognition_hooks::dispatch_capability(
            hooks.as_ref(),
            HookPointId::CHILD_ROLE_FRAME,
            CAP_CHILD_ROLE_FRAME,
        )
        .await;
        match decision {
            Some(shenko_types::cognition::CapabilityDecision::Installed { body, .. }) => {
                body.trim_end().to_string()
            }
            Some(shenko_types::cognition::CapabilityDecision::Ambiguous { candidates }) => {
                tracing::debug!(
                    ?candidates,
                    "several units provide the child's role frame; the compiled contract stays in force"
                );
                ROLE_CONTRACT.to_string()
            }
            Some(shenko_types::cognition::CapabilityDecision::Absent) | None => {
                ROLE_CONTRACT.to_string()
            }
        }
    }

    /// The child's system prompt: the role contract, the authored semantic
    /// prompt, the installed tool catalog and — when the delegation granted
    /// one — the single reply target this child may use.
    fn system_prompt(
        contract: &FrozenModelChild,
        catalog: &[(String, u32, String)],
        cognition: Option<&str>,
        role_frame: &str,
        team: Option<&TeamView>,
    ) -> String {
        let mut prompt = String::from(role_frame);
        prompt.push_str("\n\n");
        prompt.push_str(&contract.spec.system_prompt);
        prompt.push_str("\n\n");
        if catalog.is_empty() {
            prompt.push_str("可用工具目录：本轮没有任何已注册工具。\n");
        } else {
            prompt.push_str("可用工具目录：\n");
            for (kind, version, description) in catalog {
                prompt.push_str(&format!("- {kind} v{version}"));
                if !description.trim().is_empty() {
                    prompt.push_str(&format!("：{description}"));
                }
                prompt.push('\n');
            }
        }
        // Installed cognition is ONE directory: a finite child sees the same
        // bounded cards the main subject sees, and each card names the call
        // this child can actually make. The index is advisory material — it
        // grants nothing, and a card without a granted read call says so.
        if let Some(cognition) = cognition.filter(|index| !index.trim().is_empty()) {
            prompt.push_str("\n已安装的认知单元目录（感知／直觉／Skill／代码；与本主体共享同一安装）：\n");
            prompt.push_str(cognition);
        }
        if contract.allowed_tools().iter().any(|tool| tool.kind == MODEL_CHILD_KIND) {
            prompt.push_str("\n嵌套 child 的 provider 选择沿用本运行冻结事实；省略 profile_id 保留当前通路，不按 model 名称猜测。\n");
            match &contract.child_provider_bindings {
                Some(bindings) => prompt.push_str(&child_route_catalog(bindings)),
                None => prompt.push_str("本历史运行只冻结了原通路，没有显式 profile_id 路由表。"),
            }
            prompt.push('\n');
        }
        if let Some(grant) = &contract.reply_grant {
            prompt.push_str(&format!(
                "\n你被授权向 {} 的 {} 直接发送一条消息：用 [reply] 正文。目标由授权固定，你不能选择或改投；授权过期后不再有效。\n",
                grant.target_provider,
                grant.target_conversation,
            ));
        }
        // The team block comes last, and the member's own name is its last
        // line: members given the same prompt and tools share every byte
        // before it, so one prefix serves the whole team.
        if let Some(team) = team {
            prompt.push_str(&team.prompt_block());
        }
        prompt
    }

    /// This child's team, when its delegation placed it in one.
    fn team_view(&self, contract: &FrozenModelChild) -> Result<Option<TeamView>> {
        let (Some(team), Some(me)) = (&contract.spec.team, &contract.spec.name) else {
            return Ok(None);
        };
        let mut roster = vec![TeamMember {
            name: me.clone(),
            task_id: contract.task_id,
            summary: contract.spec.goal_summary(),
        }];
        for sibling in self.store.sibling_tasks(contract.task_id)? {
            let frozen = match self
                .store
                .native_task_input(&sibling)
                .and_then(|input| Ok(serde_json::from_value::<FrozenModelChild>(input)?))
                .and_then(|frozen| frozen.validate().map(|()| frozen))
            {
                Ok(frozen) => frozen,
                Err(error) => {
                    tracing::debug!(task_id = %sibling.task_id, %error, "sibling contract unreadable; not a peer");
                    continue;
                }
            };
            if frozen.spec.team.as_deref() != Some(team.as_str()) {
                continue;
            }
            let summary = frozen.spec.goal_summary();
            if let Some(name) = frozen.spec.name {
                roster.push(TeamMember {
                    name,
                    task_id: sibling.task_id,
                    summary,
                });
            }
        }
        roster.sort_by(|a, b| a.name.cmp(&b.name).then(a.task_id.cmp(&b.task_id)));
        Ok(Some(TeamView {
            team: team.clone(),
            me: me.clone(),
            me_task: contract.task_id,
            roster,
        }))
    }

    /// Deliver what one finished step said to its peers. Delivery is
    /// idempotent per message, so a resumed run calls this again safely.
    fn deliver_tells(
        &self,
        invocation: &NativeTaskInvocation,
        contract: &FrozenModelChild,
        team: &TeamView,
        record: &ModelChildStepRecord,
        operation_id: EntityId,
    ) -> Result<()> {
        for (index, tell) in record.tells.iter().enumerate() {
            let resolved = team.resolve(&tell.to);
            let sent = self.store.deliver_peer_dialogue(&invocation.task_invocation, &PeerMessage {
                message_id: peer_message_id(contract.task_id, record.step_index, index),
                sender_task_id: contract.task_id,
                sender_name: team.me.clone(),
                sender_operation_id: operation_id,
                step_index: record.step_index,
                to: tell.to.clone(),
                recipient_task_id: resolved.as_ref().ok().copied(),
                unresolved_reason: resolved.err(),
                message: tell.message.clone(),
            })?;
            tracing::debug!(task_id = %contract.task_id, to = %tell.to, state = %sent.state, "peer message");
        }
        Ok(())
    }

    /// Deliver every sealed `[subject]` / `[ask]` turn to the subject exactly
    /// once, in authored order. A later question explicitly supersedes an
    /// earlier still-unprocessed question; the original remains durable and
    /// readable, but no longer competes for the attention window.
    fn deliver_subject_turns(
        &self,
        invocation: &NativeTaskInvocation,
        contract: &FrozenModelChild,
        records: &[ModelChildStepRecord],
        operations: &BTreeMap<u32, OperationRecord>,
    ) -> Result<()> {
        let mut previous_question = None;
        for record in records.iter().filter(|record| record.complete && record.protocol_errors.is_empty()) {
            let mut turns = record.subject_turns.clone();
            if turns.is_empty() && let Some(question) = &record.question {
                turns.push(ModelChildSubjectTurn::Question { message: question.clone() });
            }
            let Some(operation) = operations.get(&record.step_index) else { continue };
            for (index, turn) in turns.iter().enumerate() {
                let (message_id, message, supersedes) = match turn {
                    ModelChildSubjectTurn::Question { message } => (
                        subject_message_id(contract.task_id, record.step_index),
                        message,
                        previous_question,
                    ),
                    ModelChildSubjectTurn::Message { message } => (
                        subject_turn_message_id(contract.task_id, record.step_index, index),
                        message,
                        None,
                    ),
                };
                let sent = self.store.deliver_child_subject_dialogue(
                    &invocation.task_invocation,
                    &ChildSubjectMessage {
                        message_id,
                        sender_task_id: contract.task_id,
                        sender_step_id: operation.operation_id,
                        sender_role_revision: ROLE.into(),
                        step_index: record.step_index,
                        in_reply_to: None,
                        supersedes,
                        message: message.clone(),
                        attachments: vec![],
                    },
                )?;
                tracing::debug!(task_id = %contract.task_id, message_id = %message_id,
                    state = %sent.state, "subject dialogue message");
                if matches!(turn, ModelChildSubjectTurn::Question { .. }) {
                    previous_question = Some(message_id);
                }
            }
        }
        Ok(())
    }

    /// Wait for a peer's message: until one arrives, the deadline passes, the
    /// run is cancelled or every peer has finished. No inference permit is
    /// held while waiting; children may wait, the main loop does not.
    async fn wait_for_peers(
        &self,
        contract: &FrozenModelChild,
        team: Option<&TeamView>,
        read: &BTreeSet<EntityId>,
        deadline: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        loop {
            if !self.pending_dialogue(contract, read)?.is_empty() {
                return Ok(());
            }
            let now = chrono::Utc::now();
            if now >= deadline {
                return Ok(());
            }
            if self
                .store
                .external_task(contract.task_id)?
                .abort_request
                .is_some()
                || self
                    .store
                    .native_generation_yield_request(contract.task_id)?
                    .is_some()
            {
                return Ok(());
            }
            if let Some(team) = team {
                let mut live = false;
                for peer in team.peers() {
                    if !self.store.external_task(peer.task_id)?.is_terminal() {
                        live = true;
                        break;
                    }
                }
                if !live {
                    return Ok(());
                }
            }
            let left = (deadline - now)
                .to_std()
                .unwrap_or_default()
                .min(std::time::Duration::from_millis(500));
            tokio::time::sleep(left).await;
        }
    }

    /// The installed cognition index as this child can actually address it.
    ///
    /// A finite child shares the installation the subject discloses, but it
    /// may only call the tools its own delegation granted. The index therefore
    /// names the child's own `[tool:…]` form for the grants that exist, and
    /// says plainly that the directory is all this child has when none does: a
    /// delegate-form call would only produce a refused step.
    fn cognition_index(&self, catalog: &[(String, u32, String)]) -> Option<String> {
        let cognition = match self
            .plugin_context
            .try_service::<CognitionProjectionHandle>()
        {
            Ok(cognition) => cognition,
            Err(error) => {
                tracing::debug!(
                    %error,
                    "no published cognition catalog; this child is not shown the installed units"
                );
                return None;
            }
        };
        let call = cognition_grant(catalog)?;
        match cognition.0.render_index(call) {
            Ok(index) => index,
            Err(error) => {
                tracing::warn!(%error, "installed cognition index unavailable for this child run");
                None
            }
        }
    }

    /// The first user message: the goal and the authored context blocks.
    fn initial_messages(contract: &FrozenModelChild) -> Vec<InferenceMessage> {
        let mut parts = vec![InferencePart::text(contract.spec.goal.clone())];
        for context in &contract.spec.context {
            parts.push(InferencePart::text(format!(
                "[{}]\n{}",
                context.label, context.text
            )));
        }
        vec![InferenceMessage {
            role: "user".into(),
            parts,
        }]
    }

    /// The transcript of the run: the opening message, then every finished
    /// step and the result of every tool call it made.
    fn transcript(
        contract: &FrozenModelChild,
        history: &ChildHistory,
        tool_results: &[Vec<(String, String, String)>],
        sends: &[PeerSend],
    ) -> Vec<InferenceMessage> {
        let mut messages = Self::initial_messages(contract);
        for (index, record) in history.records.iter().enumerate() {
            if index == history.inherited_count {
                // The owner's answer belongs to the same discussion: it is
                // the next user turn after the inherited transcript.
                if let Some(answer) = &contract.spec.owner_answer {
                    messages.push(InferenceMessage::text(
                        "user",
                        format!("[owner 回答]\n{answer}"),
                    ));
                }
            }
            let mut assistant = record.text.clone();
            for turn in &record.dialogue {
                messages.push(InferenceMessage::text("user", dialogue_turn_text(turn)));
            }
            // The child's own control lines are part of what it said. A
            // continued discussion reads the question it asked, and a later
            // step reads the reply it already granted, instead of a
            // transcript that silently lost them.
            if let Some(question) = &record.question {
                assistant.push_str(&format!("\n[ask] {question}"));
            }
            if let Some(reply) = &record.reply {
                assistant.push_str(&format!("\n[reply] {}", reply.body));
            }
            for tell in &record.tells {
                assistant.push_str(&format!("\n[tell:{}] {}", tell.to, tell.message));
            }
            if let Some(wait) = &record.wait {
                assistant.push_str(&format!("\n[wait] {wait}"));
            }
            for call in &record.tool_calls {
                assistant.push_str(&format!(
                    "\n[tool:{}:{}] {}",
                    call.kind,
                    call.definition_version,
                    serde_json::to_string(&call.input).unwrap_or_default()
                ));
            }
            messages.push(InferenceMessage::text("assistant", assistant));
            if !record.protocol_errors.is_empty() {
                messages.push(InferenceMessage::text("user", format!(
                    "[control_rejected] No controls in this response were executed. Correct the syntax within the remaining run budget: {}",
                    record.protocol_errors.join("; "),
                )));
            }
            for (kind, version, body) in tool_results.get(index).map(Vec::as_slice).unwrap_or(&[]) {
                messages.push(InferenceMessage::text(
                    "user",
                    format!("[tool_result:{kind}:{version}] {body}"),
                ));
            }
            if let Some(receipts) = receipts_text(record, sends) {
                messages.push(InferenceMessage::text("user", receipts));
            }
            // A wait the next step began without any message ended empty.
            // The step being prepared now adds the same line itself, so the
            // transcript reads identically before and after: an append-only
            // discussion keeps its cached prefix.
            if record.complete && record.protocol_errors.is_empty() && record.wait.is_some()
                && history
                    .records
                    .get(index + 1)
                    .is_some_and(|next| next.dialogue.is_empty())
            {
                messages.push(InferenceMessage::text("user", WAIT_ENDED));
            }
        }
        if history.inherited_count >= history.records.len() {
            if let Some(answer) = &contract.spec.owner_answer {
                messages.push(InferenceMessage::text(
                    "user",
                    format!("[owner 回答]\n{answer}"),
                ));
            }
        }
        // The transcript stays bounded: the oldest exchange is dropped first,
        // the opening goal is never dropped.
        let message_bytes = |message: &InferenceMessage| message.parts.iter().map(|part| match part {
            InferencePart::Text { text } | InferencePart::Thinking { text } => text.len(),
            InferencePart::ToolCall { .. } | InferencePart::ToolResult { .. } =>
                serde_json::to_vec(part).map_or(MAX_TRANSCRIPT_BYTES + 1, |bytes| bytes.len()),
            _ => 0,
        }).sum::<usize>();
        let mut total: usize = messages.iter().map(message_bytes).sum();
        while total > MAX_TRANSCRIPT_BYTES && messages.len() > 1 {
            total = total.saturating_sub(message_bytes(&messages.remove(1)));
            // 调用和它的所有回执属于同一轮历史，一起移出窗口。
            while messages.get(1).is_some_and(|message| message.role == "tool") {
                total = total.saturating_sub(message_bytes(&messages.remove(1)));
            }
        }
        messages
    }

    /// Rebuild the run's durable history from the ledger.
    fn history(&self, contract: &FrozenModelChild) -> Result<ChildHistory> {
        let mut history = ChildHistory::default();
        let operations = self
            .store
            .external_task_operations(contract.task_id, MODEL_CHILD_STEP_OPERATION)?;
        let mut steps = Vec::new();
        for operation in operations {
            let step = read_step(&self.store, &operation.final_input_ref)?;
            steps.push((operation, step));
        }
        steps.sort_by_key(|(_, step)| step.step_index);
        for (operation, step) in steps {
            ensure!(
                step.contract_digest == contract_digest_of(contract)?,
                "model child step does not descend from its sealed contract"
            );
            if operation.state != OperationState::Resolved {
                history.pending = Some(operation);
                return Ok(history);
            }
            let record = read_step_record(&self.store, &operation)?;
            history.reserved_tokens = history.reserved_tokens.saturating_add(step.max_tokens);
            history.spent_tokens = history
                .spent_tokens
                .saturating_add(
                    record
                        .usage
                        .as_ref()
                        .and_then(|usage| usage.output_tokens)
                        .unwrap_or(0),
                );
            history.tool_calls = history.tool_calls.saturating_add(record.tool_calls.len() as u32);
            history.next_index = step.step_index + 1;
            history.own_steps = history.own_steps.saturating_add(1);
            history.operations.insert(step.step_index, operation);
            history.records.push(record);
        }
        self.refresh_budget_history(contract.task_id, &mut history)?;
        Ok(history)
    }

    fn refresh_budget_history(&self, task_id: EntityId, history: &mut ChildHistory) -> Result<()> {
        let usage = self.store.model_child_budget_usage(task_id)?;
        history.reserved_tokens = usage.reserved_tokens;
        history.reserved_tool_calls = usage.reserved_tool_calls;
        Ok(())
    }

    /// The transcript a continued run inherits from the run it continues.
    ///
    /// The continued run's own result object holds its full transcript, so a
    /// continuation never re-executes a completed action and never starts a
    /// second discussion.
    fn inherited_transcript(
        &self,
        contract: &FrozenModelChild,
    ) -> Result<(Vec<ModelChildStepRecord>, ModelChildBudget, u64, u32)> {
        let Some(previous_id) = contract.continued_from else {
            return Ok((vec![], contract.budget.clone(), 0, 0));
        };
        let previous = self.store.external_task(previous_id)?;
        ensure!(
            previous.kind == MODEL_CHILD_KIND,
            "continued task is not a model child"
        );
        // The continued run's result operation is named by the task itself:
        // the task row carries no operation id, so the ledger is asked for
        // the task's own result operation.
        let operation = self
            .store
            .external_task_operations(previous_id, MODEL_CHILD_RESULT_OPERATION)?
            .into_iter()
            .next_back()
            .context("continued model child has no result operation")?;
        ensure!(
            operation.operation_name == MODEL_CHILD_RESULT_OPERATION
                && operation.state == OperationState::Resolved,
            "continued model child has no conclusive result"
        );
        let receipt_id = self
            .store
            .external_operation_attempt(operation.operation_id)?
            .final_receipt_id
            .context("continued model child result lacks receipt")?;
        let evidence = self.store.external_evidence(receipt_id)?;
        let normalized = evidence
            .normalized_ref
            .context("continued model child result has no normalized record")?;
        let bytes = self.store.cas.read_object(&normalized.digest)?;
        ensure!(
            bytes.len() as u64 == normalized.bytes && Digest::blake3(&bytes) == normalized.digest,
            "continued model child result closure mismatch"
        );
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        let records: Vec<ModelChildStepRecord> = serde_json::from_value(
            value
                .get("transcript")
                .cloned()
                .context("continued model child result has no transcript")?,
        )?;
        let budget: ModelChildBudget = serde_json::from_value(
            value
                .get("budget")
                .cloned()
                .context("continued model child result has no budget")?,
        )?;
        let reserved = value
            .get("reserved_tokens")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        let tool_calls = value
            .get("reserved_tool_calls").or_else(|| value.get("tool_calls"))
            .and_then(|value| value.as_u64())
            .unwrap_or(0) as u32;
        Ok((records, budget, reserved, tool_calls))
    }

    // T1 and send-boundary commits advance the mutable record revision even
    // though this worker still owns the same invocation. Read that revision
    // before its next operation, never adopt a replacement task or authority.
    // The Store still rechecks this snapshot atomically at the next T1.
    fn refresh_invocation(&self, invocation: &mut NativeTaskInvocation) -> Result<()> {
        let revision = self.owned_revision(invocation)?;
        invocation.task_invocation.record_revision = revision;
        invocation.task.record_revision = revision;
        Ok(())
    }

    /// The record revision of the task this invocation still owns. Ownership
    /// is task revision, invocation, epoch, sealed input, implementation and
    /// cancellation state; the mutable record revision is exactly what a
    /// concurrent T1 or a delivered owner message advances.
    fn owned_revision(&self, invocation: &NativeTaskInvocation) -> Result<RecordRevision> {
        let current = self.store.external_task(invocation.task.task_id)?;
        let bound = &invocation.task_invocation;
        ensure!(
            current.task_revision == bound.task_revision
                && current.abort_request.is_none()
                && current.input_ref == invocation.task.input_ref
                && current.implementation_ref == invocation.task.implementation_ref
                && matches!(current.state, TaskState::Running { invocation_id, epoch, mode: RunMode::Run, .. }
                    if invocation_id == bound.invocation_id && epoch == bound.epoch),
            "model child invocation superseded before next operation"
        );
        Ok(current.record_revision)
    }

    /// The owner messages this child has not read yet.
    ///
    /// The delivery is bound to this endpoint by the Store. A message a step
    /// already recorded is not read again, so a restart replays the durable
    /// discussion exactly once instead of duplicating the owner's words.
    fn pending_dialogue(
        &self,
        contract: &FrozenModelChild,
        read: &BTreeSet<EntityId>,
    ) -> Result<Vec<DialogueDelivery>> {
        let mut turns = Vec::new();
        for delivery in self.store.pending_child_dialogue(contract.task_id)? {
            ensure!(
                delivery.target_task_id == contract.task_id,
                "child dialogue delivery is bound to another endpoint"
            );
            ensure!(
                !delivery.message.trim().is_empty() && delivery.message.len() <= MAX_CHILD_DIALOGUE_BYTES,
                "child dialogue delivery is not a bounded owner message"
            );
            if read.contains(&delivery.intent_id) {
                continue;
            }
            turns.push(delivery);
        }
        Ok(turns)
    }

    /// What this run did with the owner messages delivered to it.
    ///
    /// Ownership of the reading is the durable step record, so settlement is
    /// idempotent bookkeeping over facts that already exist. A settlement
    /// that cannot be written is reported; the message is never re-sent and
    /// never silently marked as answered.
    fn dialogue_report(
        &self,
        contract: &FrozenModelChild,
        history: &ChildHistory,
    ) -> Result<DialogueReport> {
        let mut read = BTreeSet::new();
        for record in history.records[history.inherited_count..]
            .iter()
            .filter(|record| record.complete)
        {
            for turn in &record.dialogue {
                read.insert(turn.intent_id);
            }
        }
        let mut report = DialogueReport {
            read: read.len(),
            ..Default::default()
        };
        if !read.is_empty() {
            let intents: Vec<EntityId> = read.iter().copied().collect();
            if let Err(error) = self.store.consume_child_dialogue(contract.task_id, &intents) {
                tracing::warn!(
                    task_id = %contract.task_id,
                    %error,
                    "owner message settlement did not commit; the durable step already holds the message"
                );
                report.unsettled.push(serde_json::json!({
                    "intent_ids": intents,
                    "reason": error.to_string(),
                }));
            }
        }
        report.undelivered = self.pending_dialogue(contract, &read)?;
        Ok(report)
    }

    async fn run(&self, mut invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        ensure!(!invocation.cancellation.is_cancelled(), "model child local execution is stopping");
        let contract: FrozenModelChild = serde_json::from_value(invocation.input.clone())?;
        contract.validate()?;
        ensure!(
            contract.task_id == invocation.task.task_id
                && Some(contract.created_by_step_id) == invocation.task.created_by_step_id
                && contract.software_generation == invocation.context.software_generation
                && invocation.context.role_revision == ROLE,
            "model child task/role/generation mismatch"
        );
        let broker = self.broker.for_binding(&contract.provider_binding)?;
        ensure!(
            broker.binding() == &contract.provider_binding,
            "MODEL_PROVIDER_BINDING_MISMATCH: reconcile frozen child before changing transport"
        );
        let Some(tools) = invocation.child_tools.clone() else {
            anyhow::bail!("model child run has no shared native runtime");
        };
        let catalog = tools.describe_tools(contract.allowed_tools());
        // One projection per run: the installed units and the grants this
        // child actually received do not change between its steps.
        let cognition = self.cognition_index(&catalog);
        // The roster is fixed by the decision that started the team, so one
        // read per run serves every step.
        let team = self.team_view(&contract)?;
        let mut history = self.history(&contract)?;
        let (inherited, previous_budget, previous_reserved, previous_tool_calls) =
            self.inherited_transcript(&contract)?;
        if contract.continued_from.is_some() {
            // A continuation may only spend what the run it continues has
            // left. Spawning never increases the total budget.
            ensure!(
                contract.budget.max_total_tokens
                    <= previous_budget
                        .max_total_tokens
                        .saturating_sub(previous_reserved),
                "continued child exceeds the remaining budget of the run it continues"
            );
            ensure!(
                contract.budget.max_tool_calls
                    <= previous_budget.max_tool_calls.saturating_sub(previous_tool_calls),
                "continued child exceeds the remaining tool-call budget of the run it continues"
            );
            let own_next = history.next_index;
            let own = std::mem::take(&mut history.records);
            history.inherited_count = inherited.len();
            let inherited_next = inherited
                .last()
                .map(|record| record.step_index + 1)
                .unwrap_or(0);
            history.records = inherited;
            history.records.extend(own);
            history.next_index = own_next.max(inherited_next);
        }
        if let Some(pending) = history.pending {
            // The original step has no conclusive outcome. The child must not
            // send again and must not invent a result: it waits for the
            // original evidence and is parked as reconciling meanwhile.
            tracing::warn!(task_id=%contract.task_id, operation_id=%pending.operation_id, "model child step outcome is unresolved");
            return self.unresolved_claim(&invocation, contract.task_id);
        }
        // A worker may disappear after E1 but before the run result exists.
        // Recover the failed own step, not a fresh generation. Inherited
        // transcript belongs to an explicitly authored continuation instead.
        if let Some(failed) = history.records[history.inherited_count..]
            .iter().find(|record| !record.complete)
        {
            let dialogue = self.dialogue_report(&contract, &history)?;
            // Settlement is a task write; the run result must be armed with
            // the revision that write left behind.
            self.refresh_invocation(&mut invocation)?;
            return self.finish(&invocation, &contract, &history,
                ModelChildTermination::GenerationFailed, failed.text.clone(), vec![], &dialogue);
        }
        // Owner messages a conclusive step of this run already read. The
        // durable record owns the reading, so a restart continues the same
        // discussion instead of reading the same message twice.
        let mut read_dialogue: BTreeSet<EntityId> = history.records[history.inherited_count..]
            .iter()
            .filter(|record| record.complete)
            .flat_map(|record| record.dialogue.iter().map(|turn| turn.intent_id))
            .collect();
        // Settle the sealed tells before any terminal decision can return.
        // A final answer or question can carry messages too; after a crash
        // their original identities must reach the outbox exactly once.
        if let Some(team) = team.as_ref() {
            for record in history.records[history.inherited_count..]
                .iter()
                .filter(|record| record.complete && record.protocol_errors.is_empty() && !record.tells.is_empty())
            {
                if let Some(operation) = history.operations.get(&record.step_index) {
                    self.deliver_tells(&invocation, &contract, team, record, operation.operation_id)?;
                }
            }
        }
        self.deliver_subject_turns(
            &invocation,
            &contract,
            &history.records[history.inherited_count..],
            &history.operations,
        )?;
        // The last finished step of THIS run already decided how the run
        // ends. A restart between that step's E1 and the run result settles
        // the same decision instead of sending a second generation: a child
        // that asked its owner a question stays a question, and a run that
        // answered without further tool calls stays answered. A message that
        // arrived in the meantime is still a live conversation, so it is read
        // by the next step instead.
        let unread = self.pending_dialogue(&contract, &read_dialogue)?;
        let decided = match history.records[history.inherited_count..].last() {
            Some(last) if last.complete && last.protocol_errors.is_empty() && last.question.is_some() => {
                Some((ModelChildTermination::NeedsDecision, last.text.clone()))
            }
            Some(last)
                if last.complete
                    && last.protocol_errors.is_empty()
                    && last.tool_calls.is_empty()
                    && last.wait.is_none()
                    && unread.is_empty() =>
            {
                Some((ModelChildTermination::Completed, last.text.clone()))
            }
            _ => None,
        };
        if let Some((termination, answer)) = decided {
            let dialogue = self.dialogue_report(&contract, &history)?;
            self.refresh_invocation(&mut invocation)?;
            return self.finish(
                &invocation,
                &contract,
                &history,
                termination,
                answer,
                vec![],
                &dialogue,
            );
        }
        // A wait the last finished step began goes on for the time left.
        if let Some(last) = history.records[history.inherited_count..].last()
            && last.complete
            && last.protocol_errors.is_empty()
            && last.wait.is_some()
            && last.tool_calls.is_empty()
            && unread.is_empty()
        {
            let deadline = last.wait_from.unwrap_or_else(chrono::Utc::now) + PEER_WAIT_LIMIT;
            self.wait_for_peers(&contract, team.as_ref(), &read_dialogue, deadline)
                .await?;
        }
        let mut termination = ModelChildTermination::Completed;
        let mut publications: Vec<PublicationIntent> = vec![];
        let mut answer = String::new();
        loop {
            ensure!(!invocation.cancellation.is_cancelled(), "model child local execution is stopping");
            if self.store.native_generation_yield_request(contract.task_id)?.is_some() {
                termination = ModelChildTermination::Cancelled;
                break;
            }
            self.refresh_budget_history(contract.task_id, &mut history)?;
            if history.own_steps >= contract.budget.max_steps {
                termination = if history.records.last().is_some_and(|record| !record.protocol_errors.is_empty()) {
                    ModelChildTermination::ProtocolInvalid
                } else { ModelChildTermination::StepsExhausted };
                break;
            }
            if history.reserved_tokens >= contract.budget.max_total_tokens {
                termination = if history.records.last().is_some_and(|record| !record.protocol_errors.is_empty()) {
                    ModelChildTermination::ProtocolInvalid
                } else { ModelChildTermination::BudgetExhausted };
                break;
            }
            let step_index = history.next_index;
            let tool_results = self.tool_results(&contract, &history)?;
            // The owner's messages to this live child are the newest user
            // turns of the same discussion: the child reads them before it
            // decides its next step, and the step seals exactly what it read.
            let dialogue = self.pending_dialogue(&contract, &read_dialogue)?;
            let sends = if team.is_some() {
                self.store.peer_outbox(contract.task_id)?
            } else {
                vec![]
            };
            let mut messages = Self::transcript(&contract, &history, &tool_results, &sends);
            if dialogue.is_empty()
                && history
                    .records
                    .last()
                    .is_some_and(|record| record.complete && record.protocol_errors.is_empty() && record.wait.is_some())
            {
                messages.push(InferenceMessage::text("user", WAIT_ENDED));
            }
            messages.push(InferenceMessage::text("user", format!(
                "[remaining_budget] output_tokens={}, tool_calls={}. Zero tool calls still permits a final text response.",
                contract.budget.max_total_tokens.saturating_sub(history.reserved_tokens),
                contract.budget.max_tool_calls.saturating_sub(history.reserved_tool_calls),
            )));
            for turn in &dialogue {
                messages.push(InferenceMessage::text("user", dialogue_turn_text(turn)));
            }
            let payload = InferencePayload {
                system_prompt: Self::system_prompt(
                    &contract,
                    &catalog,
                    cognition.as_deref(),
                    &self.role_frame().await,
                    team.as_ref(),
                ),
                messages,
                max_tokens: Some(contract.max_tokens),
                // The shared provider wire does not carry provider-native tool
                // blocks yet; the child's tool protocol is textual.
                tools: vec![],
                native_options: Default::default(),
            };
            self.refresh_invocation(&mut invocation)?;
            let Some(step) = self
                .run_step(
                    &mut invocation,
                    &contract,
                    &broker,
                    &history,
                    step_index,
                    payload,
                    dialogue.clone(),
                )
                .await? else {
                    termination = if self.store.native_generation_yield_request(contract.task_id)?.is_some() {
                        ModelChildTermination::Cancelled
                    } else if history.records.last().is_some_and(|record| !record.protocol_errors.is_empty()) {
                        ModelChildTermination::ProtocolInvalid
                    } else { ModelChildTermination::BudgetExhausted };
                    break;
                };
            let record = step.record;
            let yield_requested = self.store.native_generation_yield_request(contract.task_id)?.is_some();
            answer = record.text.clone();
            let conclusive = record.complete;
            let calls = record.tool_calls.clone();
            let question = record.question.clone();
            history.reserved_tokens = history.reserved_tokens.saturating_add(step.reserved_tokens);
            history.spent_tokens = history.spent_tokens.saturating_add(
                record
                    .usage
                    .as_ref()
                    .and_then(|usage| usage.output_tokens)
                    .unwrap_or(0),
            );
            history.tool_calls = history.tool_calls.saturating_add(calls.len() as u32);
            history.next_index = step_index + 1;
            history.own_steps = history.own_steps.saturating_add(1);
            history.operations.insert(step_index, step.operation);
            if conclusive && !yield_requested {
                read_dialogue.extend(dialogue.iter().map(|turn| turn.intent_id));
                if record.protocol_errors.is_empty()
                    && let Some(team) = team.as_ref()
                {
                    let operation_id = history.operations[&step_index].operation_id;
                    self.deliver_tells(&invocation, &contract, team, &record, operation_id)?;
                }
            }
            let waits = record.wait.as_ref().map(|_| record.wait_from);
            history.records.push(record);
            if self.store.native_generation_yield_request(contract.task_id)?.is_some() {
                termination = ModelChildTermination::Cancelled;
                break;
            }
            self.deliver_subject_turns(
                &invocation,
                &contract,
                &history.records[history.inherited_count..],
                &history.operations,
            )?;
            if !conclusive {
                // Keep failed/partial output as evidence, never as authority
                // to publish a reply or dispatch tools.
                termination = ModelChildTermination::GenerationFailed;
                break;
            }
            if history.records.last().is_some_and(|record| !record.protocol_errors.is_empty()) {
                // Preserve the original generation, but execute none of its
                // controls. Repair consumes the same finite step/token budget.
                continue;
            }
            ensure!(!invocation.cancellation.is_cancelled(), "model child stopped before executing controls");
            if let Some(reply) = history.records.last().and_then(|record| record.reply.as_ref()) {
                if let Some(intent) = self.reply_intent(&contract, reply)? {
                    let decision_ref = invocation.task.input_ref.clone();
                    if let Some(admitted) =
                        self.store
                            .admit_child_publication(&invocation.task, &intent, &decision_ref)?
                    {
                        publications.push(admitted);
                    }
                }
            }
            if !calls.is_empty() {
                // Execute the requested tools as durable child subtasks. Their
                // results are durable facts read back into the next step.
                for call in calls.iter() {
                    self.refresh_invocation(&mut invocation)?;
                    let _ = self
                        .call_tool(&tools, &invocation, &contract, call)
                        .await?;
                }
                if question.is_some() {
                    termination = ModelChildTermination::NeedsDecision;
                    break;
                }
                continue;
            }
            if question.is_some() {
                termination = ModelChildTermination::NeedsDecision;
                break;
            }
            // The step chose to wait for a peer. The wait is bounded and holds
            // no inference permit; the next step reads whatever arrived, or the
            // plain fact that nothing did.
            if let Some(from) = waits {
                let deadline = from.unwrap_or_else(chrono::Utc::now) + PEER_WAIT_LIMIT;
                self.wait_for_peers(&contract, team.as_ref(), &read_dialogue, deadline)
                    .await?;
                continue;
            }
            // A message delivered while this step ran is still unread: the
            // same discussion continues for one more step instead of ending
            // a live conversation the owner is still having. The finite
            // budget checks above bound this, so it can never become a
            // second unbounded loop.
            if !self.pending_dialogue(&contract, &read_dialogue)?.is_empty() {
                continue;
            }
            termination = ModelChildTermination::Completed;
            break;
        }
        let dialogue = self.dialogue_report(&contract, &history)?;
        self.refresh_budget_history(contract.task_id, &mut history)?;
        self.refresh_invocation(&mut invocation)?;
        self.finish(&invocation, &contract, &history, termination, answer, publications, &dialogue)
    }

    /// The publication intent of one granted reply, when the grant still
    /// covers exactly this target. A reply without a matching grant is not
    /// published at all.
    fn reply_intent(
        &self,
        contract: &FrozenModelChild,
        reply: &ModelChildReply,
    ) -> Result<Option<PublicationIntent>> {
        let Some(grant) = &contract.reply_grant else {
            return Ok(None);
        };
        let Some(target) = &contract.reply_target else {
            return Ok(None);
        };
        if reply.body.trim().is_empty() || grant.expires_at <= chrono::Utc::now()
            || !grant.allowed_message_types.iter().any(|kind| kind == "text")
        {
            return Ok(None);
        }
        Ok(Some(PublicationIntent {
            intent_id: derived_id(
                "shenko.model-child.publication",
                &[contract.task_id.to_string().as_str(), &grant.grant_id.to_string()],
            ),
            // The grant names the single destination. The child never chooses
            // or narrows it.
            target: target.clone(),
            content: reply.body.clone(),
            reply_grant_id: Some(grant.grant_id),
        }))
    }

    /// The claim of a child whose original step is unresolved. It carries no
    /// outcome: the dispatcher parks the child as reconciling instead of
    /// treating the uncertainty as a terminal failure, and the original
    /// attempt stays the only authority on what happened.
    fn unresolved_claim(
        &self,
        invocation: &NativeTaskInvocation,
        task_id: EntityId,
    ) -> Result<OperationRecord> {
        let digest = contract_digest();
        Ok(OperationRecord {
            record_schema_version: 1,
            operation_id: invocation.operation_id,
            record_revision: RecordRevision(0),
            task_id,
            logical_key: "model-child-result".into(),
            operation_name: MODEL_CHILD_RESULT_OPERATION.into(),
            input_schema_version: 1,
            output_schema_version: 1,
            final_input_ref: invocation.task.input_ref.clone(),
            input_digest: invocation.task.input_ref.digest.clone(),
            contract_ref: OperationContractRef {
                plugin_id: plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                contract_digest: digest.clone(),
                receipt_reader_ref: VersionRef {
                    artifact: ArtifactRef {
                        digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                        locator: "builtin:model-child-v2".into(),
                    },
                    symbol: MODEL_CHILD_RESULT_OPERATION.into(),
                    schema: SchemaRef {
                        name: "model-child-run-result".into(),
                        major: 1,
                        digest: shenko_kernel::native_artifact::native_schema_digest("model-child-run-result", 1),
                    },
                },
            },
            resource_bindings_ref: invocation.task.input_ref.clone(),
            authority_ref: invocation.authority.clone(),
            acceptance_predicate_ref: invocation.task.input_ref.clone(),
            retry_contract_ref: invocation.task.input_ref.clone(),
            checkpoint_scope_ref: None,
            state: OperationState::InFlight,
            outcome: None,
            outcome_conflict: false,
            effect_status: EffectStatus::Unknown,
            retry_of: None,
            compensates: None,
            possible_duplicate_of: vec![],
            prepared_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
            evidence_through: None,
        })
    }

    /// One durable model step: arm T1, send once, record E1.
    async fn run_step(
        &self,
        invocation: &mut NativeTaskInvocation,
        contract: &FrozenModelChild,
        broker: &BrokerHandle,
        history: &ChildHistory,
        step_index: u32,
        mut payload: InferencePayload,
        dialogue: Vec<DialogueDelivery>,
    ) -> Result<Option<StepOutcome>> {
        let logical_key = format!("model-child-step:{step_index}");
        // A recorded step is read, never sent again. The quota reservation of
        // a step belongs to that step alone.
        if let Some(operation) = history.operations.get(&step_index) {
            ensure!(
                operation.state == OperationState::Resolved,
                "model child step outcome is unresolved; reconcile the original attempt"
            );
            let record = read_step_record(&self.store, operation)?;
            return Ok(Some(StepOutcome {
                record,
                operation: operation.clone(),
                reserved_tokens: read_step(&self.store, &operation.final_input_ref)?.max_tokens,
            }));
        }
        // The child uses the parent's installed strategies with its own
        // frozen provider binding. Quota selection can wait before T1.
        let quota_strategies = crate::quota_strategies::installed(&self.plugin_context);
        let route = select_quota_route(
            &self.store, Some(broker), &invocation.cancellation, &quota_strategies,
            QuotaRouteOwner::FiniteChild,
        ).await?.context("model child cancelled before quota selection")?;
        self.refresh_invocation(invocation)?;
        let selection = route.selection.as_ref();
        let max_tokens = selection.map_or(contract.max_tokens, |quota| quota.output_budget(contract.max_tokens));
        if max_tokens > contract.budget.max_total_tokens.saturating_sub(history.reserved_tokens) {
            return Ok(None);
        }
        payload.max_tokens = Some(max_tokens);
        if let Some(effort) = selection.and_then(|quota| quota.effort.as_ref()) {
            effort.native.apply(&mut payload.native_options)?;
        }
        let artifact_digest = shenko_kernel::native_artifact::native_artifact_digest()?;
        let request_id = derived_id(
            "shenko.model-child.request",
            &[contract.task_id.to_string().as_str(), &step_index.to_string()],
        );
        // Preparation belongs to plugins. This path only reads prepared
        // material and seals it in this request before reserving quota, never in
        // the rolling transcript reconstructed from model/tool results.
        let registry = self.refresh_contributions()?;
        let scope = ContributionScope { scope_id: contract.task_id, task_id: Some(contract.task_id) };
        let collected = crate::context_projection::collect_contributions(&self.store, registry.as_deref(), &scope)?;
        let contribution_plan = match collected {
            Some(collected) => {
                if let Some(text) = collected.material {
                    payload.messages.push(InferenceMessage::text("user", text));
                }
                collected.plan
            }
            None => ContributionPlan::default(),
        };
        let sealed_contract_digest = contract_digest_of(contract)?;
        let step = FrozenModelChildStep {
            schema_version: match selection {
                Some(quota) if quota.max_output_tokens.is_some() => MODEL_CHILD_QUOTA_OUTPUT_STEP_SCHEMA,
                Some(_) => MODEL_CHILD_QUOTA_STEP_SCHEMA,
                None => MODEL_CHILD_CONTRIBUTION_STEP_SCHEMA,
            },
            contract_digest: sealed_contract_digest,
            step_index,
            request_id,
            provider_binding: contract.provider_binding.clone(),
            max_tokens,
            payload_fingerprint: Digest::blake3(&serde_json::to_vec(&payload)?),
            payload,
            contribution_plan: Some(contribution_plan),
            dialogue: dialogue.clone(),
            quota_selection: route.selection,
        };
        let input_ref = seal_value(
            &self.store,
            &serde_json::to_value(&step)?,
            "model-child-step-input",
            step.schema_version,
        )?;
        let operation_id = derived_id(
            "shenko.model-child.step",
            &[contract.task_id.to_string().as_str(), &step_index.to_string()],
        );
        let quota_send = match quota_dispatch_gate(
            &self.store,
            broker,
            request_id,
            &invocation.cancellation,
            &quota_strategies,
            Some(&invocation.task_invocation),
            step.quota_selection.as_ref(),
        )
        .await?
        {
            QuotaGate::Ready(send) => send,
            QuotaGate::Cancelled => return Ok(None),
        };
        let send_binding = InferenceSendBinding {
            schema_version: 1,
            request_id,
            send_id: quota_send,
        };
        let transport_ref = seal(&self.store, &send_binding, "model-child-selected-send")?;
        let resources = ResourceBindings {
            provider: contract.provider_binding.profile_id().into(),
            account_identity: match &contract.provider_binding {
                ProviderBinding::Anthropic {
                    credential_fingerprint,
                    ..
                } => credential_fingerprint
                    .as_ref()
                    .map(|fingerprint| format!("credential:{fingerprint}"))
                    .unwrap_or_default(),
                _ => String::new(),
            },
            runtime_node: invocation.task_invocation.node_id.to_string(),
            mount_generation: 0,
            capability_level: "finite_model_child_step".into(),
            extra: serde_json::json!({
                "provider_binding": contract.provider_binding,
                "request_id": request_id,
                "task_id": contract.task_id,
                "step_index": step_index,
                "selected_send_id": quota_send,
                "role_revision": ROLE,
                "max_tokens": step.max_tokens,
                "prompt_fingerprint": contract.prompt_fingerprint,
                "toolset_fingerprint": contract.toolset_fingerprint,
                "payload_fingerprint": step.payload_fingerprint,
                "checkpoint_identity_verified": false,
            }),
        };
        let digest = contract_digest();
        let version = VersionRef {
            artifact: ArtifactRef {
                digest: artifact_digest.clone(),
                locator: "builtin:model-child-v2".into(),
            },
            symbol: MODEL_CHILD_STEP_OPERATION.into(),
            schema: SchemaRef {
                name: "model-child-provider-result".into(),
                major: 1,
                digest: shenko_kernel::native_artifact::native_schema_digest("model-child-provider-result", 1),
            },
        };
        let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
        let mut operation = OperationRecord {
            record_schema_version: 1,
            operation_id,
            record_revision: RecordRevision(0),
            task_id: contract.task_id,
            logical_key,
            operation_name: MODEL_CHILD_STEP_OPERATION.into(),
            input_schema_version: step.schema_version,
            output_schema_version: 1,
            final_input_ref: input_ref.clone(),
            input_digest: input_ref.digest.clone(),
            contract_ref: OperationContractRef {
                plugin_id: plugin_id(),
                artifact_digest,
                contract_digest: digest,
                receipt_reader_ref: version.clone(),
            },
            resource_bindings_ref: seal(&self.store, &resources, "model-child-resource-binding")?,
            authority_ref: invocation.authority.clone(),
            acceptance_predicate_ref: seal(
                &self.store,
                "matching terminal generation with stop/end_turn/stop_sequence; not a semantic goal-success judgement",
                "model-child-acceptance",
            )?,
            retry_contract_ref: seal(
                &self.store,
                "one armed attempt per step; no automatic replay, including uncertain send; reconcile original evidence",
                "model-child-retry",
            )?,
            checkpoint_scope_ref: None,
            state: OperationState::InFlight,
            outcome: None,
            outcome_conflict: false,
            effect_status: EffectStatus::Unknown,
            retry_of: None,
            compensates: None,
            possible_duplicate_of: vec![],
            prepared_commit: zero,
            evidence_through: None,
        };
        let mut attempt = AttemptRecord {
            record_schema_version: 1,
            attempt_id: EntityId::new(),
            operation_id: operation.operation_id,
            attempt_no: 1,
            invocation_id: invocation.task_invocation.invocation_id,
            worker_id: invocation.task_invocation.worker_id,
            node_id: invocation.task_invocation.node_id,
            epoch: invocation.task_invocation.epoch,
            implementation_ref: version,
            dispatch_stage: AttemptDispatchStage::Armed,
            armed_commit: zero,
            provider_handle: None,
            provider_idempotency: None,
            transport_ref: Some(transport_ref),
            started_at: None,
            last_observed_at: None,
            final_receipt_id: None,
        };
        if let Some(existing) =
            self.arm_step(invocation, &mut operation, &mut attempt, &send_binding)?
        {
            // The step was already armed. A repeated identity is never a
            // second send: read the original outcome instead.
            ensure!(
                existing.state == OperationState::Resolved,
                "model child step outcome is unresolved; reconcile the original attempt"
            );
            let record = read_step_record(&self.store, &existing)?;
            return Ok(Some(StepOutcome {
                record,
                reserved_tokens: read_step(&self.store, &existing.final_input_ref)?.max_tokens,
                operation: existing,
            }));
        }
        // CAS writes alone own no consumption. T1 has now accepted the
        // exact request. Re-resolve after admission as a service replacement
        // could have replayed history before this T1 became visible.
        if let Some(usage) = step.contribution_usage(contract.task_id, &input_ref)? {
            let current = self.refresh_contributions()?;
            if let Some(current) = current.as_ref().filter(|current| registry.as_ref().is_none_or(|old| !Arc::ptr_eq(old, current))) {
                current.record_usage(usage.clone())?;
            }
            if let Some(registry) = &registry { registry.record_usage(usage)?; }
        }
        let sink = Arc::new(ChildStepSink {
            store: Arc::clone(&self.store),
            invocation: invocation.task_invocation.clone(),
            contract: contract.clone(),
            step: step.clone(),
            input_ref,
            operation: operation.clone(),
            attempt,
            send_binding,
        });
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let request = InferenceRequest {
            request_id,
            agent_id: invocation.task.agent_id,
            conversation_id: invocation.task.conversation_id,
            provider_binding: contract.provider_binding.clone(),
            priority: InferencePriority::Normal,
            epoch: invocation.task_invocation.epoch,
            payload: step.payload.clone(),
            result_tx,
        };
        if let Err(error) = broker.submit_recorded(request, sink) {
            // A generic admission error is not authority to reinterpret an
            // already armed identity as safe to replay (it may be a duplicate).
            if let Err(recovery_error) = broker.recover_unknown(request_id) {
                return Err(error.context(format!(
                    "retaining the original unknown inference charge also failed: {recovery_error:#}"
                )));
            }
            return Err(error);
        }
        // The broker, not this waiter, owns the original request and sink.
        // Stopping the local child cannot manufacture provider termination
        // or release its unknown charge. Parking the invocation fences a
        // request still queued when it reaches the real dispatch boundary.
        let result = tokio::select! {
            biased;
            _result = result_rx => _result.context("model child step outcome not durably settled; reconcile original attempt")?,
            _ = invocation.cancellation.cancelled() => anyhow::bail!("model child local wait stopped; reconcile original request {request_id}"),
        };
        ensure!(
            result.request_id == request_id,
            "model child step result identity mismatch"
        );
        let operation = self.store.external_operation(operation.operation_id)?;
        ensure!(
            operation.state == OperationState::Resolved,
            "model child step outcome is unresolved; reconcile the original attempt"
        );
        let record = read_step_record(&self.store, &operation)?;
        Ok(Some(StepOutcome { record, operation, reserved_tokens: step.max_tokens }))
    }

    /// T1 admission of one step.
    ///
    /// An owner message delivered to this live child advances only the
    /// task's mutable record revision, so a step that captured the previous
    /// snapshot would be refused as stale even though this invocation still
    /// owns the task. The admission is atomic and committed nothing when it
    /// refuses, and no send can happen before T1, so re-reading the revision
    /// and admitting the very same operation again is not a replay. The
    /// retries are bounded; any other refusal is returned unchanged.
    fn arm_step(
        &self,
        invocation: &mut NativeTaskInvocation,
        operation: &mut OperationRecord,
        attempt: &mut AttemptRecord,
        send_binding: &InferenceSendBinding,
    ) -> Result<Option<OperationRecord>> {
        let mut retries = 0;
        loop {
            match self.store.arm_external_inference_operation(
                &invocation.task_invocation,
                operation,
                attempt,
                send_binding,
            ) {
                Ok(existing) => return Ok(existing),
                Err(error) => {
                    if retries == 3 {
                        return Err(error);
                    }
                    let Ok(revision) = self.owned_revision(invocation) else {
                        return Err(error);
                    };
                    if revision == invocation.task_invocation.record_revision {
                        return Err(error);
                    }
                    retries += 1;
                    invocation.task_invocation.record_revision = revision;
                    invocation.task.record_revision = revision;
                }
            }
        }
    }

    /// Execute one tool call as a durable child subtask.
    async fn call_tool(
        &self,
        tools: &Arc<dyn ChildToolRuntime>,
        invocation: &NativeTaskInvocation,
        contract: &FrozenModelChild,
        call: &ModelChildToolCall,
    ) -> Result<ChildToolOutcome> {
        let allowed = contract
            .allowed_tools()
            .iter()
            .any(|tool| tool.kind == call.kind && tool.definition_version == call.definition_version);
        if !allowed {
            return Ok(ChildToolOutcome {
                call_id: call.call_id.clone(),
                kind: call.kind.clone(),
                definition_version: call.definition_version,
                task_id: EntityId::nil(),
                operation_id: EntityId::nil(),
                outcome: "not_allowed".into(),
                result: Some(serde_json::json!({
                    "reason": "this tool is not part of the child's granted tool choice",
                    "kind": call.kind,
                })),
                evidence_ref: None,
            });
        }
        let tool_task_id = tool_task_id(&call.call_id);
        if call.kind == MODEL_CHILD_KIND {
            return self.call_nested_child(invocation, contract, call, tool_task_id).await;
        }
        let request = ChildToolCall {
            call_id: call.call_id.clone(),
            task_id: tool_task_id,
            kind: call.kind.clone(),
            definition_version: call.definition_version,
            input: call.input.clone(),
        };
        tools
            .call_tool(&request, &invocation.task, &invocation.authority, invocation.cancellation.clone())
            .await
    }

    /// Run a nested finite model child as a durable subtask of this child.
    ///
    /// The nested child is a real child run with its own contract, its own
    /// steps and its own transcript. It may only spend what this child has
    /// left: spawning never increases the total budget. The
    /// nested child has no reply grant of its own — the outer child owns the
    /// outbound authority it was granted.
    async fn call_nested_child(
        &self,
        invocation: &NativeTaskInvocation,
        contract: &FrozenModelChild,
        call: &ModelChildToolCall,
        tool_task_id: EntityId,
    ) -> Result<ChildToolOutcome> {
        let unavailable = |reason: &str, detail: serde_json::Value| ChildToolOutcome {
            call_id: call.call_id.clone(),
            kind: call.kind.clone(),
            definition_version: call.definition_version,
            task_id: tool_task_id,
            operation_id: EntityId::nil(),
            outcome: reason.into(),
            result: Some(detail),
            evidence_ref: None,
        };
        let nested_spec: ModelChildSpec = match serde_json::from_value(call.input.clone()) {
            Ok(spec) => spec,
            Err(error) => {
                return Ok(unavailable(
                    "failed",
                    serde_json::json!({
                        "reason": format!("nested model child spec is invalid: {error}"),
                    }),
                ));
            }
        };
        // The nested child has no outbound authority of its own: the outer
        // child owns the reply grant it was given, and one logical reply has
        // exactly one responsible publisher.
        let mut nested_spec = nested_spec;
        nested_spec.reply_grant = None;
        nested_spec.continue_task_id = None;
        nested_spec.owner_answer = None;
        // A nested child is narrower than the child that spawns it, never
        // wider: it may only request tools its own parent was granted. The
        // tool choice is authored by a model, so accepting it unmapped would
        // let a child grant itself a capability the owner never delegated.
        let widened = nested_spec
            .tools
            .iter()
            .filter(|tool| !nested_tool_granted(contract, tool))
            .map(|tool| format!("{}:{}", tool.kind, tool.definition_version))
            .collect::<Vec<_>>();
        if !widened.is_empty() {
            return Ok(unavailable(
                "not_allowed",
                serde_json::json!({
                    "reason": "a nested model child may not request a tool its own parent was not granted",
                    "tools": widened,
                }),
            ));
        }
        let nested_budget = ModelChildBudget::resolve(&nested_spec);
        if !nested_budget.is_finite() {
            return Ok(unavailable(
                "failed",
                serde_json::json!({"reason": "nested model child budget is not finite"}),
            ));
        }
        let nested = match FrozenModelChild::new(
            tool_task_id,
            contract.created_by_step_id,
            nested_spec,
            &contract.provider_binding,
            contract.child_provider_bindings.as_deref(),
            contract.software_generation.clone(),
            None,
        ) {
            Ok(nested) => nested,
            Err(error) => {
                return Ok(unavailable(
                    "failed",
                    serde_json::json!({"reason": format!("nested model child contract rejected: {error}")}),
                ));
            }
        };
        let input_ref = seal_value(
            &self.store,
            &serde_json::to_value(&nested)?,
            "model-child-frozen-input",
            1,
        )?;
        let admitted = self.store.claim_child_tool_task(
            &invocation.task,
            tool_task_id,
            MODEL_CHILD_KIND,
            1,
            input_ref,
            ImplementationRef {
                plugin_id: plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
        );
        let Some(claim) = (match admitted {
            Ok(claim) => claim,
            Err(error) if error.is::<shenko_store::ModelChildBudgetExceeded>() => {
                return Ok(unavailable("failed", serde_json::json!({"reason": error.to_string()})));
            }
            Err(error) => return Err(error),
        })
        else {
            // The nested run already exists durably. Its result is read
            // instead of running the nested child a second time.
            return Ok(self.nested_outcome(call, tool_task_id));
        };
        let context = shenko_types::agent::CallContext {
            caller_instance_id: self.store.capabilities.incarnation,
            role_revision: ROLE.into(),
            task_id: Some(tool_task_id),
            expected_task_revision: Some(claim.invocation.task_revision.0),
            invocation_id: Some(claim.invocation.invocation_id),
            controller_epoch: claim.invocation.epoch,
            software_generation: claim.software_generation.clone(),
            authority_refs: vec!["model.inference.finite-tool-agent/v2".into()],
            trace_id: EntityId::new(),
        };
        let nested_invocation = NativeTaskInvocation {
            context,
            task_invocation: claim.invocation.clone(),
            task: claim.task.clone(),
            operation_id: claim.operation_id,
            authority: invocation.authority.clone(),
            input: serde_json::to_value(&nested)?,
            child_tools: invocation.child_tools.clone(),
            cancellation: invocation.cancellation.clone(),
        };
        // A nested child runs the same finite contract, so the recursive
        // call is boxed: the future's own size cannot be computed otherwise.
        let run = Box::pin(self.run(nested_invocation.clone())).await;
        let operation = match run.or_else(|error| self.finish_stopped(nested_invocation, &nested, error)) {
            Ok(operation) => operation,
            Err(error) => {
                self.store.park_native_task(
                    claim.task.task_id,
                    claim.task.record_revision,
                    "handler_failed",
                    &format!("nested model child did not produce a settled result: {error}"),
                    false,
                )?;
                return Ok(unavailable(
                    "failed",
                    serde_json::json!({
                        "reason": format!("nested model child failed: {error}"),
                    }),
                ));
            }
        };
        let settled = self.store.complete_native_task(&claim, &operation)?;
        Ok(ChildToolOutcome {
            call_id: call.call_id.clone(),
            kind: call.kind.clone(),
            definition_version: call.definition_version,
            task_id: tool_task_id,
            operation_id: operation.operation_id,
            outcome: match operation.outcome {
                Some(OperationOutcome::Succeeded) => "succeeded",
                Some(OperationOutcome::Cancelled) => "cancelled",
                Some(OperationOutcome::Failed) | Some(OperationOutcome::Interrupted) => "failed",
                None => "unknown",
            }
            .into(),
            result: settled.as_ref().and_then(|result| result.result.clone()),
            evidence_ref: settled.as_ref().map(|result| result.evidence_ref.clone()),
        })
    }

    /// The failed result of a nested run that stopped with an error, so that
    /// its owner does not wait for it. A run with a step whose outcome is not
    /// known, or that is being cancelled, keeps its original error.
    fn finish_stopped(
        &self,
        mut invocation: NativeTaskInvocation,
        contract: &FrozenModelChild,
        error: anyhow::Error,
    ) -> Result<OperationRecord> {
        let history = self.history(contract)?;
        if history.pending.is_some() || invocation.cancellation.is_cancelled() {
            return Err(error);
        }
        let dialogue = self.dialogue_report(contract, &history)?;
        self.refresh_invocation(&mut invocation)?;
        self.finish(&invocation, contract, &history, ModelChildTermination::RunStopped,
            format!("the run stopped: {error:#}"), vec![], &dialogue)
    }

    /// The durable outcome of an already existing nested child run.
    fn nested_outcome(
        &self,
        call: &ModelChildToolCall,
        tool_task_id: EntityId,
    ) -> ChildToolOutcome {
        let result = self.store.native_task_result(tool_task_id).ok().flatten();
        let outcome = match &result {
            Some(result) => match result.outcome {
                TaskOutcome::Succeeded => "succeeded",
                TaskOutcome::Cancelled => "cancelled",
                TaskOutcome::Failed { .. } => "failed",
                TaskOutcome::Interrupted => "unknown",
            },
            None => "unknown",
        };
        ChildToolOutcome {
            call_id: call.call_id.clone(),
            kind: call.kind.clone(),
            definition_version: call.definition_version,
            task_id: tool_task_id,
            operation_id: result
                .as_ref()
                .map(|result| result.operation_id)
                .unwrap_or_else(EntityId::nil),
            outcome: outcome.into(),
            result: result.as_ref().and_then(|result| result.result.clone()),
            evidence_ref: result.map(|result| result.evidence_ref),
        }
    }

    /// The tool results of the finished steps, read back from the durable
    /// tool subtasks. They are facts, not model text.
    fn tool_results(
        &self,
        contract: &FrozenModelChild,
        history: &ChildHistory,
    ) -> Result<Vec<Vec<(String, String, String)>>> {
        let mut results = vec![];
        for record in history.records.iter() {
            let mut step_results = vec![];
            for call in record.tool_calls.iter() {
                let subtask = tool_task_id(&call.call_id);
                let outcome = self.store.native_task_result(subtask)?;
                let body = match outcome {
                    Some(result) => {
                        let payload = result
                            .result
                            .as_ref()
                            .map(|value| value.to_string())
                            .unwrap_or_default();
                        format!("{} {}", task_outcome_name(&result.outcome), payload)
                    }
                    None => {
                        if !record.protocol_errors.is_empty() {
                            "not_executed: the generation contained invalid controls".into()
                        } else if let Some(answer) = self.unexecuted_tool_text(contract, subtask)? {
                            answer
                        } else {
                            self.unsettled_tool_text(contract, call)?
                        }
                    }
                };
                let body = if body.len() > MAX_TOOL_RESULT_BYTES {
                    let mut end = MAX_TOOL_RESULT_BYTES;
                    while !body.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}…[truncated]", &body[..end])
                } else {
                    body
                };
                step_results.push((
                    call.kind.clone(),
                    call.definition_version.to_string(),
                    body,
                ));
            }
            results.push(step_results);
        }
        Ok(results)
    }

    /// The answer kept for a call that never became a subtask. A continued
    /// discussion keeps the answers of the runs it continues.
    fn unexecuted_tool_text(&self, contract: &FrozenModelChild, subtask: EntityId) -> Result<Option<String>> {
        let (mut run, mut previous) = (contract.task_id, contract.continued_from);
        loop {
            if let Some(refusal) = self.store.model_child_tool_refusal(run, subtask)? {
                return Ok(Some(format!("failed: {refusal}")));
            }
            if let Some(answer) = self.store.unexecuted_child_tool(run, subtask)? {
                return Ok(Some(format!("{} {}", answer["outcome"].as_str().unwrap_or("unavailable"), answer["result"])));
            }
            let Some(task_id) = previous else { return Ok(None) };
            let continued: FrozenModelChild = serde_json::from_value(self.store.native_task_input(&self.store.external_task(task_id)?)?)?;
            (run, previous) = (task_id, continued.continued_from);
        }
    }

    /// Missing T2 is not missing evidence. Read the original E1 without
    /// dispatching or reconciling the tool, and keep its outcome unknown.
    fn unsettled_tool_text(
        &self,
        contract: &FrozenModelChild,
        call: &ModelChildToolCall,
    ) -> Result<String> {
        let missing = || "unknown: the tool subtask has no durable result yet".to_string();
        let task_id = tool_task_id(&call.call_id);
        let Some(task) = self.store.get_task(task_id)? else {
            // A call refused before any execution has no subtask at all.
            return Ok(refused_tool_reason(contract, call).unwrap_or_else(missing));
        };
        let Some(operation_id) = memo_uuid(&task, NATIVE_OPERATION_ID) else {
            return Ok(missing());
        };
        let Some(operation) = self.store.get_operation(operation_id)? else {
            // The handler failed before it armed anything: the call is over
            // and its park holds the reason. A nested child has no operation
            // under this identity but may have worked under its own.
            if shenko_store::child::park_reason(&task) == Some("handler_failed")
                && !self.store.task_owns_work(task_id)?
            {
                let detail = task.memos.get("native_diagnostic").and_then(|diagnostic| diagnostic["detail"].as_str());
                return Ok(format!("failed: {}; nothing was executed", detail.unwrap_or("the tool handler failed")));
            }
            return Ok(missing());
        };
        let observation = crate::child::NativeChildService::unsettled_tool_outcome(
            &self.store,
            &ChildToolCall {
                call_id: call.call_id.clone(),
                task_id,
                kind: call.kind.clone(),
                definition_version: call.definition_version,
                input: call.input.clone(),
            },
            &operation,
        )?;
        let Some(evidence_ref) = observation.evidence_ref else {
            return Ok(missing());
        };
        // Put the original reference before potentially bounded diagnostic
        // text, so the display limit cannot hide where the full E1 lives.
        Ok(format!("unknown {}", serde_json::json!({
            "evidence_ref": evidence_ref,
            "operation_id": observation.operation_id,
            "result": observation.result,
        })))
    }

    /// Commit the child's own run operation and its result evidence. This is
    /// the T2 of the child: the durable result the subject consumes.
    fn finish(
        &self,
        invocation: &NativeTaskInvocation,
        contract: &FrozenModelChild,
        history: &ChildHistory,
        termination: ModelChildTermination,
        answer: String,
        publications: Vec<PublicationIntent>,
        dialogue: &DialogueReport,
    ) -> Result<OperationRecord> {
        let contract_ref = seal_value(
            &self.store,
            &serde_json::to_value(contract)?,
            "model-child-frozen-input",
            1,
        )?;
        // The question this run ended on is the parent's next decision. It is
        // a top-level fact here, not a string buried in the transcript, and
        // it names the exact task a continuation answers.
        let question = match termination {
            ModelChildTermination::NeedsDecision => {
                history.records.last().and_then(|record| record.question.clone())
            }
            _ => None,
        };
        let continuation = (question.is_some() || termination == ModelChildTermination::Cancelled).then(|| {
            // A continuation may only spend what this run has left, so the
            // remaining numbers travel with the question instead of being
            // guessed from the other result fields.
            serde_json::json!({
                "continue_task_id": contract.task_id,
                "owner_answer_required": question.is_some(),
                "remaining_total_tokens": contract
                    .budget
                    .max_total_tokens
                    .saturating_sub(history.reserved_tokens),
                "remaining_tool_calls": contract
                    .budget
                    .max_tool_calls
                    .saturating_sub(history.reserved_tool_calls),
            })
        });
        let result = serde_json::json!({
            "schema_version": 1,
            "task_id": contract.task_id,
            "termination": termination,
            "answer": answer,
            "question": question,
            "continuation": continuation,
            "model": contract.spec.model,
            "provider_binding": contract.provider_binding,
            "steps": history.records.len(),
            "tool_calls": history.tool_calls,
            "reserved_tool_calls": history.reserved_tool_calls,
            "budget": {
                "max_total_tokens": contract.budget.max_total_tokens,
                "max_steps": contract.budget.max_steps,
                "max_tool_calls": contract.budget.max_tool_calls,
            },
            "reserved_tokens": history.reserved_tokens,
            "spent_tokens": history.spent_tokens,
            "prompt_fingerprint": contract.prompt_fingerprint,
            "toolset_fingerprint": contract.toolset_fingerprint,
            "continued_from": contract.continued_from,
            "dialogue": {
                "read": dialogue.read,
                "unsettled": dialogue.unsettled,
                "undelivered": dialogue.undelivered,
            },
            "step_records": history.records.iter().map(|record| serde_json::json!({
                "step_index": record.step_index,
                "request_id": record.request_id,
                "stop_reason": record.stop_reason,
                "text_bytes": record.text.len(),
                "tool_calls": record.tool_calls.len(),
                "question": record.question,
                "protocol_errors": record.protocol_errors,
                "dialogue": record.dialogue.iter().map(|turn| turn.intent_id).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "transcript": history.records.clone(),
            "publications": publications,
        });
        let result_ref = seal_value(&self.store, &result, "model-child-result", 1)?;
        let digest = contract_digest();
        let version = VersionRef {
            artifact: ArtifactRef {
                digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                locator: "builtin:model-child-v2".into(),
            },
            symbol: MODEL_CHILD_RESULT_OPERATION.into(),
            schema: SchemaRef {
                name: "model-child-run-result".into(),
                major: 1,
                digest: shenko_kernel::native_artifact::native_schema_digest("model-child-run-result", 1),
            },
        };
        let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
        let mut operation = OperationRecord {
            record_schema_version: 1,
            operation_id: invocation.operation_id,
            record_revision: RecordRevision(0),
            task_id: contract.task_id,
            logical_key: "model-child-result".into(),
            operation_name: MODEL_CHILD_RESULT_OPERATION.into(),
            input_schema_version: 1,
            output_schema_version: 1,
            final_input_ref: contract_ref.clone(),
            input_digest: contract_ref.digest.clone(),
            contract_ref: OperationContractRef {
                plugin_id: plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                contract_digest: digest,
                receipt_reader_ref: version.clone(),
            },
            resource_bindings_ref: contract_ref.clone(),
            authority_ref: invocation.authority.clone(),
            acceptance_predicate_ref: seal(
                &self.store,
                "the child run reached a conclusive termination with its durable transcript",
                "model-child-acceptance",
            )?,
            retry_contract_ref: seal(
                &self.store,
                "the child run result is written once; a restart re-reads the original steps",
                "model-child-retry",
            )?,
            checkpoint_scope_ref: None,
            state: OperationState::InFlight,
            outcome: None,
            outcome_conflict: false,
            effect_status: EffectStatus::Unknown,
            retry_of: None,
            compensates: None,
            possible_duplicate_of: vec![],
            prepared_commit: zero,
            evidence_through: None,
        };
        let mut attempt = AttemptRecord {
            record_schema_version: 1,
            attempt_id: EntityId::new(),
            operation_id: operation.operation_id,
            attempt_no: 1,
            invocation_id: invocation.task_invocation.invocation_id,
            worker_id: invocation.task_invocation.worker_id,
            node_id: invocation.task_invocation.node_id,
            epoch: invocation.task_invocation.epoch,
            implementation_ref: version.clone(),
            dispatch_stage: AttemptDispatchStage::Armed,
            armed_commit: zero,
            provider_handle: None,
            provider_idempotency: None,
            transport_ref: Some(contract_ref),
            started_at: None,
            last_observed_at: None,
            final_receipt_id: None,
        };
        let armed = self
            .store
            .arm_external_operation(&invocation.task_invocation, &mut operation, &mut attempt)?;
        let operation = match armed {
            Some(existing) => existing,
            None => operation,
        };
        let attempt = self.store.external_operation_attempt(operation.operation_id)?;
        let outcome = match termination {
            // A completed run and a run that ended with a question for the
            // owner both passed the generation acceptance predicate. Failed
            // generations and exhausted budgets remain failed runs.
            ModelChildTermination::Completed | ModelChildTermination::NeedsDecision => {
                OperationOutcome::Succeeded
            }
            ModelChildTermination::Cancelled => OperationOutcome::Cancelled,
            _ => OperationOutcome::Failed,
        };
        let evidence = EvidenceReceipt {
            record_schema_version: 1,
            receipt_id: EntityId::new(),
            operation_id: Some(operation.operation_id),
            attempt_id: Some(attempt.attempt_id),
            source_id: MODEL_CHILD_RESULT_OPERATION.into(),
            source_instance_id: invocation.task_invocation.node_id.to_string(),
            source_event_key: Some(format!("model-child-run:{}", contract.task_id)),
            producer_epoch: Some(invocation.task_invocation.epoch.0),
            producer_schema_version: Some("1".into()),
            raw_ref: result_ref.clone(),
            decoder_ref: Some(version),
            decode_status: DecodeStatus::Decoded,
            observation_level: None,
            normalized_ref: Some(result_ref),
            observed_at: Some(chrono::Utc::now()),
            received_commit: operation.prepared_commit,
        };
        let effect_status = if termination == ModelChildTermination::Cancelled
            && self.store.has_unfinished_native_children(contract.task_id)?
        {
            EffectStatus::Partial
        } else {
            EffectStatus::Complete
        };
        self.store.record_external_evidence(
            operation.operation_id,
            attempt.attempt_id,
            evidence,
            Some(outcome),
            effect_status,
        )
    }
}

struct StepOutcome {
    record: ModelChildStepRecord,
    operation: OperationRecord,
    reserved_tokens: u64,
}

fn task_outcome_name(outcome: &TaskOutcome) -> &'static str {
    match outcome {
        TaskOutcome::Succeeded => "succeeded",
        TaskOutcome::Failed { .. } => "failed",
        TaskOutcome::Cancelled => "cancelled",
        TaskOutcome::Interrupted => "interrupted",
    }
}

/// The digest of the sealed child contract. The store computes the very same
/// value from the delegation intent it admitted.
fn contract_digest_of(contract: &FrozenModelChild) -> Result<Digest> {
    let value = serde_json::to_value(contract)?;
    Ok(Digest::blake3(&serde_json::to_vec(&value)?))
}

/// Read the durable record of a finished step.
fn read_step_record(store: &Store, operation: &OperationRecord) -> Result<ModelChildStepRecord> {
    ensure!(
        operation.state == OperationState::Resolved,
        "model child step has no conclusive outcome"
    );
    let attempt = store.external_operation_attempt(operation.operation_id)?;
    let receipt_id = attempt
        .final_receipt_id
        .context("ended model child step lacks receipt")?;
    let evidence = store.external_evidence(receipt_id)?;
    ensure!(
        evidence.operation_id == Some(operation.operation_id)
            && evidence.attempt_id == Some(attempt.attempt_id),
        "model child step receipt identity mismatch"
    );
    let normalized = evidence
        .normalized_ref
        .context("model child step receipt has no normalized record")?;
    let bytes = store.cas.read_object(&normalized.digest)?;
    ensure!(
        bytes.len() as u64 == normalized.bytes && Digest::blake3(&bytes) == normalized.digest,
        "model child step record closure mismatch"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

/// The receipt sink of ONE model step. It records the provider result as E1
/// on the step's own operation, exactly like the subject's own sink does.
struct ChildStepSink {
    store: Arc<Store>,
    invocation: TaskInvocation,
    contract: FrozenModelChild,
    step: FrozenModelChildStep,
    input_ref: ObjectRef,
    operation: OperationRecord,
    attempt: AttemptRecord,
    send_binding: InferenceSendBinding,
}

impl InferenceReceiptSink for ChildStepSink {
    fn may_dispatch(&self) -> Result<DispatchFence> {
        // The durable send-boundary transition: serialized with cancellation
        // and authority changes inside one immediate transaction. A cancelled
        // task is fenced before any send; a committed dispatch is reported as
        // unknown so the original attempt stays recoverable and is never
        // re-sent or marked never-dispatched.
        Ok(dispatch_fence(self.store.commit_native_dispatch(
            &self.invocation, self.operation.operation_id, self.attempt.attempt_id,
        )?))
    }

    fn record(&self, result: &InferenceResult) -> Result<()> {
        ensure!(
            result.request_id == self.step.request_id
                && result
                    .effective
                    .matches_seal(&self.step.provider_binding, &self.step.payload),
            "model child step result differs from frozen request"
        );
        let complete = generation_complete(
            result.status,
            result.termination.kind,
            result.response.as_ref().map(|response| response.stop_reason.as_str()),
        );
        let (outcome, effect) = match result.termination.kind {
            TerminationKind::ProviderTerminal => (
                Some(if complete {
                    OperationOutcome::Succeeded
                } else {
                    OperationOutcome::Failed
                }),
                EffectStatus::Complete,
            ),
            TerminationKind::NeverDispatched => (
                Some(if result.status == InferenceStatus::Cancelled {
                    OperationOutcome::Cancelled
                } else {
                    OperationOutcome::Failed
                }),
                EffectStatus::None,
            ),
            TerminationKind::TransportRejected => (Some(OperationOutcome::Failed), EffectStatus::None),
            TerminationKind::Unknown => (None, EffectStatus::Unknown),
        };
        let output_ref = result.response.as_ref().map(|response| {
            self.store
                .cas
                .seal_object(
                    response.content.as_bytes(),
                    "text/plain",
                    "model-child-effects",
                    "model-child-text",
                    1,
                )
                .map(|sealed| sealed.object)
        })
        .transpose()
        .map_err(|error| {
            self.store.close_external_writer();
            error
        })?;
        // Markdown classification depends on the complete original response:
        // a later reference definition can make an earlier header literal.
        // Retention must never manufacture an EOF before that definition.
        let (tool_calls, reply, question, tells, subject_turns, wait, mut answer_text, protocol_errors) = match &result.response {
            Some(response) => {
                let parsed = parse_output(&response.content, self.contract.spec.team.is_some());
                let mut calls = parsed.tool_calls;
                for (index, call) in calls.iter_mut().enumerate() {
                    let input_digest = Digest::blake3(&serde_json::to_vec(&call.input)?);
                    call.call_id = format!(
                        "{}:step{}.call{index}.{}",
                        self.contract.task_id,
                        self.step.step_index,
                        &input_digest.hex()[..16]
                    );
                }
                (
                    calls,
                    parsed.reply,
                    parsed.question,
                    parsed.tells,
                    parsed.subject_turns,
                    parsed.wait,
                    parsed.text,
                    parsed.protocol_errors,
                )
            }
            None => (vec![], None, None, vec![], vec![], None, String::new(), vec![]),
        };
        let mut display_end = MAX_STEP_TEXT_BYTES.min(answer_text.len());
        while !answer_text.is_char_boundary(display_end) {
            display_end -= 1;
        }
        let text_truncated = display_end < answer_text.len();
        answer_text.truncate(display_end);
        let wait_from = wait.as_ref().map(|_| chrono::Utc::now());
        let record = ModelChildStepRecord {
            schema_version: 1,
            task_id: self.contract.task_id,
            step_index: self.step.step_index,
            request_id: result.request_id,
            provider_binding: self.step.provider_binding.clone(),
            stop_reason: result
                .response
                .as_ref()
                .map(|response| response.stop_reason.clone())
                .unwrap_or_default(),
            text: answer_text,
            text_truncated,
            tool_calls,
            reply,
            question,
            protocol_errors,
            dialogue: self.step.dialogue.clone(),
            usage: result.response.as_ref().and_then(|response| response.usage.clone()),
            output_ref,
            complete,
            tells,
            subject_turns,
            wait,
            wait_from,
        };
        let raw = seal(&self.store, result, "model-child-provider-result")?;
        let normalized = seal_value(
            &self.store,
            &serde_json::to_value(&record)?,
            "model-child-step-record",
            1,
        )?;
        let evidence = EvidenceReceipt {
            record_schema_version: 1,
            receipt_id: EntityId::new(),
            operation_id: Some(self.operation.operation_id),
            attempt_id: Some(self.attempt.attempt_id),
            source_id: MODEL_CHILD_STEP_OPERATION.into(),
            source_instance_id: self.invocation.node_id.to_string(),
            source_event_key: Some(format!("model-request:{}", result.request_id)),
            producer_epoch: Some(self.invocation.epoch.0),
            producer_schema_version: Some("1".into()),
            raw_ref: raw,
            decoder_ref: Some(self.operation.contract_ref.receipt_reader_ref.clone()),
            decode_status: DecodeStatus::Decoded,
            observation_level: (result.termination.kind == TerminationKind::ProviderTerminal)
                .then_some(ObservationLevel::RemoteCompleted),
            normalized_ref: Some(normalized),
            observed_at: Some(chrono::Utc::now()),
            received_commit: self.operation.prepared_commit,
        };
        // E1 intentionally has no task commit authority. Cancellation, epoch
        // changes and worker teardown cannot discard this original fact.
        self.store.record_external_evidence(
            self.operation.operation_id,
            self.attempt.attempt_id,
            evidence,
            outcome,
            effect,
        )?;
        if let Some(send_id) = self.send_binding.send_id {
            observe_quota_response(
                &self.store,
                &self.step.provider_binding,
                result,
                self.step.request_id,
                send_id,
            );
            settle_quota_terminal(&self.store, result, self.step.request_id, send_id);
        }
        Ok(())
    }
}

impl InferenceRecoverySource for ChildStepSink {
    fn request_id(&self) -> EntityId {
        self.step.request_id
    }
    fn binding(&self) -> &ProviderBinding {
        &self.step.provider_binding
    }
    fn payload(&self) -> &InferencePayload {
        &self.step.payload
    }
    fn read_terminal_result(&self) -> Result<Option<InferenceResult>> {
        read_original_terminal(
            &self.store,
            &self.operation,
            &self.attempt,
            &self.step,
        )
    }
}

#[async_trait]
impl NativeTaskHandler for ModelChildHandler {
    fn joins_execution_on_cancel(&self) -> bool { true }

    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<ModelChildSpec>()
    }

    fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: MODEL_CHILD_KIND.into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: ROLE.into(),
            authority_refs: vec!["model.inference.finite-tool-agent/v2".into()],
            prompt_section: Some(delegation_grammar(
                self.broker.binding().profile_id(),
                &self.broker.installed_bindings(),
            )),
        })
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        self.run(invocation).await
    }

    async fn reconcile(
        &self,
        task: &TaskRecord,
        operation_id: EntityId,
    ) -> Result<OperationRecord> {
        let operation = self.store.external_operation(operation_id)?;
        ensure!(
            operation.task_id == task.task_id
                && operation.operation_name == MODEL_CHILD_RESULT_OPERATION,
            "original model child operation mismatch"
        );
        if operation.state == OperationState::Resolved {
            return Ok(operation);
        }
        // The run operation exists, so the run had reached its end. Rebuild
        // the result from the durable steps and record the missing E1.
        let contract = read_frozen(&self.store, &operation.final_input_ref)?;
        let history = self.history(&contract)?;
        ensure!(
            history.pending.is_none(),
            "model child run has an unresolved step; reconcile the original step first"
        );
        let answer = history
            .records
            .last()
            .map(|record| record.text.clone())
            .unwrap_or_default();
        // The last step's own record decides how the run ended. A run that
        // asked the owner a question stays that decision after a crash
        // between E1 and the run result: re-deriving it as `completed` would
        // silently answer for the owner.
        let termination = if history.records.iter().any(|record| !record.complete) {
            ModelChildTermination::GenerationFailed
        } else if history.records.last().is_some_and(|record| !record.protocol_errors.is_empty()) {
            ModelChildTermination::ProtocolInvalid
        } else if history
            .records
            .last()
            .is_some_and(|record| record.question.is_some())
        {
            ModelChildTermination::NeedsDecision
        } else if history
            .records
            .last()
            .map(|record| record.tool_calls.is_empty())
            .unwrap_or(false)
        {
            ModelChildTermination::Completed
        } else {
            ModelChildTermination::StepsExhausted
        };
        let dialogue = self.dialogue_report(&contract, &history)?;
        // Settling an owner message is a task write; the rebuilt result is
        // armed against the revision that write left behind.
        let task = self.store.external_task(task.task_id)?;
        self.finish(
            &NativeTaskInvocation {
                context: shenko_types::agent::CallContext {
                    caller_instance_id: self.store.capabilities.incarnation,
                    role_revision: ROLE.into(),
                    task_id: Some(task.task_id),
                    expected_task_revision: Some(task.task_revision.0),
                    invocation_id: None,
                    controller_epoch: ControllerEpoch(0),
                    software_generation: contract.software_generation.clone(),
                    authority_refs: vec![],
                    trace_id: EntityId::new(),
                },
                task_invocation: TaskInvocation {
                    task_id: task.task_id,
                    task_revision: task.task_revision,
                    record_revision: task.record_revision,
                    invocation_id: EntityId::nil(),
                    epoch: ControllerEpoch(0),
                    software_generation: contract.software_generation.clone(),
                    worker_id: self.store.capabilities.incarnation,
                    node_id: self.store.ledger.ledger_id(),
                },
                task: task.clone(),
                operation_id,
                authority: operation.authority_ref.clone(),
                input: serde_json::to_value(&contract)?,
                child_tools: None,
                cancellation: Default::default(),
            },
            &contract,
            &history,
            termination,
            answer,
            vec![],
            &dialogue,
        )
    }
}

struct RecoveryReceipt {
    store: Arc<Store>,
    operation: OperationRecord,
    attempt: AttemptRecord,
    step: FrozenModelChildStep,
}

impl InferenceRecoverySource for RecoveryReceipt {
    fn request_id(&self) -> EntityId {
        self.step.request_id
    }
    fn binding(&self) -> &ProviderBinding {
        &self.step.provider_binding
    }
    fn payload(&self) -> &InferencePayload {
        &self.step.payload
    }

    fn read_terminal_result(&self) -> Result<Option<InferenceResult>> {
        read_original_terminal(&self.store, &self.operation, &self.attempt, &self.step)
    }
}

fn read_original_terminal(
    store: &Store,
    original: &OperationRecord,
    original_attempt: &AttemptRecord,
    step: &FrozenModelChildStep,
) -> Result<Option<InferenceResult>> {
    let operation = store.external_operation(original.operation_id)?;
    let attempt = store.external_attempt(original_attempt.attempt_id)?;
    ensure!(
        operation.operation_name == MODEL_CHILD_STEP_OPERATION
            && attempt.operation_id == operation.operation_id
            && attempt.transport_ref == original_attempt.transport_ref
            && attempt.armed_commit == original_attempt.armed_commit
            && attempt.invocation_id == original_attempt.invocation_id
            && attempt.epoch == original_attempt.epoch
            && operation.final_input_ref == original.final_input_ref
            && operation.contract_ref.contract_digest == original.contract_ref.contract_digest
            && operation.input_digest == original.input_digest
            && operation.input_digest == operation.final_input_ref.digest,
        "recovered inference operation/input identity mismatch"
    );
    if attempt.dispatch_stage != AttemptDispatchStage::Ended {
        return Ok(None);
    }
    let id = attempt
        .final_receipt_id
        .context("ended model attempt lacks receipt")?;
    let evidence = store.external_evidence(id)?;
    ensure!(
        evidence.receipt_id == id && evidence.operation_id == Some(operation.operation_id)
            && evidence.attempt_id == Some(attempt.attempt_id)
            && evidence.source_id == MODEL_CHILD_STEP_OPERATION,
        "recovered inference final E1 identity mismatch"
    );
    let bytes = store.cas.read_object(&evidence.raw_ref.digest)?;
    ensure!(
        bytes.len() as u64 == evidence.raw_ref.bytes
            && Digest::blake3(&bytes) == evidence.raw_ref.digest,
        "recovered inference receipt CAS mismatch"
    );
    let result: InferenceResult = serde_json::from_slice(&bytes)?;
    ensure!(
        result.request_id == step.request_id
            && result
                .effective
                .matches_seal(&step.provider_binding, &step.payload)
            && result.termination.kind != TerminationKind::Unknown,
        "recovered inference final E1 lacks original terminal evidence"
    );
    let binding_ref = attempt
        .transport_ref
        .as_ref()
        .context("original inference attempt lacks selected-send metadata")?;
    let bytes = store.cas.read_object(&binding_ref.digest)?;
    ensure!(
        bytes.len() as u64 == binding_ref.bytes && Digest::blake3(&bytes) == binding_ref.digest,
        "original selected-send metadata CAS mismatch"
    );
    let binding: InferenceSendBinding = serde_json::from_slice(&bytes)?;
    ensure!(
        binding.schema_version == 1 && binding.request_id == step.request_id,
        "original quota send belongs to another request"
    );
    if let Some(send_id) = binding.send_id {
        // Retry a missing settlement from the exact original E1. Do not
        // replay header observations with a fresh clock/TTL on recovery.
        settle_quota_terminal(store, &result, step.request_id, send_id);
    }
    Ok(Some(result))
}

/// The cognition calls this finite child can actually make.
///
/// `describe_tools` only reports tools the runtime has registered and the
/// delegation actually granted, so this reads the runtime's truth rather than
/// the delegation's wish. `None` means this child has no call at all: the
/// directory still says what is installed, but nothing in it is advertised as
/// callable.
fn cognition_grant(
    catalog: &[(String, u32, String)],
) -> Option<CognitionCall> {
    let granted = |kind: &str| {
        catalog.iter().any(|(name, version, _)| {
            name == kind && *version == shenko_types::cognition::TOOL_VERSION
        })
    };
    let call = CognitionCall::Tool {
        read: granted(shenko_types::cognition::READ_TOOL),
        list: granted(shenko_types::cognition::LIST_TOOL),
    };
    (!call.is_empty()).then_some(call)
}

#[cfg(test)]
mod grant_account_tests {
    use super::*;

    #[test]
    fn parsed_child_display_keeps_literals_separate_from_controls() -> Result<()> {
        let literal = concat!(
            "  literal whitespace\r\n",
            "```text\n[tool:example.read:1] {}\n[reply] example reply\n```\n\n",
            "> quoted example\n[ask] literal question\n\n",
            "Example <!--\n[tool:example.read:1] {}\n[reply] HTML reply\n[ask] HTML question\n-->\n\n",
            "[delegate] literal child data\n",
            "[tool:broken:zero] this remains data\n\n",
            "    [tool:literal:1] {}\n\n",
            "\t[tool:literal:1] {}\n",
        );
        let raw = format!("{literal} [tool:indented.read:1] {{\"path\":\"draft\"}}\n[tool:actual.read:1] {{\"path\":\"evidence\"}}\n[subject] The selected item is not visible to the current tool.\n[ask] Which source?\n[reply] Granted reply\n");
        let parsed = parse_output(&raw, false);
        assert_eq!(parsed.text, literal);
        assert_eq!(parsed.tool_calls.len(), 2);
        assert_eq!(parsed.tool_calls[0].kind, "indented.read");
        assert_eq!(parsed.tool_calls[0].input, serde_json::json!({"path":"draft"}));
        assert_eq!(parsed.tool_calls[1].kind, "actual.read");
        assert_eq!(parsed.tool_calls[1].input, serde_json::json!({"path":"evidence"}));
        assert_eq!(parsed.question.as_deref(), Some("Which source?"));
        assert_eq!(parsed.subject_turns, vec![
            ModelChildSubjectTurn::Message { message: "The selected item is not visible to the current tool.".into() },
            ModelChildSubjectTurn::Question { message: "Which source?".into() },
        ]);
        assert_eq!(parsed.reply.context("parsed child reply is present")?.body, "Granted reply");
        Ok(())
    }

    fn binding() -> ProviderBinding {
        ProviderBinding::Local {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "scripted".into(),
            allow_invalid_certs: false,
            serializer_revision: 1,
            default_max_tokens: 4096,
            request_timeout_ms: None,
        }
    }

    fn spec(target_account: &str, grant_account: Option<&str>) -> ModelChildSpec {
        ModelChildSpec {
            goal: "keep the external id".into(),
            system_prompt: "you are the worker".into(),
            model: "scripted".into(),
            profile_id: None,
            max_tokens: 256,
            tools: vec![],
            context: vec![],
            budget: None,
            reply_grant: Some(ModelChildReplyGrant {
                target: PublicationTarget::new("qq", "group", "12345", target_account),
                account: grant_account.map(str::to_string),
                allowed_message_types: vec!["text".into()],
                reply_to_event_id: None,
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            }),
            continue_task_id: None,
            owner_answer: None,
            name: None,
            team: None,
        }
    }

    fn contract(
        spec: ModelChildSpec,
        schema: u32,
    ) -> Result<FrozenModelChild> {
        FrozenModelChild::build(
            EntityId::new(),
            EntityId::new(),
            spec,
            &binding(),
            FrozenChildRouting {
                schema,
                bindings: (schema == CONTRACT_SCHEMA).then_some(&[]),
            },
            RuntimeGeneration("grant-account-test".into()),
            None,
        )
    }

    /// The audience kind names which kind of audience an id belongs to; the
    /// account names the connector that owns the conversation.
    #[test]
    fn the_contract_binds_the_account_namespace_not_the_audience_kind() {
        let frozen = contract(spec("qq:9", None), CONTRACT_SCHEMA).unwrap();
        assert_eq!(frozen.schema_version, CONTRACT_SCHEMA);
        let grant = frozen.reply_grant.as_ref().unwrap();
        assert_eq!(grant.target_account, "qq:9");
        assert_eq!(grant.target_provider, "qq");
        assert_eq!(grant.target_conversation, "12345");
    }

    /// An explicit grant account that agrees with the target is kept.
    #[test]
    fn an_explicit_grant_account_wins_when_it_agrees() {
        let frozen = contract(spec("qq:9", Some("qq:9")), CONTRACT_SCHEMA).unwrap();
        assert_eq!(frozen.reply_grant.as_ref().unwrap().target_account, "qq:9");
    }

    /// A grant that names another account than its own target is refused
    /// instead of being resolved by guesswork.
    #[test]
    fn a_contradicting_account_is_refused() {
        let error = contract(spec("qq:10", Some("qq:9")), CONTRACT_SCHEMA).unwrap_err();
        assert!(
            error.to_string().contains("contradicts"),
            "unexpected error: {error}"
        );
    }

    /// A contract sealed before the account namespace was separated from the
    /// audience kind still recovers exactly as it was sealed.
    #[test]
    fn a_legacy_contract_still_validates() {
        let legacy = contract(spec("qq:9", None), LEGACY_CONTRACT_SCHEMA).unwrap();
        assert_eq!(legacy.schema_version, LEGACY_CONTRACT_SCHEMA);
        assert_eq!(
            legacy.reply_grant.as_ref().unwrap().target_account,
            "group",
            "the legacy derivation named the audience kind"
        );
        legacy.validate().unwrap();
        let original_transport = contract(spec("qq:9", None), TRANSPORT_CONTRACT_SCHEMA).unwrap();
        original_transport.validate().unwrap();
        assert!(original_transport.child_provider_bindings.is_none());
        let mut invented_route = original_transport.clone();
        invented_route.spec.profile_id = Some(binding().profile_id().into());
        assert!(invented_route.validate().is_err(), "legacy contracts cannot gain explicit routing semantics");
        let current = contract(spec("qq:9", None), CONTRACT_SCHEMA).unwrap();
        assert_eq!(current.reply_grant.as_ref().unwrap().target_account, "qq:9");
    }

    /// An unknown contract version is not silently reinterpreted.
    #[test]
    fn an_unknown_contract_version_is_refused() {
        let mut frozen = contract(spec("qq:9", None), CONTRACT_SCHEMA).unwrap();
        frozen.schema_version = CONTRACT_SCHEMA + 1;
        assert!(frozen.validate().is_err());
    }

    /// The installed cognition directory is advisory material for this child,
    /// and a child with no published catalogue is not told anything about
    /// units it cannot see.
    #[test]
    fn the_cognition_directory_travels_only_when_it_exists() {
        let frozen = contract(spec("qq:9", None), CONTRACT_SCHEMA).unwrap();
        let index = "- unit@1 [perception] card。正文按需读取：[tool:cognition.unit.read:1] {}";
        let with_index =
            ModelChildHandler::system_prompt(&frozen, &[], Some(index), ROLE_CONTRACT, None);
        assert!(with_index.contains("已安装的认知单元目录"), "{with_index}");
        assert!(with_index.contains(index), "{with_index}");
        // The authored prompt and the tool catalog still lead.
        assert!(with_index.starts_with(ROLE_CONTRACT));
        assert!(with_index.contains("you are the worker"));
        let without = ModelChildHandler::system_prompt(&frozen, &[], None, ROLE_CONTRACT, None);
        assert!(!without.contains("已安装的认知单元目录"), "{without}");
    }

    /// The child's role frame is content, not a constant.
    ///
    /// The unit that provides `cap.child-role-frame` speaks for the child;
    /// with nothing installed the compiled contract stays in force, and two
    /// distinct providers are an ambiguity the harness does not resolve.
    #[tokio::test]
    async fn the_childs_role_frame_comes_from_the_installed_unit() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-child-frame-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let packages = dir.join("frames");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::write(
            packages.join("frame.md"),
            "---\nid: test.child-frame\nversion: 1\nkind: awareness\ncapability_card: 角色框架\nprovides: [cap.child-role-frame]\n---\n你是一个只做一件事的 worker。\n",
        )
        .unwrap();
        let node = Arc::new(parking_lot::Mutex::new(
            shenko_node::Node::open(&dir.join("node")).unwrap(),
        ));
        let catalog = Arc::new(shenko_awareness_core::CognitionCatalog::new(node));
        shenko_awareness_core::install_dir(&catalog, &packages).unwrap();

        let supervisor = shenko_kernel::Supervisor::new(shenko_types::ids::RuntimeGeneration::default());
        supervisor.publish_services().await?;
        let _hook_plugin = supervisor
            .spawn(
                shenko_awareness_core::CognitionHookPlugin,
                Arc::clone(&catalog),
            )
            .await?;
        let ctx = supervisor.context().clone();
        let handler = ModelChildHandler::new(
            Arc::new(
                shenko_store::Store::open(dir.join("store.db"), dir.join("cas")).unwrap(),
            ),
            shenko_broker::broker::Broker::offline()?.1,
            ctx.clone(),
        )
        .unwrap();
        let frame = handler.role_frame().await;
        assert!(
            frame.contains("只做一件事的 worker"),
            "the installed unit speaks for the child: {frame}"
        );
        assert!(
            !frame.contains("第二条无限主动循环"),
            "the compiled contract is replaced, not appended: {frame}"
        );

        // With no catalog published, the compiled contract stays in force.
        let bare = cordis_core::Context::new();
        let handler = ModelChildHandler::new(
            Arc::new(
                shenko_store::Store::open(dir.join("store2.db"), dir.join("cas2")).unwrap(),
            ),
            shenko_broker::broker::Broker::offline()?.1,
            bare,
        )
        .unwrap();
        assert_eq!(handler.role_frame().await, ROLE_CONTRACT);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// Only the tools the runtime actually registered and the delegation
    /// granted name a call; nothing else is advertised.
    #[test]
    fn only_the_registered_grants_name_a_call() {
        use shenko_types::cognition::{CognitionCall, LIST_TOOL, READ_TOOL, TOOL_VERSION};
        let tool = |kind: &str, version: u32| (kind.to_string(), version, String::new());
        assert_eq!(
            cognition_grant(&[tool(READ_TOOL, TOOL_VERSION)]),
            Some(CognitionCall::Tool { read: true, list: false })
        );
        assert_eq!(
            cognition_grant(&[tool(LIST_TOOL, TOOL_VERSION)]),
            Some(CognitionCall::Tool { read: false, list: true })
        );
        assert_eq!(
            cognition_grant(&[tool(READ_TOOL, TOOL_VERSION), tool(LIST_TOOL, TOOL_VERSION)]),
            Some(CognitionCall::Tool { read: true, list: true })
        );
        // An allowed tool the registry does not hold, or another definition
        // version, is not a grant this child can use.
        assert_eq!(cognition_grant(&[tool(READ_TOOL, TOOL_VERSION + 1)]), None);
        assert_eq!(cognition_grant(&[]), None);
    }


    /// Normal producer path: fixed target and current grant alone do not
    /// authorize text when the literal grant permits only another kind.
    #[test]
    fn reply_intent_requires_authored_text_capability() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-text-grant-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(shenko_store::Store::open(dir.join("store.db"), dir.join("cas"))?);
        let (_, broker) = shenko_broker::broker::Broker::offline()?;
        let handler = ModelChildHandler::new(store, broker, cordis_core::Context::new())?;
        for allowed in [vec![], vec!["image".to_owned()], vec!["text".to_owned()]] {
            let mut authored = spec("qq:9", None);
            authored.reply_grant.as_mut().unwrap().allowed_message_types = allowed.clone();
            let frozen = contract(authored, CONTRACT_SCHEMA)?;
            let reply = handler.reply_intent(&frozen, &ModelChildReply { body: "Original reply".into() })?;
            assert_eq!(reply.is_some(), allowed.iter().any(|kind| kind == "text"));
            if let Some(reply) = reply {
                assert_eq!(reply.target, frozen.reply_target.unwrap());
                assert_eq!(reply.content, "Original reply");
                assert_eq!(reply.reply_grant_id, frozen.reply_grant.map(|grant| grant.grant_id));
            }
        }
        Ok(())
    }

}
