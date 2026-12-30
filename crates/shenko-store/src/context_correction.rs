//! Admission checks for a correction's new projection observation. The parent
//! seal remains its own immutable observation; a newer window never relabels it.
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::Value;
use shenko_types::{
    error::ShenkoError,
    object::{Digest, ObjectRef},
    ids::EntityId,
    subject::{ControlCorrectionDisposition, ControlInputReselection, ControlOutputRejection,
        ControlOutputReplacement, MAX_PINNED_CONTROL_CORRECTIONS, SubjectBranchHead, SubjectStep},
};

use crate::{Store, SubjectContextRef, store::storage_error};

fn invalid(reason: &str) -> ShenkoError {
    ShenkoError::conflict(format!("correction projection refused: {reason}"))
}

fn number(value: &Value, key: &str) -> Result<u64, ShenkoError> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("required projection count missing"))
}

fn messages(plan: &Value) -> Result<&Vec<Value>, ShenkoError> {
    plan.pointer("/payload/messages")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("frozen messages missing"))
}

fn partitions(plan: &Value) -> Result<(usize, usize, usize), ShenkoError> {
    let layout = plan
        .pointer("/context/payload_layout")
        .ok_or_else(|| invalid("schema-14 layout missing"))?;
    let prefix = usize::try_from(number(layout, "system_prefix_bytes")?)
        .map_err(|_| invalid("system prefix overflow"))?;
    let history = number(layout, "history_message_count")?;
    let idle = number(layout, "idle_message_count")?;
    let contribution = number(layout, "contribution_message_count")?;
    let fresh_boundary = match layout.get("fresh_turn_boundary") {
        None => false,
        Some(value) => value.as_bool().ok_or_else(|| invalid("invalid fresh turn boundary"))?,
    };
    let sections: Vec<shenko_types::subject::SystemPromptSection> = match layout.get("step_context_sections") {
        Some(value) => serde_json::from_value(value.clone())?,
        None => Vec::new(),
    };
    let step_context = !sections.is_empty();
    if step_context {
        let msg = history.checked_add(idle).and_then(|i| usize::try_from(i).ok())
            .and_then(|i| messages(plan).ok()?.get(i)).ok_or_else(|| invalid("missing step context"))?;
        let parts = msg["parts"].as_array().ok_or_else(|| invalid("missing step context parts"))?;
        let text = msg.pointer("/parts/0/text").and_then(Value::as_str).ok_or_else(|| invalid("missing step context text"))?;
        if msg["role"] != "user" || parts.len() != 1 || parts[0]["type"] != "text"
            || !shenko_types::subject::SystemPromptSection::covers(&sections, text) {
            return Err(invalid("invalid step context provenance"));
        }
    }
    let tail = history
        .checked_add(idle)
        .and_then(|value| value.checked_add(u64::from(step_context)))
        .and_then(|value| value.checked_add(contribution))
        .and_then(|value| value.checked_add(u64::from(fresh_boundary)))
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| invalid("message partition overflow"))?;
    let history = usize::try_from(history).map_err(|_| invalid("history count overflow"))?;
    let system = plan
        .pointer("/payload/system_prompt")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("frozen system material missing"))?;
    if idle > 1 || (fresh_boundary && idle != 0) || !system.is_char_boundary(prefix) || tail > messages(plan)?.len() {
        return Err(invalid("invalid UTF-8 prefix or message partitions"));
    }
    Ok((prefix, history, tail))
}

