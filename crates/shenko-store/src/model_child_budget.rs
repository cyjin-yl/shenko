//! Finite-child spending is part of the existing task/T1 ledger. A nested
//! allocation is charged in full when its task is admitted; completion,
//! cancellation and Unknown never refund that allocation.
use anyhow::{Context as _, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use shenko_types::{
    evidence::EvidenceReceipt,
    ids::EntityId,
    object::{Digest, ObjectRef},
    operation::{AttemptRecord, EffectStatus, OperationRecord, OperationState},
    output::{ModelChildBudget, ModelChildTool},
    task::{TaskOwner, TaskRecord},
};

use crate::{
    Store,
    external::{MODEL_CHILD_KIND, MODEL_CHILD_STEP_OPERATION},
};

pub(crate) const BUDGET_USAGE: &str = "model_child_budget_usage";
pub(crate) const TOOL_REFUSALS: &str = "model_child_tool_refusals";
/// Answers to tool calls that had no installed tool, keyed by subtask identity.
pub(crate) const UNEXECUTED_TOOLS: &str = "model_child_unexecuted_tools";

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
    EntityId(uuid::Uuid::from_bytes(bytes))
}

/// The durable subtask identity of one tool call. It is derived from the
/// call identity alone, so a restarted run and a continued discussion read
/// the very same subtask instead of executing the tool twice.
pub fn child_tool_task_id(call_id: &str) -> EntityId {
    derived_id("shenko.model-child.tool", &[call_id])
}
pub(crate) const CONTINUATION_RESERVATIONS: &str = "model_child_continuation_reservations";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelChildBudgetUsage {
    pub reserved_tokens: u64,
    pub reserved_tool_calls: u32,
    pub steps: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
#[error(
    "model child budget exhausted: requested {requested_tokens} tokens / {requested_tool_calls} tool calls; remaining {remaining_tokens} tokens / {remaining_tool_calls} tool calls"
)]
#[serde(deny_unknown_fields)]
pub struct ModelChildBudgetExceeded {
    pub requested_tokens: u64,
    pub requested_tool_calls: u32,
    pub remaining_tokens: u64,
    pub remaining_tool_calls: u32,
}

impl ModelChildBudgetUsage {
    pub(crate) fn charge(
        &mut self,
        budget: &ModelChildBudget,
        tokens: u64,
        calls: u32,
    ) -> std::result::Result<(), ModelChildBudgetExceeded> {
        let remaining_tokens = budget.max_total_tokens.saturating_sub(self.reserved_tokens);
        let remaining_tool_calls = budget
            .max_tool_calls
            .saturating_sub(self.reserved_tool_calls);
        if tokens > remaining_tokens
            || calls > remaining_tool_calls
            || self.reserved_tokens > budget.max_total_tokens
            || self.reserved_tool_calls > budget.max_tool_calls
        {
            return Err(ModelChildBudgetExceeded {
                requested_tokens: tokens,
                requested_tool_calls: calls,
                remaining_tokens,
                remaining_tool_calls,
            });
        }
        self.reserved_tokens += tokens;
        self.reserved_tool_calls += calls;
        Ok(())
    }
}