fn sealed_json(store: &Store, reference: &ObjectRef) -> Result<Value, ShenkoError> {
    let bytes = store.cas.read_object(&reference.digest)?;
    if reference.locator.is_empty()
        || bytes.len() as u64 != reference.bytes
        || Digest::blake3(&bytes) != reference.digest
    {
        return Err(ShenkoError::ObjectClosureIncomplete { missing_count: 1 });
    }
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(serde::Deserialize)]
struct SelectedEvent { event_id: EntityId }
#[derive(serde::Deserialize)]
struct CorrectionOrigin { parent_input_ref: ObjectRef }
#[derive(serde::Deserialize, Default)]
struct CorrectionContext {
    correction_observation: Option<CorrectionOrigin>,
    estimated_input_tokens: Option<u32>,
}
#[derive(serde::Deserialize)]
struct CorrectionParent { schema_version: u64, events: Vec<SelectedEvent>, #[serde(default)] context: CorrectionContext }

impl Store {
    fn correction_parent(&self, reference: &ObjectRef) -> Result<CorrectionParent, ShenkoError> {
        let bytes = self.obligation_object_bytes(reference).map_err(storage_error)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// A 400 is conclusive rejection, but says nothing about the tokenizer
    /// or the actual ceiling. Require progress against every complete seal
    /// in the correction chain.
    pub(crate) fn rejected_correction_limit(&self, previous: &SubjectStep) -> Result<u32, ShenkoError> {
        let plan = previous.input_plan_ref.as_ref().ok_or_else(|| invalid("rejected input missing"))?;
        if self.correction_parent(plan)?.context.correction_observation.is_none() {
            return Err(invalid("rejected input is not a correction"));
        }
        self.smallest_sealed_estimate(plan)?.ok_or_else(|| invalid("rejected input estimate missing"))?
            .checked_sub(1).filter(|limit| *limit > 0)
            .ok_or_else(|| invalid("cannot establish a smaller correction budget"))
    }

    /// The size a refused input should stay below when it is planned again.
    /// Without a sealed estimate nothing bounds it.
    pub(crate) fn rejected_input_target(&self, previous: &SubjectStep) -> Result<u32, ShenkoError> {
        let plan = previous.input_plan_ref.as_ref().ok_or_else(|| invalid("rejected input missing"))?;
        Ok(self.smallest_sealed_estimate(plan)?.map_or(u32::MAX, |estimate| estimate.saturating_sub(1).max(1)))
    }

    fn smallest_sealed_estimate(&self, plan: &ObjectRef) -> Result<Option<u32>, ShenkoError> {
        let mut current = self.correction_parent(plan)?.context;
        let Some(mut smallest) = current.estimated_input_tokens else { return Ok(None) };
        // Follow the bounded chain to the original request: every complete
        // seal in the chain constrains the next projection. A direct parent
        // alone would let a later larger seal mask an earlier smaller one,
        // and a rejected child's own limit could exceed its ancestor's.
        let mut depth = 0;
        while let Some(origin) = current.correction_observation {
            current = self.correction_parent(&origin.parent_input_ref)?.context;
            let Some(estimate) = current.estimated_input_tokens else { return Ok(None) };
            smallest = smallest.min(estimate);
            depth += 1;
            if depth > MAX_PINNED_CONTROL_CORRECTIONS {
                return Err(invalid("correction chain exceeds bounded depth"));
            }
        }
        Ok(Some(smallest))
    }

    /// Whether selectable interactive input arrived after the last reselection
    /// at this position. Each reselection moves the mark, so one arrival
    /// allows one more.
    pub fn refused_input_has_news(&self, agent: EntityId, step: &SubjectStep) -> Result<bool, ShenkoError> {
        #[derive(serde::Deserialize)]
        struct Mark { #[serde(default)] inbox_mark: i64 }
        let reference: Option<String> = self.ledger.conn.lock().query_row(
            "SELECT json_extract(data,'$.retry_reason_ref') FROM subject_steps
             WHERE branch_id=?1 AND step_no=?2 AND state='retired'
             AND json_extract(data,'$.retry_reason_ref.codec.name') IN ('SubjectInferenceReselection','SubjectContextReselection')
             ORDER BY updated_commit_seq DESC LIMIT 1",
            params![step.branch_id.0.to_string(), step.step_no], |row| row.get(0)).optional().map_err(storage_error)?;
        let Some(reference) = reference else { return Ok(false) };
        let mark: Mark = serde_json::from_slice(
            &self.obligation_object_bytes(&serde_json::from_str(&reference)?).map_err(storage_error)?)?;
        let plan = step.input_plan_ref.as_ref().ok_or_else(|| invalid("rejected input missing"))?;
        let selected: Vec<_> = self.correction_parent(plan)?.events.iter().map(|event| event.event_id).collect();
        self.ledger.conn.lock().prepare_cached(&format!("{}
            SELECT EXISTS(SELECT 1 FROM eligible e JOIN inbox_events i ON i.rowid=e.queued
                WHERE e.queued>?4 AND e.priority<=1 AND i.kind IN ('message','media_priority')
                AND e.event_id NOT IN (SELECT value FROM json_each(?5)))", crate::raw_session::PENDING_INBOX_ELIGIBLE))
            .map_err(storage_error)?
            .query_row(params![agent.to_string(), chrono::Utc::now().to_rfc3339(), "[]", mark.inbox_mark,
                serde_json::to_string(&selected)?], |row| row.get(0)).map_err(storage_error)
    }

    /// Plan R0 using durable input and exact parent-seal provenance. The
    /// atomic replacement validates this observation again under its lock.
    pub fn control_output_correction(&self, head: &SubjectBranchHead, previous: &SubjectStep, page_limit: usize)
        -> Result<ControlCorrectionDisposition, ShenkoError> {
        let conn = self.ledger.conn.lock();
        crate::store::checked_head(&conn, head)?;
        self.control_output_correction_at(&conn, head, previous, page_limit)
    }

    fn control_output_correction_at(&self, conn: &Connection, head: &SubjectBranchHead,
        previous: &SubjectStep, page_limit: usize) -> Result<ControlCorrectionDisposition, ShenkoError> {
        let page_limit = i64::try_from(page_limit).map_err(|_| invalid("input page limit too large"))?;
        if !self.recorded_model_outcome(previous)?.permits_control_correction() {
            return Err(invalid("unknown/nonterminal model outcome cannot replace its step"));
        }
        let parent_ref = previous.input_plan_ref.as_ref().ok_or_else(|| invalid("parent seal missing"))?;
        let parent = self.correction_parent(parent_ref)?;
        let current_format = matches!(parent.schema_version, 14..=20);
        let mut observation = parent.context.correction_observation;
        let mut prior_pinned_corrections = 0;
        while prior_pinned_corrections < MAX_PINNED_CONTROL_CORRECTIONS {
            let Some(previous) = observation else { break };
            observation = self.correction_parent(&previous.parent_input_ref)?.context.correction_observation;
            prior_pinned_corrections += 1;
        }
        let selected: Vec<_> = parent.events.iter().map(|event| event.event_id).collect();
        // 只有能在原批次恢复后进入下一页的交互输入，才会打断固定补写。
        let fresh: Option<String> = conn.prepare_cached(&format!("{}{}
            SELECT event_id FROM page WHERE priority=0
            AND event_id NOT IN (SELECT value FROM json_each(?3))
            ORDER BY source_round,queued LIMIT 1", crate::raw_session::PENDING_INBOX_ELIGIBLE,
                crate::raw_session::PENDING_INBOX_PAGE_SUFFIX))
            .map_err(storage_error)?
            .query_row(params![head.agent_id.to_string(), chrono::Utc::now().to_rfc3339(),
                serde_json::to_string(&selected)?, page_limit], |row| row.get(0)).optional().map_err(storage_error)?;
        let replacement = if let Some(id) = fresh {
            ControlOutputReplacement::ReselectInput { cause: ControlInputReselection::FreshInteractive {
                event_id: id.parse().map_err(storage_error)?,
            } }
        } else if prior_pinned_corrections >= MAX_PINNED_CONTROL_CORRECTIONS {
            ControlOutputReplacement::ReselectInput { cause: ControlInputReselection::CorrectionLimit }
        } else if !current_format {
            ControlOutputReplacement::ReselectInput { cause: ControlInputReselection::LegacyProjection }
        } else { ControlOutputReplacement::PinnedCorrection };
        Ok(ControlCorrectionDisposition { prior_pinned_corrections, replacement })
    }

    pub(crate) fn requeue_rejected_inputs(&self, tx: &Transaction<'_>,
        head: &SubjectBranchHead, previous: &SubjectStep) -> Result<(), ShenkoError> {
        let parent = self.correction_parent(previous.input_plan_ref.as_ref().ok_or_else(|| invalid("reselected parent seal missing"))?)?;
        let selected: Vec<_> = parent.events.iter().map(|event| event.event_id).collect();
        // Staging's consumed flag is only a delivery checkpoint, never an
        // acknowledgement. Re-open it atomically when its owner is retired;
        // already terminal dispositions remain terminal and raw is unchanged.
        tx.execute("WITH RECURSIVE lineage(branch_id, depth) AS (
                SELECT ?2, 0
                UNION ALL
                SELECT f.parent_branch_id, l.depth + 1
                FROM subject_branch_forks f
                JOIN lineage l ON f.branch_id = l.branch_id
                WHERE l.depth < (SELECT COUNT(*) FROM subject_branch_forks)
            )
            UPDATE inbox_events SET consumed=0
            WHERE agent_id=?1 AND event_id IN (
                SELECT value FROM json_each(?3))
              AND NOT EXISTS (SELECT 1 FROM subject_event_dispositions d
                JOIN lineage l ON l.branch_id = d.branch_id
                WHERE d.event_id=inbox_events.event_id
                  AND d.disposition!='\"deferred\"'
                  AND COALESCE(json_extract(d.disposition,'$.disposition'),'')!='deferred')",
            params![head.agent_id.to_string(), head.branch_id.0.to_string(), serde_json::to_string(&selected)?])
            .map_err(storage_error)?;
        Ok(())
    }

    pub(crate) fn validate_correction_projection(
        &self,
        tx: &Transaction<'_>,
        head: &SubjectBranchHead,
        previous: &SubjectStep,
        replacement: &SubjectStep,
        rejection: &ControlOutputRejection,
        page_limit: usize,
    ) -> Result<(), ShenkoError> {
        if rejection.schema_version == 3 {
            let observed = self.control_output_correction_at(tx, head, previous, page_limit)?;
            if rejection.correction.as_ref() != Some(&observed) {
                return Err(ShenkoError::ResnapshotRequired {
                    reason: "control correction input/attempt observation changed".into(),
                });
            }
            if matches!(observed.replacement, ControlOutputReplacement::ReselectInput { .. }) {
                // No new S0 exists yet. The old raw/input/outcome remains
                // immutable, and the ordinary Planned path will select it
                // together with newly admitted input under a new request.
                return Ok(());
            }
        }
        let next_ref = replacement
            .input_plan_ref
            .as_ref()
            .ok_or_else(|| invalid("replacement seal missing"))?;
        let next = sealed_json(self, next_ref)?;
        let parent_ref = previous
            .input_plan_ref
            .as_ref()
            .ok_or_else(|| invalid("parent seal missing"))?;
        let parent = sealed_json(self, parent_ref)?;
        let version = next.get("schema_version").and_then(Value::as_u64);
        if !crate::store::admitted_input_plan_schema(version)
            || version != parent.get("schema_version").and_then(Value::as_u64)
        {
            return Err(invalid(
                "correction cannot downgrade or reinterpret its parent's schema",
            ));
        }
        if !matches!(version, Some(14..=20)) {
            return Ok(());
        }
        if [next_ref, parent_ref].iter().any(|reference| {
            reference.store_namespace != "input_plans"
                || reference.codec.name != "subject_step_input"
                || Some(u64::from(reference.codec.major)) != version
        }) || next.get("step_id") != Some(&serde_json::to_value(replacement.step_id)?)
            || next.get("step_no").and_then(Value::as_u64) != Some(replacement.step_no)
            || next.get("request_id") == parent.get("request_id")
        {
            return Err(invalid("schema/request/step identity differs"));
        }
        let _: shenko_types::ids::EntityId = serde_json::from_value(
            next.get("request_id")
                .cloned()
                .ok_or_else(|| invalid("replacement request identity missing"))?,
        )?;
        let observation = next
            .pointer("/context/correction_observation")
            .ok_or_else(|| invalid("correction observation missing"))?;
        let old_source: SubjectContextRef = serde_json::from_value(
            parent
                .pointer("/context/source")
                .cloned()
                .ok_or_else(|| invalid("parent source missing"))?,
        )?;
        let new_source: SubjectContextRef = serde_json::from_value(
            next.pointer("/context/source")
                .cloned()
                .ok_or_else(|| invalid("new source missing"))?,
        )?;
        if observation.get("parent_input_ref") != Some(&serde_json::to_value(parent_ref)?)
            || observation.get("parent_source") != parent.pointer("/context/source")
            || old_source.scope_id != shenko_types::ids::EntityId(head.branch_id.0)
            || new_source.scope_id != old_source.scope_id
            || new_source.leaf_seq != old_source.leaf_seq
            || new_source.input_raw_event_ids != old_source.input_raw_event_ids
            || new_source.model_generation != old_source.model_generation
            || new_source.window_generation < old_source.window_generation
        {
            return Err(invalid("parent seal/raw scope boundary changed"));
        }
        for field in [
            "events",
            "provider_binding",
            "child_provider_bindings",
            "offered_tools",
            "direct_input_ids",
            "provider_selection",
            "identity",
            "identity_provider_revision",
            "hook_graph_ref",
            "contributions",
            "contribution_omissions",
            "contribution_tokens",
            "obligations",
            "reconciliation_docket",
            "attention",
            "semantic_wait",
        ] {
            if next.get(field) != parent.get(field) {
                return Err(invalid("pinned input material changed"));
            }
        }
        for field in ["system_prompt", "max_tokens", "tools", "native_options"] {
            let pointer = format!("/payload/{field}");
            if next.pointer(&pointer) != parent.pointer(&pointer) {
                return Err(invalid("pinned wire material changed"));
            }
        }
        for field in [
            "profile_digest",
            "capabilities",
            "reserved_output_tokens",
            "token_counter",
            "policy_contract",
        ] {
            let pointer = format!("/context/{field}");
            if next.pointer(&pointer) != parent.pointer(&pointer) {
                return Err(invalid("pinned context binding changed"));
            }
        }
        let (parent_prefix, parent_history, parent_tail) = partitions(&parent)?;
        let (next_prefix, next_history, next_tail) = partitions(&next)?;
        let parent_messages = messages(&parent)?;
        let next_messages = messages(&next)?;
        for field in ["message_timestamps", "native_history_reasoning", "native_history_tools", "require_output_end"] {
            let path = format!("/context/payload_layout/{field}");
            let old = parent.pointer(&path);
            let new = next.pointer(&path);
            if [old, new].into_iter().flatten().any(|value| !value.is_boolean())
                || old.and_then(Value::as_bool).unwrap_or(false) != new.and_then(Value::as_bool).unwrap_or(false)
            {
                return Err(invalid("original message projection changed"));
            }
        }
        for field in ["system_sections", "step_context_sections"] {
            let path = format!("/context/payload_layout/{field}");
            if parent.pointer(&path) != next.pointer(&path) {
                return Err(invalid("pinned prompt provenance changed"));
            }
        }
        let boundary = "/context/payload_layout/fresh_turn_boundary";
        if parent.pointer(boundary).and_then(Value::as_bool).unwrap_or(false)
            != next.pointer(boundary).and_then(Value::as_bool).unwrap_or(false)
            || parent_prefix != next_prefix
            || parent_messages[parent_history..parent_tail]
                != next_messages[next_history..next_tail]
        {
            return Err(invalid("original turn boundary or contribution material changed"));
        }
        for field in ["idle_message_count", "contribution_message_count"] {
            let pointer = format!("/context/payload_layout/{field}");
            if next.pointer(&pointer) != parent.pointer(&pointer) {
                return Err(invalid("retained message boundary changed"));
            }
        }
        let output_ref = previous
            .model_result_ref
            .as_ref()
            .ok_or_else(|| invalid("parent model text missing"))?;
        let output = self.cas.read_object(&output_ref.digest)?;
        if output.len() as u64 != output_ref.bytes || Digest::blake3(&output) != output_ref.digest {
            return Err(ShenkoError::ObjectClosureIncomplete { missing_count: 1 });
        }
        let output = String::from_utf8(output).map_err(storage_error)?;
        let mut tail = parent_messages[parent_tail..].to_vec();
        let native = parent.pointer("/context/payload_layout/native_history_reasoning") == Some(&Value::Bool(true));
        let tools = parent.pointer("/context/payload_layout/native_history_tools") == Some(&Value::Bool(true));
        tail.extend(crate::control_correction_messages(&self.recorded_model_outcome(previous)?, &output, tools, native, rejection));
        if next_messages[next_tail..] != tail
            || observation
                .get("tail_message_count")
                .and_then(Value::as_u64)
                != Some(tail.len() as u64)
            || observation.get("tail_digest")
                != Some(&serde_json::to_value(Digest::blake3(&serde_json::to_vec(
                    &tail,
                )?))?)
        {
            return Err(invalid(
                "correction tail is not the complete original text and feedback",
            ));
        }
        let context = next
            .get("context")
            .ok_or_else(|| invalid("context missing"))?;
        let estimate = number(context, "estimated_input_tokens")?;
        let budget = number(context, "budget_input_tokens")?;
        let output = number(context, "reserved_output_tokens")?;
        let next_max_tokens = next.pointer("/payload/max_tokens").and_then(Value::as_u64);
        let parent_max_tokens = parent.pointer("/payload/max_tokens").and_then(Value::as_u64);
        if budget < estimate
            || next_max_tokens != parent_max_tokens
            || next_max_tokens.is_some_and(|max| max != output)
        {
            return Err(invalid(
                "final estimate/charged budget/output reservation disagree",
            ));
        }
        if let Some(limit) = next
            .pointer("/context/capabilities/max_context_tokens")
            .and_then(Value::as_u64)
        {
            if limit == 0 || budget.checked_add(output).is_none_or(|total| total > limit) {
                return Err(invalid(
                    "corrected request exceeds the served context limit",
                ));
            }
            let has_image = next_messages
                .iter()
                .filter_map(|message| message.get("parts").and_then(Value::as_array))
                .flatten()
                .any(|part| part.get("type").and_then(Value::as_str) == Some("image"));
            if has_image
                && next
                    .pointer("/context/capabilities/vision/max_image_context")
                    .and_then(Value::as_u64)
                    .is_none_or(|limit| {
                        budget.checked_add(output).is_none_or(|total| total > limit)
                    })
            {
                return Err(invalid(
                    "corrected image request exceeds the observed vision envelope",
                ));
            }
        }
        match observation.get("new_execution_projection") {
            Some(Value::Null) => {
                if next.pointer("/context/source") != parent.pointer("/context/source")
                    || parent_messages[..parent_history] != next_messages[..next_history]
                    || next.pointer("/context/unfinished_call_ids")
                        != parent.pointer("/context/unfinished_call_ids")
                    || next.pointer("/context/payload_layout/vision_tokens")
                        != parent.pointer("/context/payload_layout/vision_tokens")
                {
                    return Err(invalid(
                        "retained projection reinterprets the parent's observation",
                    ));
                }
            }
            Some(value) if Some(value) == next.pointer("/context/source") => {
                let current_seq: i64 = tx
                    .query_row("SELECT COALESCE(MAX(seq),0) FROM commit_log", [], |row| {
                        row.get(0)
                    })
                    .map_err(storage_error)?;
                let profile: Option<(i64, Option<String>)> = tx.query_row(
                    "SELECT model_generation,profile_digest FROM context_window_scopes WHERE scope_id=?1",
                    params![new_source.scope_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)),
                ).optional().map_err(storage_error)?;
                // The boundary check needs four scalar fields of the head body;
                // extract them in SQL rather than decoding the whole body.
                let window: Option<(String, i64, HeadBodyFields)> = tx.query_row(
                    "SELECT window_id,generation,
                            CASE WHEN json_type(body,'$.id')='text' THEN json_extract(body,'$.id') END,
                            CASE WHEN json_type(body,'$.generation')='integer' THEN json_extract(body,'$.generation') END,
                            CASE WHEN json_type(body,'$.model_generation')='integer' THEN json_extract(body,'$.model_generation') END,
                            CASE WHEN json_type(body,'$.covers_through')='integer' THEN json_extract(body,'$.covers_through') END
                     FROM context_windows WHERE scope_id=?1 ORDER BY generation DESC LIMIT 1",
                    params![new_source.scope_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, HeadBodyFields {
                        id: row.get(2)?,
                        generation: row.get(3)?,
                        model_generation: row.get(4)?,
                        covers_through: row.get(5)?,
                    })),
                ).optional().map_err(storage_error)?;
                let digest = next
                    .pointer("/context/profile_digest")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("profile digest missing"))?;
                if u64::try_from(current_seq).ok() != Some(new_source.source_commit_seq)
                    || profile
                        != Some((
                            i64::try_from(new_source.model_generation).map_err(storage_error)?,
                            Some(digest.into()),
                        ))
                    || window.as_ref().is_none_or(|(id, generation, _)| {
                        id != &new_source.window_id.to_string()
                            || u64::try_from(*generation).ok() != Some(new_source.window_generation)
                    })
                {
                    return Err(ShenkoError::ResnapshotRequired {
                        reason: "correction execution observation/window/model moved before R0; original result retained".into(),
                    });
                }
                let (_, _, window_body) =
                    window.ok_or_else(|| invalid("current window missing"))?;
                let as_u64 = |value: Option<i64>| value.and_then(|value| u64::try_from(value).ok());
                if window_body.id.as_deref() != Some(new_source.window_id.to_string().as_str())
                    || as_u64(window_body.generation) != Some(new_source.window_generation)
                    || as_u64(window_body.model_generation) != Some(new_source.model_generation)
                    || as_u64(window_body.covers_through)
                        .is_some_and(|through| {
                            new_source.leaf_seq.is_none_or(|leaf| through > leaf)
                        })
                {
                    return Err(invalid(
                        "current window differs from the original raw/model boundary",
                    ));
                }
            }
            _ => return Err(invalid("new execution observation is not explicitly bound")),
        }
        Ok(())
    }
}

/// Scalar fields of a context window head body read by the R0 boundary check.
struct HeadBodyFields {
    id: Option<String>,
    generation: Option<i64>,
    model_generation: Option<i64>,
    covers_through: Option<i64>,
}