impl Store {
    pub(crate) fn read_model_child_object(&self, object: &ObjectRef) -> Result<serde_json::Value> {
        let bytes = self.cas.read_object(&object.digest)?;
        ensure!(
            bytes.len() as u64 == object.bytes && Digest::blake3(&bytes) == object.digest,
            "model child budget input closure mismatch"
        );
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub(crate) fn model_child_contract(&self, task: &TaskRecord) -> Result<serde_json::Value> {
        ensure!(
            task.kind == MODEL_CHILD_KIND,
            "budget owner is not a model child"
        );
        let input = self.read_model_child_object(&task.input_ref)?;
        if task
            .memos
            .get(crate::child::NATIVE_INPUT)
            .and_then(|value| value.as_str())
            == Some("object")
        {
            return Ok(input);
        }
        input
            .get("delegated_task_intents")
            .and_then(|value| value.as_array())
            .and_then(|intents| {
                intents.iter().find(|intent| {
                    intent.get("intent_id") == Some(&serde_json::json!(task.task_id))
                })
            })
            .and_then(|intent| intent.pointer("/definition/input"))
            .cloned()
            .context("model child budget has no frozen delegation")
    }

    pub(crate) fn model_child_budget(&self, task: &TaskRecord) -> Result<ModelChildBudget> {
        let contract = self.model_child_contract(task)?;
        let budget: ModelChildBudget = serde_json::from_value(
            contract
                .get("budget")
                .context("model child lacks frozen budget")?
                .clone(),
        )?;
        ensure!(budget.is_finite(), "model child budget is not finite");
        Ok(budget)
    }

    /// The nearest model child above a task: the direct owner of a tool call,
    /// or the child whose shell made it. `None` when no model child owns the
    /// task.
    pub fn model_child_above(&self, task_id: EntityId) -> Result<Option<TaskRecord>> {
        let mut task = self.get_task(task_id)?.context("task missing")?;
        for _ in 0..64 {
            let TaskOwner::Task { id } = task.owner else {
                return Ok(None);
            };
            task = self.get_task(id)?.context("task owner missing")?;
            if task.kind == MODEL_CHILD_KIND {
                return Ok(Some(task));
            }
        }
        Ok(None)
    }

    pub(crate) fn model_child_system_prompt_from_task(
        &self,
        task: &TaskRecord,
    ) -> Result<String> {
        let contract = self.model_child_contract(task)?;
        let prompt = contract
            .pointer("/spec/system_prompt")
            .and_then(serde_json::Value::as_str)
            .context("model child lacks frozen system_prompt")?;
        ensure!(
            !prompt.trim().is_empty() && prompt.len() <= 64 * 1024,
            "model child frozen system_prompt is invalid"
        );
        Ok(prompt.to_owned())
    }

    /// The frozen `system_prompt` of an existing terminal model child task
    /// owned by `agent_id`, or `None` when not found or not eligible.
    pub fn model_child_system_prompt(
        &self,
        agent_id: EntityId,
        task_id: EntityId,
    ) -> Result<Option<String>> {
        let Some(task) = self.get_task(task_id)? else {
            return Ok(None);
        };
        if task.kind != MODEL_CHILD_KIND || task.agent_id != agent_id || !task.is_terminal() {
            return Ok(None);
        }
        Ok(Some(self.model_child_system_prompt_from_task(&task)?))
    }

    pub(crate) fn model_child_tools_from_task(
        &self,
        task: &TaskRecord,
    ) -> Result<Vec<ModelChildTool>> {
        let contract = self.model_child_contract(task)?;
        let Some(tools) = contract.pointer("/spec/tools") else {
            return Ok(vec![]);
        };
        if tools.is_null() {
            return Ok(vec![]);
        }
        Ok(serde_json::from_value(tools.clone())?)
    }

    /// The frozen tools of an existing model child task, or `None` when the
    /// task does not exist or is not a model child.
    pub fn model_child_tools(&self, task_id: EntityId) -> Result<Option<Vec<ModelChildTool>>> {
        let Some(task) = self.get_task(task_id)? else {
            return Ok(None);
        };
        if task.kind != MODEL_CHILD_KIND {
            return Ok(None);
        }
        Ok(Some(self.model_child_tools_from_task(&task)?))
    }

    /// The nearest model child above a task, and the tools its sealed contract
    /// grants it.
    pub fn granting_model_child(
        &self,
        task_id: EntityId,
    ) -> Result<Option<(EntityId, Vec<ModelChildTool>)>> {
        let Some(child) = self.model_child_above(task_id)? else {
            return Ok(None);
        };
        Ok(Some((child.task_id, self.model_child_tools_from_task(&child)?)))
    }

    pub fn model_child_budget_usage(&self, task_id: EntityId) -> Result<ModelChildBudgetUsage> {
        let conn = self.ledger.conn.lock();
        let task = crate::child::read_task(&conn, task_id)?.context("model child task missing")?;
        self.model_child_budget_usage_tx(&conn, &task)
    }

    /// Reconciled budget usage of this run alone, excluding allocations
    /// transferred to continuation runs.
    pub fn model_child_own_budget_usage(&self, task_id: EntityId) -> Result<ModelChildBudgetUsage> {
        let conn = self.ledger.conn.lock();
        let task = crate::child::read_task(&conn, task_id)?.context("model child task missing")?;
        self.model_child_own_budget_usage_tx(&conn, &task)
    }

    /// Current durable remainder for a new continuation. The immutable result
    /// reports what remained when the original run ended; this read additionally
    /// includes allocations already transferred to other continuation tasks.
    pub fn model_child_continuation_remaining_budget(
        &self,
        task_id: EntityId,
    ) -> Result<ModelChildBudget> {
        let conn = self.ledger.conn.lock();
        let task =
            crate::child::read_task(&conn, task_id)?.context("continued child task missing")?;
        ensure!(
            task.is_terminal(),
            "continuation requires a finished model child"
        );
        let mut budget = self.model_child_budget(&task)?;
        let usage = self.model_child_budget_usage_tx(&conn, &task)?;
        budget.max_total_tokens = budget
            .max_total_tokens
            .saturating_sub(usage.reserved_tokens);
        budget.max_tool_calls = budget
            .max_tool_calls
            .saturating_sub(usage.reserved_tool_calls);
        Ok(budget)
    }

    pub(crate) fn model_child_continuation_reservations_tx(
        &self,
        conn: &Connection,
        task: &TaskRecord,
    ) -> Result<std::collections::BTreeMap<EntityId, ModelChildBudget>> {
        if let Some(value) = task.memos.get(CONTINUATION_RESERVATIONS) {
            let reservations: std::collections::BTreeMap<EntityId, ModelChildBudget> =
                serde_json::from_value(value.clone())?;
            ensure!(
                reservations.values().all(ModelChildBudget::is_finite),
                "invalid frozen continuation allocation"
            );
            return Ok(reservations);
        }
        // Before durable continuation debits existed, the admitted task is the
        // reservation evidence. Count its whole original allocation even when
        // it failed, was cancelled, or has an unresolved provider request.
        let mut reservations = std::collections::BTreeMap::new();
        let mut query = conn.prepare(
            "SELECT intent_id FROM subject_intents WHERE kind='delegation' AND json_extract(payload,'$.definition.kind')=?1 AND json_extract(payload,'$.definition.input.continued_from')=?2"
        )?;
        for row in query.query_map(params![MODEL_CHILD_KIND, task.task_id.to_string()], |row| {
            row.get::<_, String>(0)
        })? {
            let id: EntityId = row?.parse()?;
            let child = crate::child::read_task(conn, id)?
                .context("continuation allocation has no original task")?;
            let contract = self.model_child_contract(&child)?;
            ensure!(
                contract.get("continued_from") == Some(&serde_json::json!(task.task_id)),
                "continuation allocation differs from its original frozen contract"
            );
            let budget: ModelChildBudget = serde_json::from_value(
                contract
                    .get("budget")
                    .context("continued child lacks frozen budget")?
                    .clone(),
            )?;
            ensure!(budget.is_finite(), "continued child budget is not finite");
            reservations.insert(id, budget);
        }
        Ok(reservations)
    }

    pub fn model_child_tool_refusal(
        &self,
        parent_id: EntityId,
        tool_task_id: EntityId,
    ) -> Result<Option<ModelChildBudgetExceeded>> {
        let conn = self.ledger.conn.lock();
        let task =
            crate::child::read_task(&conn, parent_id)?.context("model child task missing")?;
        task.memos
            .get(TOOL_REFUSALS)
            .and_then(|value| value.get(tool_task_id.to_string()))
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(Into::into)
    }

    /// The answer kept by [`Store::record_unexecuted_child_tool`].
    pub fn unexecuted_child_tool(&self, parent_id: EntityId, tool_task_id: EntityId) -> Result<Option<serde_json::Value>> {
        let conn = self.ledger.conn.lock();
        let task = crate::child::read_task(&conn, parent_id)?.context("model child task missing")?;
        Ok(task.memos.get(UNEXECUTED_TOOLS).and_then(|answers| answers.get(tool_task_id.to_string())).cloned())
    }

    /// Gross reservations charged at T1 / nested-child admission before
    /// reconciling resolved steps back to observed token usage.
    pub(crate) fn model_child_gross_budget_usage_tx(
        &self,
        conn: &Connection,
        task: &TaskRecord,
    ) -> Result<ModelChildBudgetUsage> {
        if let Some(value) = task.memos.get(BUDGET_USAGE) {
            return Ok(serde_json::from_value(value.clone())?);
        }
        // Existing installations acquire their initial balance from original
        // T1s and frozen child allocations, including unresolved operations.
        // A corrupt object fails closed; it is never silently counted as zero.
        let mut usage = ModelChildBudgetUsage::default();
        let mut query = conn.prepare("SELECT data FROM operations WHERE json_extract(data,'$.task_id')=?1 AND json_extract(data,'$.operation_name')=?2")?;
        for row in query.query_map(
            params![task.task_id.to_string(), MODEL_CHILD_STEP_OPERATION],
            |row| row.get::<_, String>(0),
        )? {
            let operation: OperationRecord = serde_json::from_str(&row?)?;
            let step = self.read_model_child_object(&operation.final_input_ref)?;
            let tokens = step
                .get("max_tokens")
                .and_then(|value| value.as_u64())
                .context("original model child T1 lacks max_tokens")?;
            usage.reserved_tokens = usage
                .reserved_tokens
                .checked_add(tokens)
                .context("model child token reservation overflow")?;
            usage.steps = usage
                .steps
                .checked_add(1)
                .context("model child step reservation overflow")?;
        }
        let mut children =
            conn.prepare("SELECT data FROM tasks WHERE json_extract(data,'$.owner.id')=?1")?;
        for row in
            children.query_map([task.task_id.to_string()], |row| row.get::<_, String>(0))?
        {
            let child: TaskRecord = serde_json::from_str(&row?)?;
            if child.owner != (TaskOwner::Task { id: task.task_id }) {
                continue;
            }
            let (tokens, calls) =
                self.model_child_tool_charge(&child.kind, &child.input_ref)?;
            usage.reserved_tokens = usage
                .reserved_tokens
                .checked_add(tokens)
                .context("model child token reservation overflow")?;
            usage.reserved_tool_calls = usage
                .reserved_tool_calls
                .checked_add(calls)
                .context("model child tool reservation overflow")?;
        }
        Ok(usage)
    }

    /// Unused reserved tokens that may be released from resolved step
    /// operations with durable terminal receipts.
    ///
    /// Strict K5 invariant: in-flight steps, reconciling/unknown steps,
    /// conflicted outcomes, and resolved steps without observed provider
    /// `output_tokens` retain their full `step.max_tokens` reservation.
    fn model_child_reconciled_step_release_tx(
        &self,
        conn: &Connection,
        task: &TaskRecord,
    ) -> Result<u64> {
        let mut released = 0u64;
        let mut query = conn.prepare(
            "SELECT data FROM operations WHERE json_extract(data,'$.task_id')=?1 AND json_extract(data,'$.operation_name')=?2",
        )?;
        for row in query.query_map(
            params![task.task_id.to_string(), MODEL_CHILD_STEP_OPERATION],
            |row| row.get::<_, String>(0),
        )? {
            let operation: OperationRecord = serde_json::from_str(&row?)?;
            if operation.state != OperationState::Resolved || operation.outcome_conflict {
                continue;
            }
            let step = self.read_model_child_object(&operation.final_input_ref)?;
            let reserved = step
                .get("max_tokens")
                .and_then(|value| value.as_u64())
                .context("original model child T1 lacks max_tokens")?;
            let step_release = match operation.effect_status {
                EffectStatus::None => reserved,
                EffectStatus::Complete => {
                    let attempt_data: Option<String> = conn
                        .query_row(
                            "SELECT data FROM attempts WHERE operation_id=?1 ORDER BY rowid LIMIT 1",
                            [operation.operation_id.to_string()],
                            |row| row.get(0),
                        )
                        .ok();
                    let Some(attempt_data) = attempt_data else {
                        continue;
                    };
                    let attempt: AttemptRecord = serde_json::from_str(&attempt_data)?;
                    let Some(receipt_id) = attempt.final_receipt_id else {
                        continue;
                    };
                    let evidence_data: Option<String> = conn
                        .query_row(
                            "SELECT data FROM evidence_receipts WHERE receipt_id=?1",
                            [receipt_id.to_string()],
                            |row| row.get(0),
                        )
                        .ok();
                    let Some(evidence_data) = evidence_data else {
                        continue;
                    };
                    let evidence: EvidenceReceipt = serde_json::from_str(&evidence_data)?;
                    let Some(normalized_ref) = evidence.normalized_ref.as_ref() else {
                        continue;
                    };
                    let record = self.read_model_child_object(normalized_ref)?;
                    match record
                        .pointer("/usage/output_tokens")
                        .and_then(|value| value.as_u64())
                    {
                        Some(actual) => reserved.saturating_sub(actual),
                        None => 0,
                    }
                }
                EffectStatus::Unknown | EffectStatus::Partial => 0,
            };
            released = released
                .checked_add(step_release)
                .context("model child reconciled token release overflow")?;
        }
        Ok(released)
    }

    pub(crate) fn model_child_own_budget_usage_tx(
        &self,
        conn: &Connection,
        task: &TaskRecord,
    ) -> Result<ModelChildBudgetUsage> {
        let mut usage = self.model_child_gross_budget_usage_tx(conn, task)?;
        let released = self.model_child_reconciled_step_release_tx(conn, task)?;
        usage.reserved_tokens = usage.reserved_tokens.saturating_sub(released);
        Ok(usage)
    }

    pub(crate) fn model_child_budget_usage_tx(
        &self,
        conn: &Connection,
        task: &TaskRecord,
    ) -> Result<ModelChildBudgetUsage> {
        let mut usage = self.model_child_own_budget_usage_tx(conn, task)?;
        for budget in self
            .model_child_continuation_reservations_tx(conn, task)?
            .values()
        {
            usage.reserved_tokens = usage
                .reserved_tokens
                .checked_add(budget.max_total_tokens)
                .context("model child continuation token reservation overflow")?;
            usage.reserved_tool_calls = usage
                .reserved_tool_calls
                .checked_add(budget.max_tool_calls)
                .context("model child continuation tool reservation overflow")?;
        }
        Ok(usage)
    }

    pub(crate) fn model_child_tool_charge(
        &self,
        kind: &str,
        input: &ObjectRef,
    ) -> Result<(u64, u32)> {
        if kind != MODEL_CHILD_KIND {
            return Ok((0, 1));
        }
        let contract = self.read_model_child_object(input)?;
        let budget: ModelChildBudget = serde_json::from_value(
            contract
                .get("budget")
                .context("nested child lacks frozen budget")?
                .clone(),
        )?;
        ensure!(
            budget.is_finite(),
            "nested model child budget is not finite"
        );
        Ok((
            budget.max_total_tokens,
            budget
                .max_tool_calls
                .checked_add(1)
                .context("nested model child tool allocation overflow")?,
        ))
    }
}
