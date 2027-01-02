//! Canonical native T2: apply one frozen completion, never execute its attempt.
//!
//! 完成、交付和中断本地等待共用冻结与恢复路径。
//! 原操作、尝试和 E1 是只读条件。仅写目标任务，普通子任务收敛后才写结果和收件事件。
use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use shenko_types::{
    authority::{CommitAdmission, CommitAuthorityGrant},
    commit::{CommitRef, UpdatedEntity},
    error::{ControlPreparationRecord, ShenkoError},
    evidence::EvidenceReceipt,
    ids::{EntityId, RecordRevision},
    object::{Digest, ObjectRef},
    operation::{
        AttemptDispatchStage, AttemptRecord, EffectStatus, OperationOutcome, OperationRecord,
        OperationState,
    },
    subject::{SubjectBranchHead, SubjectMode},
    task::{RunMode, TaskInvocation, TaskOutcome, TaskOwner, TaskRecord, TaskResult, TaskState},
};

use crate::{
    Store,
    authority::{AuthorityReservation, admission_materialized},
    child::{
        COGNITION_IMPORTED, CompletionMemo, NATIVE_COMPLETION, NATIVE_OPERATION_ID, NATIVE_PARK,
        NATIVE_RECOVERY, NATIVE_RESULT_ID, NATIVE_SETTLEMENT_ONLY, memo_flag, memo_uuid,
    },
    control_transition::{
        Cell, MAX_IMAGE_BYTES, NATIVE_ANCESTRY_READ_SCHEMA, NATIVE_DIRECT_COMPLETION_READ_SCHEMA, NATIVE_OPERATION_READ_SCHEMA,
        NATIVE_SUBJECT_READ_SCHEMA, NativeAncestry, NativeReadSelector, PreparedTransition,
        RowTransition, RowTransitionInput, TableTransition,
    },
    native_facts::{
        CanonicalFact, NativeErrorDomain, column, narrow_task_read, same, source_error,
        validate_task_read,
    },
    store::{commit_error, storage_error},
};

pub(crate) const CODEC: &str = "store-native-t2-transition";
pub(crate) const DIRECT_COMPLETION_CODEC_MAJOR: u32 = 6;

pub(crate) fn allows_head_progress(reference: &ObjectRef) -> bool {
    reference.codec.name == CODEC && matches!(reference.codec.major, 5 | DIRECT_COMPLETION_CODEC_MAJOR)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub(crate) enum NativeT2Phase {
    #[serde(rename = "native.complete")]
    Complete { invocation: TaskInvocation },
    #[serde(rename = "native.finish")]
    Finish,
    #[serde(rename = "native.interrupt_wait")]
    InterruptWait { expected_revision: RecordRevision, reason: String },
}

impl NativeT2Phase {
    fn kind(&self) -> &'static str {
        match self {
            Self::Complete { .. } => "native.complete",
            Self::Finish => "native.finish",
            Self::InterruptWait { .. } => "native.interrupt_wait",
        }
    }

    fn position(&self, task: &TaskRecord) -> String {
        let phase = match self {
            Self::Complete { .. } => "complete",
            Self::Finish => "finish",
            Self::InterruptWait { .. } => "interrupt",
        };
        format!("task/{}/{phase}/{}", task.task_id, task.record_revision.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeT2Plan {
    phase: NativeT2Phase,
    task: TaskRecord,
    completion: CompletionMemo,
    operation: OperationRecord,
    attempt: AttemptRecord,
    evidence: EvidenceReceipt,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeT2Transition {
    rows: RowTransition,
    plan: NativeT2Plan,
    result: Option<TaskResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evidence_fact: Option<ObjectRef>,
}

pub(crate) enum NativeApplyMode {
    Current { fresh: bool },
    Prepared,
    Learned,
}

fn invalid(reason: impl std::fmt::Display) -> ShenkoError {
    ShenkoError::other(format!("invalid canonical native T2: {reason}"))
}

fn conflict(reason: impl std::fmt::Display) -> ShenkoError {
    ShenkoError::conflict(format!("canonical native T2: {reason}"))
}

pub const LEGACY_NATIVE_FAILED_REASON: &str = "native operation failed; inspect sealed evidence";
pub const MAX_NATIVE_FAILED_REASON_CHARS: usize = 300;
const MAX_RAW_FAILURE_SUMMARY_BYTES: u64 = 512 * 1024;

pub(crate) fn parse_bounded_raw_json(raw: &ObjectRef, bytes: &[u8]) -> Option<serde_json::Value> {
    if raw.bytes > MAX_RAW_FAILURE_SUMMARY_BYTES
        || !raw.media_type.eq_ignore_ascii_case("application/json")
    {
        return None;
    }
    serde_json::from_slice(bytes).ok()
}

fn redact_data_urls(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(pos) = rest.find("data:") {
        let candidate = &rest[pos..];
        if let Some(b64) = candidate.find(";base64,")
            && b64 <= 64
            && !candidate[..b64].chars().any(char::is_whitespace)
        {
            if out.is_empty() {
                out.reserve(text.len());
            }
            out.push_str(&rest[..pos]);
            out.push_str("<binary omitted>");
            let after = &candidate[b64 + ";base64,".len()..];
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '_' | '-')))
                .unwrap_or(after.len());
            rest = &after[end..];
        } else {
            if !out.is_empty() {
                out.push_str(&rest[..pos + 5]);
            }
            rest = &rest[pos + 5..];
        }
    }
    if out.is_empty() {
        return text.to_owned();
    }
    out.push_str(rest);
    out
}

fn redact_secret_tokens(text: &str) -> String {
    let redacted = crate::raw_session::redact_journal_text(&redact_data_urls(text));
    const PREFIXES: &[(&str, usize)] = &[
        ("github_pat_", 16),
        ("ghp_", 12),
        ("gho_", 12),
        ("ghu_", 12),
        ("ghs_", 12),
        ("ghr_", 12),
        ("xoxb-", 12),
        ("xoxp-", 12),
        ("AIza", 16),
        ("AKIA", 16),
        ("sk-", 20),
    ];
    let mut out = String::with_capacity(redacted.len());
    let mut i = 0;
    let bytes = redacted.as_bytes();
    while i < bytes.len() {
        let rest = &redacted[i..];
        let at_boundary = i == 0
            || !redacted[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let matched = at_boundary.then(|| {
            PREFIXES.iter().find_map(|&(prefix, min_len)| {
                if !rest.starts_with(prefix) {
                    return None;
                }
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
                    .unwrap_or(rest.len());
                (end >= min_len).then_some(end)
            })
        }).flatten();
        if let Some(len) = matched {
            out.push_str("<redacted>");
            i += len;
        } else {
            let Some(ch) = rest.chars().next() else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn collapse_single_line(raw: &str) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in raw.chars() {
        let ch = if ch == '\0' || ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if ch == ' ' {
            if last_space || out.is_empty() {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(ch);
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

fn truncate_head_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

fn truncate_tail_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let skip = total.saturating_sub(keep);
    let mut out = String::from("…");
    out.extend(text.chars().skip(skip));
    out
}

fn sanitize_head(raw: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let collapsed = collapse_single_line(raw);
    if collapsed.is_empty() {
        return None;
    }
    let redacted = redact_secret_tokens(&collapsed);
    let cleaned = collapse_single_line(&redacted);
    (!cleaned.is_empty()).then(|| truncate_head_chars(&cleaned, max_chars))
}

fn sanitize_tail(raw: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let lines: Vec<String> = raw
        .lines()
        .map(collapse_single_line)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let joined = lines.join(" | ");
    let redacted = redact_secret_tokens(&joined);
    let cleaned = collapse_single_line(&redacted);
    (!cleaned.is_empty()).then(|| truncate_tail_chars(&cleaned, max_chars))
}

fn short_json_token(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => sanitize_head(s, 48),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn extract_native_failure_summary_depth(value: &serde_json::Value, depth: u8) -> Option<String> {
    match value {
        serde_json::Value::String(s) => {
            if depth < 2
                && s.trim_start().starts_with('{')
                && let Ok(inner @ serde_json::Value::Object(_)) = serde_json::from_str::<serde_json::Value>(s)
                && let Some(summary) = extract_native_failure_summary_depth(&inner, depth + 1)
            {
                return Some(summary);
            }
            sanitize_head(s, MAX_NATIVE_FAILED_REASON_CHARS)
        }
        serde_json::Value::Object(map) => {
            let mut text_was_json_object = false;
            if depth < 2
                && let Some(text) = map.get("text").and_then(serde_json::Value::as_str)
                && text.trim_start().starts_with('{')
                && let Ok(inner @ serde_json::Value::Object(_)) = serde_json::from_str::<serde_json::Value>(text)
            {
                text_was_json_object = true;
                if let Some(summary) = extract_native_failure_summary_depth(&inner, depth + 1) {
                    return Some(summary);
                }
            }

            let mut prefixes: Vec<String> = Vec::new();
            if let Some(code) = map.get("exit_code").and_then(serde_json::Value::as_i64) {
                prefixes.push(format!("exit_code={code}"));
            }
            if let Some(http) = map
                .get("http_status")
                .or_else(|| map.get("status_code"))
                .and_then(serde_json::Value::as_u64)
                .filter(|code| (100..=599).contains(code))
            {
                prefixes.push(format!("http={http}"));
            }
            if let Some(code) = map
                .get("error_code")
                .or_else(|| map.get("code"))
                .or_else(|| map.get("error").and_then(serde_json::Value::as_object).and_then(|err| err.get("code")))
                .and_then(short_json_token)
            {
                prefixes.push(format!("code={code}"));
            }
            if let Some(status) = map
                .get("status")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| {
                    !s.is_empty()
                        && !matches!(
                            s.to_ascii_lowercase().as_str(),
                            "error" | "failed" | "fail" | "ok" | "unknown"
                        )
                })
                .and_then(|s| sanitize_head(s, 48))
            {
                prefixes.push(format!("status={status}"));
            }

            let error_msg = match map.get("error") {
                Some(serde_json::Value::String(s)) => Some(s.as_str()),
                Some(serde_json::Value::Object(err)) => ["message", "reason", "detail", "error"]
                    .iter()
                    .find_map(|key| err.get(*key).and_then(serde_json::Value::as_str)),
                _ => None,
            };
            let primary_raw = error_msg
                .or_else(|| map.get("reason").and_then(serde_json::Value::as_str))
                .or_else(|| map.get("message").and_then(serde_json::Value::as_str))
                .or_else(|| map.get("detail").and_then(serde_json::Value::as_str));

            let stderr_raw = map
                .get("stderr")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let text_raw = (!text_was_json_object)
                .then(|| {
                    map.get("text")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                })
                .flatten();
            let stdout_raw = map
                .get("stdout")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty());

            let mut out = prefixes.join(", ");
            let append_sep = |buf: &mut String, label: &str| {
                if !buf.is_empty() {
                    buf.push_str("; ");
                }
                buf.push_str(label);
            };

            let mut primary_clean: Option<String> = None;
            if let Some(raw) = primary_raw {
                let sep = if out.is_empty() { "" } else { "; " };
                let reserve_for_stderr = if stderr_raw.is_some() { 100 } else { 0 };
                let used = out.chars().count() + sep.chars().count();
                let budget = MAX_NATIVE_FAILED_REASON_CHARS
                    .saturating_sub(used + reserve_for_stderr)
                    .max(48)
                    .min(MAX_NATIVE_FAILED_REASON_CHARS.saturating_sub(used));
                if let Some(clean) = sanitize_head(raw, budget) {
                    out.push_str(sep);
                    out.push_str(&clean);
                    primary_clean = Some(clean);
                }
            }

            let mut has_stderr = false;
            if let Some(raw) = stderr_raw {
                let sep = if out.is_empty() { "" } else { "; " };
                let label = "stderr: ";
                let used = out.chars().count() + sep.chars().count() + label.chars().count();
                let budget = MAX_NATIVE_FAILED_REASON_CHARS.saturating_sub(used);
                if budget >= 16
                    && let Some(tail) = sanitize_tail(raw, budget)
                    && primary_clean.as_deref().is_none_or(|p| !p.contains(&tail))
                {
                    append_sep(&mut out, label);
                    out.push_str(&tail);
                    has_stderr = true;
                }
            }

            if primary_clean.is_none() && !has_stderr {
                if let Some(raw) = text_raw {
                    let sep = if out.is_empty() { "" } else { "; " };
                    let budget = MAX_NATIVE_FAILED_REASON_CHARS
                        .saturating_sub(out.chars().count() + sep.chars().count());
                    if let Some(clean) = sanitize_head(raw, budget) {
                        out.push_str(sep);
                        out.push_str(&clean);
                    }
                } else if let Some(raw) = stdout_raw {
                    let sep = if out.is_empty() { "" } else { "; " };
                    let label = "stdout: ";
                    let budget = MAX_NATIVE_FAILED_REASON_CHARS
                        .saturating_sub(out.chars().count() + sep.chars().count() + label.chars().count());
                    if budget >= 16
                        && let Some(tail) = sanitize_tail(raw, budget)
                    {
                        append_sep(&mut out, label);
                        out.push_str(&tail);
                    }
                }
            }

            let final_text = truncate_head_chars(&out, MAX_NATIVE_FAILED_REASON_CHARS);
            (!final_text.trim().is_empty()).then_some(final_text)
        }
        _ => None,
    }
}

pub fn extract_native_failure_summary(value: &serde_json::Value) -> Option<String> {
    extract_native_failure_summary_depth(value, 0)
}

pub(crate) fn native_failed_reason(
    normalized: Option<&serde_json::Value>,
    raw_json: Option<&serde_json::Value>,
) -> String {
    normalized
        .and_then(extract_native_failure_summary)
        .or_else(|| raw_json.and_then(extract_native_failure_summary))
        .unwrap_or_else(|| LEGACY_NATIVE_FAILED_REASON.to_owned())
}

pub(crate) fn native_task_outcome(
    outcome: OperationOutcome,
    normalized: Option<&serde_json::Value>,
    raw_json: Option<&serde_json::Value>,
) -> TaskOutcome {
    match outcome {
        OperationOutcome::Succeeded => TaskOutcome::Succeeded,
        OperationOutcome::Failed => TaskOutcome::Failed {
            reason: native_failed_reason(normalized, raw_json),
        },
        OperationOutcome::Cancelled => TaskOutcome::Cancelled,
        OperationOutcome::Interrupted => TaskOutcome::Interrupted,
    }
}

fn outcome_matches_plan(
    operation_outcome: Option<OperationOutcome>,
    completion_outcome: &TaskOutcome,
    completion_result: Option<&serde_json::Value>,
) -> bool {
    match (operation_outcome, completion_outcome) {
        (Some(OperationOutcome::Succeeded), TaskOutcome::Succeeded) => true,
        (Some(OperationOutcome::Cancelled), TaskOutcome::Cancelled) => true,
        (Some(OperationOutcome::Interrupted), TaskOutcome::Interrupted) => true,
        (Some(OperationOutcome::Failed), TaskOutcome::Failed { reason }) => {
            if reason == LEGACY_NATIVE_FAILED_REASON {
                return true;
            }
            if let Some(normalized) = completion_result {
                *reason == native_failed_reason(Some(normalized), None)
            } else {
                !reason.trim().is_empty() && reason.chars().count() <= MAX_NATIVE_FAILED_REASON_CHARS
            }
        }
        _ => false,
    }
}

impl NativeT2Plan {
    fn read_selectors(&self) -> [NativeReadSelector; 3] {
        [
            NativeReadSelector::OriginalOperation { operation_id: self.operation.operation_id },
            NativeReadSelector::OriginalAttempt { attempt_id: self.attempt.attempt_id },
            NativeReadSelector::OriginalReceipt { receipt_id: self.evidence.receipt_id },
        ]
    }

    fn direct_read_selectors(&self, head: &SubjectBranchHead) -> [NativeReadSelector; 4] {
        let [operation, attempt, receipt] = self.read_selectors();
        [operation, attempt, receipt, NativeReadSelector::DirectCompletionHead { agent_id: head.agent_id }]
    }

    fn generic_read_selectors(&self, head: &SubjectBranchHead) -> Vec<NativeReadSelector> {
        let ancestry = NativeAncestry::new(&self.task, head);
        let mut selectors = self.read_selectors().to_vec();
        selectors.extend([
            NativeReadSelector::TaskAncestry { ancestry: ancestry.clone(), ordinary_children: true },
            NativeReadSelector::AuthoringSteps { ancestry },
        ]);
        selectors
    }

    fn input_digest(&self, head: &SubjectBranchHead) -> Result<Digest, ShenkoError> {
        Ok(Digest::blake3(&serde_json::to_vec(&(head, self))?))
    }

    /// Verify the named original; no receiver-local row ordering selects an attempt.
    fn validate(&self, head: &SubjectBranchHead) -> Result<(), ShenkoError> {
        let task = &self.task;
        let operation = &self.operation;
        let attempt = &self.attempt;
        let evidence = &self.evidence;
        let completion = &self.completion;
        if task.agent_id != head.agent_id
            || task.is_terminal()
            || task.abort_request.is_some()
            || task.memos.contains_key(COGNITION_IMPORTED)
            || !matches!(head.mode, SubjectMode::Active | SubjectMode::Paused)
            || operation.task_id != task.task_id
            || memo_uuid(task, NATIVE_OPERATION_ID) != Some(operation.operation_id)
            || memo_uuid(task, NATIVE_RESULT_ID).is_none()
            || operation.operation_id != completion.operation_id
            || attempt.operation_id != operation.operation_id
            || !(attempt.final_receipt_id == Some(evidence.receipt_id)
                || (matches!(self.phase, NativeT2Phase::InterruptWait { .. })
                    && attempt.final_receipt_id.is_none() && crate::child::local_wait_receipt(evidence)))
            || evidence.receipt_id != completion.receipt_id
            || evidence.operation_id != Some(operation.operation_id)
            || evidence.attempt_id != Some(attempt.attempt_id)
            || completion.invocation_id != attempt.invocation_id
            || completion.evidence_ref != evidence.raw_ref
        {
            return Err(invalid(
                "task, operation, attempt and original E1 do not agree",
            ));
        }
        if !matches!(self.phase, NativeT2Phase::InterruptWait { .. })
            && (operation.state != OperationState::Resolved
                || operation.outcome_conflict
                || operation.effect_status == EffectStatus::Unknown
                || !outcome_matches_plan(
                    operation.outcome,
                    &completion.outcome,
                    completion.result.as_ref(),
                )
                || attempt.dispatch_stage != AttemptDispatchStage::Ended)
        {
            return Err(invalid("completion requires a conclusive original E1"));
        }
        match &self.phase {
            NativeT2Phase::InterruptWait { expected_revision, reason } => {
                // 本地等待中断不裁决外部动作。冻结原 E1 和任务事实，不能借此改写操作结果。
                if task.record_revision != *expected_revision
                    || !memo_flag(task, crate::child::NATIVE_CHILD)
                    || !matches!(task.state, TaskState::Running { .. } | TaskState::Pending { .. })
                    || operation.state != OperationState::Reconciling
                    || operation.effect_status != EffectStatus::Unknown
                    || !matches!(attempt.dispatch_stage, AttemptDispatchStage::Unknown | AttemptDispatchStage::Ended)
                    || completion.outcome != TaskOutcome::Interrupted
                    || completion.result != Some(crate::child::interrupted_wait_detail(
                        reason, operation.operation_id, attempt.attempt_id))
                {
                    return Err(invalid("interruption does not bind the unresolved wait"));
                }
            }
            NativeT2Phase::Complete { invocation } => {
                // A current settlement invocation may consume an older
                // attempt's E1. Its authority never renames that attempt or
                // the result's original invocation.
                let settlement =
                    memo_flag(task, NATIVE_SETTLEMENT_ONLY) && memo_flag(task, NATIVE_RECOVERY);
                if invocation.task_id != task.task_id
                    || invocation.task_revision != task.task_revision
                    || (!settlement
                        && (invocation.invocation_id != attempt.invocation_id
                            || invocation.epoch != attempt.epoch
                            || invocation.worker_id != attempt.worker_id
                            || invocation.node_id != attempt.node_id))
                    || invocation.epoch != head.controller_epoch
                    || invocation.software_generation != head.software_generation
                    || !matches!(task.state, TaskState::Running { invocation_id, epoch, mode: RunMode::Run, .. }
                        if invocation_id == invocation.invocation_id && epoch == invocation.epoch)
                {
                    return Err(invalid("completion is not the original current invocation"));
                }
            }
            NativeT2Phase::Finish => {
                if !matches!(&task.state, TaskState::Completing { outcome_ref } if *outcome_ref == completion.evidence_ref)
                    || task.memos.get(NATIVE_COMPLETION) != Some(&serde_json::to_value(completion)?)
                {
                    return Err(invalid(
                        "finish does not retain the original completion memo",
                    ));
                }
            }
        }
        Ok(())
    }

    fn projection(
        &self,
        commit: CommitRef,
        at: chrono::DateTime<chrono::Utc>,
        unfinished: bool,
    ) -> Result<(TaskRecord, Option<TaskResult>), ShenkoError> {
        let mut task = self.task.clone();
        task.record_revision = RecordRevision(
            task.record_revision
                .0
                .checked_add(1)
                .ok_or_else(|| invalid("task revision exhausted"))?,
        );
        task.updated_commit = commit;
        if unfinished {
            if !matches!(&self.phase, NativeT2Phase::Complete { .. }) {
                return Err(invalid("finish has unfinished ordinary children"));
            }
            task.state = TaskState::Completing {
                outcome_ref: self.completion.evidence_ref.clone(),
            };
            task.memos.insert(
                NATIVE_COMPLETION.into(),
                serde_json::to_value(&self.completion)?,
            );
            return Ok((task, None));
        }
        task.state = TaskState::Terminal {
            outcome_ref: self.completion.evidence_ref.clone(),
        };
        task.terminal_at = Some(at);
        for key in [
            NATIVE_RECOVERY,
            NATIVE_SETTLEMENT_ONLY,
            NATIVE_PARK,
            "native_diagnostic",
        ] {
            task.memos.remove(key);
        }
        let result = TaskResult {
            schema_version: 1,
            result_id: memo_uuid(&task, NATIVE_RESULT_ID)
                .ok_or_else(|| invalid("missing original result identity"))?,
            task_id: task.task_id,
            task_revision: task.task_revision,
            task_record_revision: task.record_revision,
            invocation_id: self.attempt.invocation_id,
            operation_id: self.operation.operation_id,
            receipt_id: self.evidence.receipt_id,
            outcome: self.completion.outcome.clone(),
            result: self.completion.result.clone(),
            evidence_ref: self.evidence.raw_ref.clone(),
            commit_ref: commit,
        };
        Ok((task, Some(result)))
    }
}

fn json<T: serde::de::DeserializeOwned>(cell: &Cell) -> Result<T, ShenkoError> {
    let Cell::Text(data) = cell else {
        return Err(invalid("original row is not JSON text"));
    };
    serde_json::from_str(data).map_err(invalid)
}

impl NativeT2Transition {
    fn read_selectors(&self) -> Vec<NativeReadSelector> {
        match self.rows.schema_version {
            NATIVE_ANCESTRY_READ_SCHEMA => self.plan.generic_read_selectors(&self.rows.original_head),
            NATIVE_DIRECT_COMPLETION_READ_SCHEMA => self.plan.direct_read_selectors(&self.rows.original_head).to_vec(),
            _ => self.plan.read_selectors().to_vec(),
        }
    }

    fn read_table(&self, name: &str) -> Result<&TableTransition, ShenkoError> {
        let matches = self
            .rows
            .tables
            .iter()
            .filter(|table| table.before.table.name == name)
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [table] if name == "tasks" && self.evidence_fact.is_some() => {
                validate_task_read(table, &self.plan.task)?;
                Ok(table)
            }
            [table] if table.complete_read => Ok(table),
            [table] if matches!(self.rows.schema_version, NATIVE_OPERATION_READ_SCHEMA | NATIVE_ANCESTRY_READ_SCHEMA | NATIVE_DIRECT_COMPLETION_READ_SCHEMA)
                && self.read_selectors().iter().any(|selector| table.read_selector.as_ref() == Some(selector)) => Ok(table),
            _ => Err(invalid(format!("missing complete {name} read condition"))),
        }
    }

    fn original(
        &self,
        table: &str,
        id_column: &str,
        id: EntityId,
        expected: &impl Serialize,
    ) -> Result<(), ShenkoError> {
        let table = self.read_table(table)?;
        let identity = Cell::Text(id.to_string());
        let originals = table
            .before
            .rows
            .values()
            .filter(|row| column(table, row, id_column, invalid).is_ok_and(|cell| cell == &identity))
            .collect::<Vec<_>>();
        let [row] = originals.as_slice() else {
            return Err(invalid("missing unique original row identity"));
        };
        let value: serde_json::Value = json(column(table, row, "data", invalid)?)?;
        if value != serde_json::to_value(expected)? {
            return Err(invalid("original row differs from the admitted identity"));
        }
        Ok(())
    }

    /// 已经选定的中断只消费原回执。迟到 E1 可以推进同一操作与尝试的投影。
    /// 原回执行仍逐字核对，只有下列只读投影的可变字段能前进，写集合保持不变。
    fn follow_interrupted_evidence(&mut self, tx: &Transaction<'_>) -> Result<(), ShenkoError> {
        let plan = &self.plan;
        if !matches!(plan.phase, NativeT2Phase::InterruptWait { .. }) {
            return Ok(());
        }
        let op = plan.operation.operation_id;
        let attempt = plan.attempt.attempt_id;
        let (current, latest) = crate::native_evidence::read_records(tx, op, attempt)?;
        if current.record_revision.0 <= plan.operation.record_revision.0 {
            return Ok(()); // 无新证据时仍按原前像精确比对。
        }
        let receipt_id = latest.final_receipt_id.ok_or_else(|| conflict("late E1 missing"))?;
        // 已结束的 attempt 之后还可能收到一次无结论查询，最终指针仍指向更早的确定回执。
        let head = current.evidence_through.ok_or_else(|| conflict("late E1 missing evidence head"))?;
        let data: String = tx.query_row(
            "SELECT data FROM evidence_receipts WHERE operation_id=?1
             AND json_extract(data,'$.received_commit.ledger_id')=?2 AND json_extract(data,'$.received_commit.seq')=?3",
            params![op.to_string(), head.ledger_id.to_string(), integer(head.seq.0)?], |row| row.get(0),
        ).optional().map_err(storage_error)?.ok_or_else(|| conflict("late E1 unavailable"))?;
        let receipt: EvidenceReceipt = serde_json::from_str(&data)?;
        let mut projected = plan.operation.clone();
        projected.record_revision = current.record_revision;
        projected.state = current.state;
        projected.effect_status = current.effect_status;
        projected.outcome = current.outcome;
        projected.outcome_conflict = current.outcome_conflict;
        projected.evidence_through = current.evidence_through;
        let mut observed = plan.attempt.clone();
        observed.dispatch_stage = latest.dispatch_stage;
        observed.last_observed_at = latest.last_observed_at;
        observed.final_receipt_id = Some(receipt_id);
        if !same(&projected, &current)? || !same(&observed, &latest)?
            || !matches!(current.state, OperationState::Resolved | OperationState::Reconciling)
            || !matches!(latest.dispatch_stage, AttemptDispatchStage::Unknown | AttemptDispatchStage::Ended)
            || receipt.operation_id != Some(op) || receipt.attempt_id != Some(attempt)
            || receipt.received_commit != head
            || (receipt.receipt_id != receipt_id && latest.dispatch_stage != AttemptDispatchStage::Ended)
        {
            return Err(conflict("late E1 changed the interrupted operation or attempt"));
        }
        crate::native_evidence::verify_accepted_evidence(tx, &receipt, &current, &latest)?;
        for table in &mut self.rows.tables {
            let operation = match table.read_selector {
                Some(NativeReadSelector::OriginalOperation { .. }) => true,
                Some(NativeReadSelector::OriginalAttempt { .. }) => false,
                _ => continue,
            };
            if !table.changes.is_empty() || table.before.rows.len() != 1 {
                return Err(invalid("interrupted operation and attempt must be read-only"));
            }
            let row = table.before.rows.values_mut().next().ok_or_else(|| invalid("missing original"))?;
            for (column, cell) in table.before.table.columns.iter().zip(row) {
                match column.as_str() {
                    "data" => *cell = Cell::Text(if operation {
                        serde_json::to_string(&projected)?
                    } else {
                        serde_json::to_string(&observed)?
                    }),
                    "record_revision" if operation => *cell = Cell::Integer(integer(current.record_revision.0)?),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Independently constrain every changed cell to this named T2 result.
    /// An extra write, another task or a rewritten E1 is not a native completion.
    fn validate(&self, admission: &CommitAdmission) -> Result<(), ShenkoError> {
        let rows = &self.rows;
        let head = &rows.original_head;
        let plan = &self.plan;
        plan.validate(head)?;
        rows.validate_native_read_selectors(&self.read_selectors())?;
        if matches!(plan.phase, NativeT2Phase::InterruptWait { .. })
            && rows.schema_version != NATIVE_ANCESTRY_READ_SCHEMA
        {
            return Err(invalid("interruption requires the original ancestry and E1"));
        }
        if self.evidence_fact.is_some()
            && (!matches!(plan.phase, NativeT2Phase::Complete { .. }) || self.result.is_none())
        {
            return Err(invalid(
                "direct native continuation must be a childless original completion",
            ));
        }
        let key = plan.phase.position(&plan.task);
        if !matches!(rows.schema_version, 1 | NATIVE_SUBJECT_READ_SCHEMA | NATIVE_OPERATION_READ_SCHEMA
            | NATIVE_ANCESTRY_READ_SCHEMA | NATIVE_DIRECT_COMPLETION_READ_SCHEMA)
            || (matches!(rows.schema_version, NATIVE_SUBJECT_READ_SCHEMA | NATIVE_OPERATION_READ_SCHEMA
                | NATIVE_DIRECT_COMPLETION_READ_SCHEMA) && self.evidence_fact.is_none())
            || (rows.schema_version == NATIVE_ANCESTRY_READ_SCHEMA && self.evidence_fact.is_some())
            || rows.action_id != admission.action_id
            || rows.action_id != EntityId::derived("commit-admission-action-v1", key.as_bytes())
            || rows.input_digest != plan.input_digest(head)?
            || rows.source_ledger_id != rows.result_commit.ledger_id
            || admission.subject_id != head.agent_id
            || admission.branch_id != head.branch_id
            || admission.controller_epoch != head.controller_epoch
            || admission.software_generation != head.software_generation
            || admission.conflict_key != key
            || admission.expected_parent.is_some()
            || admission.expected_head_revision.is_some()
            || admission.operation_id != Some(plan.operation.operation_id)
            || admission.attempt_id != Some(plan.attempt.attempt_id)
            || !admission
                .conflict_aliases
                .contains(&crate::authority::task_revision_position(&plan.task))
        {
            return Err(invalid("transition does not bind the admitted T2 position"));
        }
        if rows.schema_version == NATIVE_ANCESTRY_READ_SCHEMA {
            let ancestry = crate::native_facts::validate_native_ancestry(rows, &plan.task, true)?;
            crate::native_facts::validate_native_ancestry_fences(admission, &ancestry)?;
        }
        self.original("subject_branch_heads", "agent_id", head.agent_id, head)?;
        self.original("tasks", "task_id", plan.task.task_id, &plan.task)?;
        self.original(
            "operations",
            "operation_id",
            plan.operation.operation_id,
            &plan.operation,
        )?;
        self.original(
            "attempts",
            "attempt_id",
            plan.attempt.attempt_id,
            &plan.attempt,
        )?;
        self.original(
            "evidence_receipts",
            "receipt_id",
            plan.evidence.receipt_id,
            &plan.evidence,
        )?;
        let tasks = self.read_table("tasks")?;
        let mut unfinished = false;
        for row in tasks.before.rows.values() {
            let task: TaskRecord = json(column(tasks, row, "data", invalid)?)?;
            unfinished |= task.owner
                == (TaskOwner::Task {
                    id: plan.task.task_id,
                })
                && !task.background
                && !task.is_terminal();
        }
        let (task, result) = plan.projection(rows.result_commit, rows.created_at, unfinished)?;
        if result != self.result
            || rows.updated.len() != 1
            || rows.updated[0].entity_id != task.task_id
            || rows.updated[0].record_revision != task.record_revision
        {
            return Err(invalid(
                "frozen task/result differs from the original completion",
            ));
        }
        let mut remaining = if result.is_some() { 3 } else { 1 };
        for table in &rows.tables {
            for change in &table.changes {
                let expected = match table.before.table.name.as_str() {
                    "tasks" => {
                        let before = change
                            .before
                            .as_ref()
                            .ok_or_else(|| invalid("T2 cannot create a task"))?;
                        if column(table, before, "task_id", invalid)?
                            != &Cell::Text(task.task_id.to_string())
                        {
                            return Err(invalid("T2 changed another task"));
                        }
                        let mut values = table
                            .before
                            .table
                            .columns
                            .iter()
                            .cloned()
                            .zip(before.iter().cloned())
                            .collect::<BTreeMap<_, _>>();
                        values.insert("data".into(), Cell::Text(serde_json::to_string(&task)?));
                        values.insert(
                            "record_revision".into(),
                            Cell::Integer(integer(task.record_revision.0)?),
                        );
                        values.insert("updated_commit_seq".into(), Cell::LocalSequence);
                        values
                    }
                    "task_results" | "inbox_events" => {
                        if change.before.is_some() {
                            return Err(invalid("T2 result must be a new original fact"));
                        }
                        let result = result
                            .as_ref()
                            .ok_or_else(|| invalid("Completing cannot publish a result"))?;
                        result_cells(
                            table.before.table.name.as_str(),
                            plan.task.agent_id,
                            result,
                            rows.created_at,
                        )?
                    }
                    _ => return Err(invalid("T2 wrote outside its task/result/inbox")),
                };
                let actual = change
                    .after
                    .as_ref()
                    .ok_or_else(|| invalid("T2 cannot delete a fact"))?;
                let expected = table
                    .before
                    .table
                    .columns
                    .iter()
                    .map(|name| {
                        expected
                            .get(name)
                            .cloned()
                            .ok_or_else(|| invalid("unknown T2 result column"))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                if *actual != expected {
                    return Err(invalid("T2 write differs from its named result"));
                }
                remaining -= 1;
            }
        }
        if remaining != 0 {
            return Err(invalid("missing or duplicated T2 result rows"));
        }
        Ok(())
    }
}

fn integer(value: u64) -> Result<i64, ShenkoError> {
    i64::try_from(value).map_err(|_| invalid("sequence/revision exceeds SQLite range"))
}

fn result_cells(
    table: &str,
    agent: EntityId,
    result: &TaskResult,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<BTreeMap<String, Cell>, ShenkoError> {
    let text = |value: String| Cell::Text(value);
    let mut cells = BTreeMap::from([
        ("agent_id".into(), text(agent.to_string())),
        ("data".into(), text(serde_json::to_string(result)?)),
        (
            "created_at".into(),
            text(at.format("%Y-%m-%d %H:%M:%S").to_string()),
        ),
    ]);
    if table == "task_results" {
        cells.extend([
            ("result_id".into(), text(result.result_id.to_string())),
            ("task_id".into(), text(result.task_id.to_string())),
            ("kind".into(), text("native_child".into())),
            (
                "commit_seq".into(),
                Cell::Integer(integer(result.commit_ref.seq.0)?),
            ),
        ]);
    } else {
        cells.extend([
            ("event_id".into(), text(result.result_id.to_string())),
            ("kind".into(), text("task_result".into())),
            ("source".into(), text("native-child".into())),
            ("consumed".into(), Cell::Integer(0)),
        ]);
    }
    Ok(cells)
}

/// A step committed while this child action was still being prepared. Nothing
/// is sealed for it yet.
pub(crate) fn head_moved(expected: &SubjectBranchHead, actual: &SubjectBranchHead) -> ShenkoError {
    ShenkoError::ControlPreparationChanged {
        subject_id: expected.agent_id, record: ControlPreparationRecord::SubjectHead, record_id: expected.agent_id,
        expected_revision: expected.record_revision.0, actual_revision: actual.record_revision.0,
    }
}

/// Prepare a child action again when only the subject head moved under it.
/// The error exists before the action is chosen, and each pass reads the task,
/// operation and evidence afresh, so no effect can repeat.
pub(crate) fn with_current_head<T>(
    mut attempt: impl FnMut() -> Result<T, ShenkoError>,
) -> Result<T, ShenkoError> {
    for _ in 0..3 {
        match attempt() {
            Err(ShenkoError::ControlPreparationChanged { record: ControlPreparationRecord::SubjectHead, .. }) => {}
            settled => return settled,
        }
    }
    attempt()
}

impl Store {
    pub(crate) fn canonical_native_completion(
        &self,
        task_id: EntityId,
        phase: NativeT2Phase,
        completion: CompletionMemo,
    ) -> Result<Option<TaskResult>, ShenkoError> {
        with_current_head(|| self.complete_at_current_head(task_id, phase.clone(), completion.clone()))
    }

    fn complete_at_current_head(
        &self, task_id: EntityId, phase: NativeT2Phase, completion: CompletionMemo,
    ) -> Result<Option<TaskResult>, ShenkoError> {
        let _phase = crate::timing::Phase::bound("native.t2", crate::timing::Binding {
            task_id: Some(task_id), operation_id: Some(completion.operation_id), ..Default::default()
        });
        let (head, mut position) = self.task_admission_position(task_id, String::new())?;
        let task = position
            .expected_tasks
            .first()
            .cloned()
            .ok_or_else(|| conflict("task missing"))?;
        let evidence = self
            .external_evidence(completion.receipt_id)
            .map_err(|error| source_error(error, NativeErrorDomain::T2))?;
        let attempt_id = evidence
            .attempt_id
            .ok_or_else(|| conflict("original E1 has no attempt identity"))?;
        let plan = NativeT2Plan {
            phase,
            task,
            operation: self
                .external_operation(completion.operation_id)
                .map_err(|error| source_error(error, NativeErrorDomain::T2))?,
            attempt: self
                .external_attempt(attempt_id)
                .map_err(|error| source_error(error, NativeErrorDomain::T2))?,
            evidence,
            completion,
        };
        // The caller can become stale between its initial read and this
        // current snapshot. That is a source precondition conflict, whereas
        // an already sealed plan failing the same validation is corruption.
        plan.validate(&head)
            .map_err(|error| conflict(format!("source precondition changed: {error}")))?;
        self.verify_native_evidence(&plan)?;
        position.key = plan.phase.position(&plan.task);
        position.operation_id = Some(plan.operation.operation_id);
        position.attempt_id = Some(plan.attempt.attempt_id);
        let evidence_fact = if matches!(plan.phase, NativeT2Phase::Complete { .. }) {
            let conn = crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
            let evidence =
                self.native_completion_evidence(&conn, &plan.task, &plan.operation, &plan.attempt)?;
            evidence.map(|(reference, creator)| {
                position.expected_steps.push(creator);
                reference
            })
        } else {
            None
        };
        let expected = position.expected_tasks.clone();
        let steps = position.expected_steps.clone();
        let (prepared, fresh) = self.prepare_native_transition(&head, plan, position, evidence_fact)?;
        let authority = self.reserve_sealed_admission(prepared.admission, expected, steps)?;
        self.apply_native_transition(
            &prepared.transition_ref,
            &authority,
            NativeApplyMode::Current { fresh },
        )
    }

    fn verify_native_evidence(&self, plan: &NativeT2Plan) -> Result<(), ShenkoError> {
        let raw = &plan.evidence.raw_ref;
        let bytes = self.cas.read_object(&raw.digest)?;
        if bytes.len() as u64 != raw.bytes || Digest::blake3(&bytes) != raw.digest {
            return Err(invalid("original E1 bytes differ"));
        }
        // 失联前可能已有提供者的原始观察。本地中断详情由 validate 独立校验，
        // 不将提供者的 normalized 内容当成本地等待结果，也不覆盖它。
        if matches!(plan.phase, NativeT2Phase::InterruptWait { .. }) {
            return Ok(());
        }
        let normalized = match &plan.evidence.normalized_ref {
            Some(reference) => {
                if reference.bytes > 512 * 1024 {
                    return Err(invalid("normalized E1 exceeds native result bound"));
                }
                let bytes = self.cas.read_object(&reference.digest)?;
                if bytes.len() as u64 != reference.bytes
                    || Digest::blake3(&bytes) != reference.digest
                {
                    return Err(invalid("normalized E1 bytes differ"));
                }
                Some(serde_json::from_slice::<serde_json::Value>(&bytes).map_err(invalid)?)
            }
            None => None,
        };
        if normalized != plan.completion.result {
            return Err(invalid("completion substituted the original E1 result"));
        }
        if plan.operation.outcome == Some(OperationOutcome::Failed) {
            let raw_json = normalized
                .is_none()
                .then(|| parse_bounded_raw_json(raw, &bytes))
                .flatten();
            let expected = native_failed_reason(normalized.as_ref(), raw_json.as_ref());
            let matches_expected = matches!(
                &plan.completion.outcome,
                TaskOutcome::Failed { reason }
                    if reason == &expected || reason == LEGACY_NATIVE_FAILED_REASON
            );
            if !matches_expected {
                return Err(invalid("completion substituted the original E1 failure reason"));
            }
        }
        Ok(())
    }

    fn prepare_native_transition(
        &self,
        head: &SubjectBranchHead,
        plan: NativeT2Plan,
        mut position: crate::authority::AdmissionPosition,
        evidence_fact: Option<ObjectRef>,
    ) -> Result<(PreparedTransition, bool), ShenkoError> {
        position.aliases.sort();
        position.aliases.dedup();
        position.reads.sort();
        position.reads.dedup();
        let action_id = EntityId::derived("commit-admission-action-v1", position.key.as_bytes());
        let _phase = crate::timing::Phase::bound("canonical.prepare", crate::timing::Binding {
            subject_id: Some(head.agent_id), task_id: Some(plan.task.task_id), action_id: Some(action_id),
            operation_id: Some(plan.operation.operation_id), attempt_id: Some(plan.attempt.attempt_id),
        });
        let input_digest = plan.input_digest(head)?;
        if let Some(prepared) = self.prepared_transition(action_id, &input_digest)? {
            return Ok((prepared, false));
        }
        // A direct completion proves the absence of ordinary owned children of
        // its target, so those owned task rows are part of its read scope.
        let predecessor_ref = match &evidence_fact {
            Some(_) => self.prepare_control_predecessor_for_direct_native(
                head,
                &position.expected_tasks,
                &position.expected_steps,
                plan.task.task_id,
            )?,
            None => self.prepare_control_predecessor_for_admission(
                head,
                &position.expected_tasks,
                &position.expected_steps,
            )?,
        };
        let authority = self.reserve_authority()?.with_read_conditions(
            position.expected_tasks.clone(),
            position.expected_steps.clone(),
        );
        authority.with_mutation(&self.ledger, || {
            let mut conn = crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
            let tx = crate::timing::immediate(&mut conn).map_err(storage_error)?;
            authority.check(&tx, self.capabilities.incarnation, Some(head.agent_id))?;
            self.check_dispatch_owner(&tx)
                .map_err(|error| source_error(error, NativeErrorDomain::T2))?;
            if let Some(prepared) = crate::control_transition::prepared_transition_at(&tx, action_id, &input_digest)? { return Ok((prepared, false)); }
            // The local execution guard is checked in this transaction, outside
            // the shared read set. A follower never copies dispatcher ownership.
            let input = RowTransitionInput { action_id, input_digest: input_digest.clone(), head };
            let evaluate = |commit, at| self.evaluate_native_t2(&tx, head, &plan, commit, at);
            let (mut rows, result) = if evidence_fact.is_some() {
                let [creator] = position.expected_steps.as_slice() else {
                    return Err(invalid("direct T2 requires its original creator"));
                };
                self.capture_direct_native_transition(&tx, input, &plan.task, creator, &plan.direct_read_selectors(head), evaluate)?
            } else {
                self.capture_native_ancestry_transition(&tx, input, &plan.generic_read_selectors(head), evaluate)?
            };
            if evidence_fact.is_some() { narrow_task_read(&mut rows, &plan.task)?; }
            let transition = NativeT2Transition { rows, plan: plan.clone(), result, evidence_fact: evidence_fact.clone() };
            let result_commit = transition.rows.result_commit;
            let bytes = serde_json::to_vec(&transition)?;
            if bytes.len() > MAX_IMAGE_BYTES { return Err(conflict("native T2 exceeds the 64 MiB admission budget")); }
            let codec_major = if evidence_fact.is_some() { DIRECT_COMPLETION_CODEC_MAJOR } else { 5 };
            let (transition_ref, payload_ref) = self.cas.seal_action(CODEC, codec_major, &bytes, |transition_ref| Ok(serde_json::to_vec(&serde_json::json!({
                "schema_version":1,"kind":"store.control_admission","head":head,
                "source_ledger_id":self.ledger.ledger_id(),"predecessor_ref":predecessor_ref,
                "expected_tasks":position.expected_tasks,"snapshot_tasks":position.snapshot_tasks,"expected_steps":position.expected_steps,
                "action":{"kind":plan.phase.kind(),"task_id":plan.task.task_id,"transition_ref":transition_ref},
            }))?))?;
            let admission = CommitAdmission {
                schema_version:1, subject_id:head.agent_id, branch_id:head.branch_id.clone(), action_id,
                conflict_key:position.key.clone(), conflict_aliases:position.aliases.clone(), required_unconsumed:position.reads.clone(),
                expected_parent:None, expected_head_revision:None, controller_epoch:head.controller_epoch,
                software_generation:head.software_generation.clone(), operation_id:position.operation_id,
                attempt_id:position.attempt_id, payload_ref,
            };
            transition.validate(&admission)?;
            self.verify_native_continuation(&tx, &CanonicalFact { admission: admission.clone(), transition_ref: transition_ref.clone() }, &transition)?;
            tx.execute("INSERT INTO control_prepared_transitions(action_id,input_digest,admission,result_commit,transition_ref) VALUES(?1,?2,?3,?4,?5)",
                params![action_id.to_string(),input_digest.0,serde_json::to_string(&admission)?,serde_json::to_string(&result_commit)?,serde_json::to_string(&transition_ref)?])
                .map_err(storage_error)?;
            self.record_subject_commit(&tx, result_commit, 1)?;
            crate::timing::measure("sqlite.commit", || tx.commit()).map_err(commit_error)?;
            Ok((PreparedTransition { admission, transition_ref }, true))
        }, |error| matches!(error, ShenkoError::Storage(_)))
    }

    /// This is the sole source evaluation. Its SQL reads are captured before
    /// rollback; receivers apply the validated result bytes without this code.
    fn evaluate_native_t2(
        &self,
        tx: &Transaction<'_>,
        head: &SubjectBranchHead,
        plan: &NativeT2Plan,
        commit: CommitRef,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(Vec<UpdatedEntity>, Option<TaskResult>), ShenkoError> {
        let current = crate::store::read_subject_head(tx, head.agent_id)?;
        if !same(&current, head)? {
            return Err(head_moved(head, &current));
        }
        let task = crate::child::read_task(tx, plan.task.task_id)
            .map_err(|error| source_error(error, NativeErrorDomain::T2))?
            .ok_or_else(|| conflict("task disappeared before T2"))?;
        if !same(&task, &plan.task)? {
            return Err(conflict("task changed before T2"));
        }
        crate::child::ensure_owner_active(tx, &task, head)
            .map_err(|error| source_error(error, NativeErrorDomain::T2))?;
        for (sql, id, original) in [
            (
                "SELECT data FROM operations WHERE operation_id=?1",
                plan.operation.operation_id,
                serde_json::to_value(&plan.operation)?,
            ),
            (
                "SELECT data FROM attempts WHERE attempt_id=?1",
                plan.attempt.attempt_id,
                serde_json::to_value(&plan.attempt)?,
            ),
            (
                "SELECT data FROM evidence_receipts WHERE receipt_id=?1",
                plan.evidence.receipt_id,
                serde_json::to_value(&plan.evidence)?,
            ),
        ] {
            let stored: Option<String> = tx
                .query_row(sql, [id.to_string()], |row| row.get(0))
                .optional()
                .map_err(storage_error)?;
            if stored
                .map(|data| serde_json::from_str::<serde_json::Value>(&data))
                .transpose()?
                != Some(original)
            {
                return Err(conflict("original operation/attempt/E1 changed before T2"));
            }
        }
        let unfinished =
            crate::child::unfinished_children(tx, task.task_id)
                .map_err(|error| source_error(error, NativeErrorDomain::T2))?;
        if unfinished && !matches!(&plan.phase, NativeT2Phase::Complete { .. }) {
            return Err(conflict("ordinary child changed before finish was frozen"));
        }
        let (task, result) = plan.projection(commit, at, unfinished)?;
        crate::child::write_task(tx, &task)
            .map_err(|error| source_error(error, NativeErrorDomain::T2))?;
        if let Some(result) = &result {
            let data = serde_json::to_string(result)?;
            let created_at = at.format("%Y-%m-%d %H:%M:%S").to_string();
            tx.execute("INSERT INTO task_results(result_id,task_id,agent_id,kind,data,commit_seq,created_at) VALUES(?1,?2,?3,'native_child',?4,?5,?6)",
                params![result.result_id.to_string(),task.task_id.to_string(),task.agent_id.to_string(),data,integer(commit.seq.0)?,created_at]).map_err(storage_error)?;
            tx.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data,created_at) VALUES(?1,?2,'task_result','native-child',0,?3,?4)",
                params![result.result_id.to_string(),task.agent_id.to_string(),data,created_at]).map_err(storage_error)?;
        }
        Ok((
            vec![UpdatedEntity {
                entity_id: task.task_id,
                record_revision: task.record_revision,
            }],
            result,
        ))
    }

    fn read_native_transition(
        &self,
        reference: &ObjectRef,
    ) -> Result<NativeT2Transition, ShenkoError> {
        if !matches!(reference.codec.major, 1..=6) {
            return Err(invalid("unsupported transition type or size"));
        }
        crate::native_facts::typed_json(reference, CODEC, reference.codec.major)?;
        let bytes = self.cas.read_object(&reference.digest)?;
        if bytes.len() as u64 != reference.bytes || Digest::blake3(&bytes) != reference.digest {
            return Err(invalid("transition bytes differ"));
        }
        let transition: NativeT2Transition = serde_json::from_slice(&bytes).map_err(invalid)?;
        if matches!(reference.codec.major, 2..=4 | 6) != transition.evidence_fact.is_some()
            || transition.rows.schema_version != match reference.codec.major {
                6 => NATIVE_DIRECT_COMPLETION_READ_SCHEMA,
                5 => NATIVE_ANCESTRY_READ_SCHEMA,
                4 => NATIVE_OPERATION_READ_SCHEMA,
                3 => NATIVE_SUBJECT_READ_SCHEMA,
                _ => 1,
            }
        {
            return Err(invalid(
                "T2 reader version differs from its original E1 proof",
            ));
        }
        self.verify_transition_objects(&transition.rows)?;
        self.verify_native_evidence(&transition.plan)?;
        Ok(transition)
    }

    fn verify_native_continuation(
        &self,
        conn: &Connection,
        fact: &CanonicalFact,
        transition: &NativeT2Transition,
    ) -> Result<(), ShenkoError> {
        let Some(reference) = &transition.evidence_fact else {
            return Ok(());
        };
        let (evidence, original) = self.read_native_evidence_fact(conn, reference)?;
        if !same(&original.task, &transition.plan.task)?
            || !same(&evidence.operation, &transition.plan.operation)?
            || !same(&evidence.attempt, &transition.plan.attempt)?
            || evidence.receipt != transition.plan.evidence
        {
            return Err(invalid(
                "direct completion differs from the original paired T1 and E1",
            ));
        }
        self.verify_direct_native_reads(
            fact,
            &transition.rows,
            &transition.plan.task,
            &original.creator,
            true,
        )?;
        Ok(())
    }

    pub(crate) fn apply_native_transition(
        &self,
        reference: &ObjectRef,
        authority: &AuthorityReservation,
        mode: NativeApplyMode,
    ) -> Result<Option<TaskResult>, ShenkoError> {
        let admission = authority
            .admission()
            .ok_or_else(|| invalid("missing reserved T2 admission"))?;
        let _phase = crate::timing::Phase::bound("canonical.apply", crate::timing::Binding {
            subject_id: Some(admission.subject_id), action_id: Some(admission.action_id),
            operation_id: admission.operation_id, attempt_id: admission.attempt_id,
            ..Default::default()
        });
        let mut transition = self.read_native_transition(reference)?;
        transition.validate(admission)?;
        let envelope: serde_json::Value =
            serde_json::from_slice(&self.cas.read_object(&admission.payload_ref.digest)?)?;
        if envelope["action"]
            != serde_json::json!({"kind":transition.plan.phase.kind(),"task_id":transition.plan.task.task_id,"transition_ref":reference})
            || envelope["head"] != serde_json::to_value(&transition.rows.original_head)?
            || envelope["source_ledger_id"]
                != serde_json::to_value(transition.rows.source_ledger_id)?
        {
            return Err(invalid("T2 action differs from its admitted envelope"));
        }
        if transition.rows.schema_version == NATIVE_ANCESTRY_READ_SCHEMA {
            let ancestry = crate::native_facts::validate_native_ancestry(&transition.rows, &transition.plan.task, true)?;
            crate::native_facts::validate_native_ancestry_envelope(&envelope, &ancestry)?;
        }
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
                let tx = crate::timing::immediate(&mut conn)
                    .map_err(storage_error)?;
                match mode {
                    NativeApplyMode::Learned => authority.check_materialization(&tx)?,
                    NativeApplyMode::Current { fresh } => {
                        let plan = &transition.plan;
                        // 中断等待允许迟到的 E1，不能按已有确定结果的结算处理。
                        let local_settlement = fresh && authority.grant().is_none()
                            && matches!(plan.phase, NativeT2Phase::Complete { .. } | NativeT2Phase::Finish);
                        let checked = authority.check_read_set(
                            &tx, self.capabilities.incarnation, Some(admission.subject_id),
                            local_settlement.then_some(plan.task.task_id),
                        );
                        if local_settlement
                            && let Err(change @ ShenkoError::ControlPreparationChanged { .. }) = checked
                        {
                            // 仅释放本次准备，原 claim 交回停放，Completing 等下轮 finish。
                            self.check_dispatch_owner(&tx)
                                .map_err(|error| source_error(error, NativeErrorDomain::T2))?;
                            crate::child::ensure_owner_active(&tx, &plan.task, &transition.rows.original_head)
                                .map_err(|error| source_error(error, NativeErrorDomain::T2))?;
                            crate::native_evidence::verify_accepted_evidence(
                                &tx, &plan.evidence, &plan.operation, &plan.attempt,
                            )?;
                            let deleted = tx.execute(
                                "DELETE FROM control_prepared_transitions WHERE action_id=?1 AND admission=?2 AND transition_ref=?3",
                                params![admission.action_id.to_string(), serde_json::to_string(admission)?, serde_json::to_string(reference)?],
                            ).map_err(storage_error)?;
                            if deleted != 1 { return Err(conflict("local T2 preparation changed")); }
                            crate::timing::measure("sqlite.commit", || tx.commit()).map_err(commit_error)?;
                            return Err(change);
                        }
                        checked?;
                        self.check_dispatch_owner(&tx)
                            .map_err(|error| source_error(error, NativeErrorDomain::T2))?;
                    }
                    NativeApplyMode::Prepared => authority.check(
                        &tx,
                        self.capabilities.incarnation,
                        Some(admission.subject_id),
                    )?,
                }
                if admission_materialized(&tx, admission)? {
                    return Err(conflict("T2 already materialized"));
                }
                if transition.rows.schema_version == NATIVE_ANCESTRY_READ_SCHEMA {
                    crate::child::ensure_owner_active(&tx, &transition.plan.task, &transition.rows.original_head)
                        .map_err(|error| source_error(error, NativeErrorDomain::T2))?;
                }
                self.verify_native_continuation(
                    &tx,
                    &CanonicalFact {
                        admission: admission.clone(),
                        transition_ref: reference.clone(),
                    },
                    &transition,
                )?;
                if transition.evidence_fact.is_some()
                    && crate::native_facts::has_ordinary_children(
                        &tx,
                        transition.plan.task.task_id,
                    )?
                {
                    return Err(conflict("direct completion has local ordinary owned work"));
                }
                let local_commit =
                    CommitRef::new(self.ledger.ledger_id(), self.ledger.allocate_seq(&tx)?);
                let evidence_written = if let Some(reference) = &transition.evidence_fact {
                    self.materialize_native_evidence(&tx, reference, local_commit)?
                } else {
                    false
                };
                transition.follow_interrupted_evidence(&tx)?;
                transition.rows.apply_rows(&tx, local_commit.seq)?;
                authority.record_canonical_admission(
                    &tx,
                    local_commit,
                    transition.rows.result_commit,
                    reference,
                    transition.rows.created_at,
                )?;
                self.record_subject_commit(
                    &tx,
                    local_commit,
                    (if transition.result.is_some() { 3 } else { 1 })
                        + if evidence_written { 3 } else { 0 },
                )?;
                crate::timing::measure("sqlite.commit", || tx.commit()).map_err(commit_error)?;
                authority.materialized();
                Ok(transition.result.clone())
            },
            |error| matches!(error, ShenkoError::Storage(_)),
        )
    }

    pub(crate) fn recover_native_transition(
        &self,
        grant: &CommitAuthorityGrant,
        reference: &ObjectRef,
    ) -> Result<Option<TaskResult>, ShenkoError> {
        let authority = self.reserve_recovered_admission(grant.clone(), Vec::new(), Vec::new())?;
        self.apply_native_transition(reference, &authority, NativeApplyMode::Learned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_types::{
        evidence::{DecodeStatus, ObservationLevel},
        ids::{BranchId, ControllerEpoch, LedgerSeq, RuntimeGeneration, TaskRevision},
        object::{ArtifactRef, SchemaRef, VersionRef},
        operation::{AuthorityRef, OperationContractRef},
        store::WriteBatch,
        subject::{GenesisRef, SubjectGenesis, SubjectStep, SubjectStepState},
        task::{DispatchEligibility, ImplementationRef},
    };

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_store() -> (TempDir, Store, SubjectBranchHead) {
        let root = std::env::temp_dir().join(format!("shenko-native-t2-{}", EntityId::new()));
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(root.join("store.db"), root.join("cas")).unwrap();
        let agent = EntityId::new();
        let ledger_id = store.ledger.ledger_id();
        let precommit = CommitRef::new(ledger_id, LedgerSeq::ZERO);
        let obj = store
            .cas
            .seal_object(b"seed", "text/plain", "test", "raw", 1)
            .unwrap()
            .object;
        let first_id = EntityId::new();
        let genesis = SubjectGenesis {
            genesis_id: EntityId::new(),
            subject_id: agent,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: obj.clone(),
            initial_profile_ref: obj.clone(),
            home_manifest_ref: obj.clone(),
            bootstrap_event_ref: obj.clone(),
            created_commit: precommit,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id: agent,
            branch_id: BranchId::new(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration("fixture-gen".into()),
            genesis_ref: GenesisRef {
                ledger_id,
                genesis_id: genesis.genesis_id,
            },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: precommit,
            next_step_id: first_id,
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
        let first = SubjectStep {
            step_id: first_id,
            branch_id: head.branch_id.clone(),
            step_no: 1,
            expected_parent_commit: precommit,
            controller_epoch: head.controller_epoch,
            software_generation: head.software_generation.clone(),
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
        let root_task = TaskRecord::subject_root(head.subject_root_task_id, agent, obj, precommit);
        store
            .initialize_genesis(&genesis, &head, &first, &root_task)
            .unwrap();
        store.start_subject_dispatcher().unwrap();
        (TempDir(root), store, head)
    }

    #[test]
    fn failed_reason_extraction_covers_bash_plugins_bounds_redaction_and_fallback() {
        // 1. Bash non-zero exit with long multi-line CJK + ASCII stderr keeps exit_code and stderr tail.
        let long_prefix = "日志前缀测试".repeat(80);
        let bash_payload = serde_json::json!({
            "exit_code": 2,
            "stdout": "",
            "stderr": format!("{long_prefix}\nTraceback line 1\nPermissionError: cannot write /work/out.txt")
        });
        let bash_reason = extract_native_failure_summary(&bash_payload).expect("bash summary");
        assert!(bash_reason.contains("exit_code=2"), "{bash_reason}");
        assert!(
            bash_reason.contains("PermissionError: cannot write /work/out.txt"),
            "stderr tail must survive truncation: {bash_reason}"
        );
        assert!(
            bash_reason.chars().count() <= MAX_NATIVE_FAILED_REASON_CHARS,
            "must stay within {} chars: len={}",
            MAX_NATIVE_FAILED_REASON_CHARS,
            bash_reason.chars().count()
        );

        // 2. MCP plugin wrapper (e.g. web.read / github.read) unwraps nested JSON text cleanly.
        let web_read_payload = serde_json::json!({
            "status": "error",
            "text": "{\"error\":\"the site answered HTTP 404\",\"http_status\":404}"
        });
        let web_reason = extract_native_failure_summary(&web_read_payload).expect("web.read summary");
        assert!(web_reason.contains("http=404"), "{web_reason}");
        assert!(web_reason.contains("the site answered HTTP 404"), "{web_reason}");

        let gh_payload = serde_json::json!({
            "status": "error",
            "text": "{\"exit_code\":1,\"stderr\":\"gh: Not Found (HTTP 404)\",\"stdout\":\"\"}"
        });
        let gh_reason = extract_native_failure_summary(&gh_payload).expect("github.read summary");
        assert!(gh_reason.contains("exit_code=1"), "{gh_reason}");
        assert!(gh_reason.contains("HTTP 404"), "{gh_reason}");

        // 3. Credentials & base64 binary blobs are redacted before entering reason.
        let secret_payload = serde_json::json!({
            "error": "Authorization: Bearer secret_token_value, token ghp_abcdefghijklmnopqrstuvwxyz123456, image data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB"
        });
        let redacted = extract_native_failure_summary(&secret_payload).expect("redacted summary");
        assert!(!redacted.contains("secret_token_value"), "{redacted}");
        assert!(!redacted.contains("ghp_abcdef"), "{redacted}");
        assert!(!redacted.contains("iVBORw0KGgo"), "{redacted}");
        assert!(redacted.contains("<redacted>"), "{redacted}");
        assert!(redacted.contains("<binary omitted>"), "{redacted}");

        // 4. Unreadable / empty payloads fall back cleanly to LEGACY_NATIVE_FAILED_REASON.
        assert_eq!(
            native_failed_reason(Some(&serde_json::json!({})), None),
            LEGACY_NATIVE_FAILED_REASON
        );
        assert_eq!(
            native_failed_reason(Some(&serde_json::json!({"status": "error", "text": "{}"})), None),
            LEGACY_NATIVE_FAILED_REASON
        );
        assert_eq!(native_failed_reason(None, None), LEGACY_NATIVE_FAILED_REASON);
    }

    #[test]
    fn complete_native_task_populates_bounded_failure_reason_and_keeps_legacy_replay_compat() {
        let (_dir, store, head) = test_store();
        let commit = CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO);

        let run_case = |kind: &str, normalized_json: Option<serde_json::Value>, raw_bytes: &[u8], raw_media: &str| {
            let input_ref = store
                .cas
                .seal_object(b"{\"cmd\":\"test\"}", "application/json", "test", "input", 1)
                .unwrap()
                .object;
            let task = TaskRecord {
                record_schema_version: 1,
                task_id: EntityId::new(),
                task_revision: TaskRevision(1),
                record_revision: RecordRevision(1),
                agent_id: head.agent_id,
                conversation_id: head.agent_id,
                owner: TaskOwner::Conversation { id: head.agent_id },
                background: false,
                kind: kind.into(),
                definition_version: 1,
                implementation_ref: ImplementationRef {
                    plugin_id: head.agent_id,
                    artifact_digest: input_ref.digest.clone(),
                    registry_revision: 1,
                },
                input_ref: input_ref.clone(),
                state: TaskState::Pending { checkpoint_ref: None },
                abort_request: None,
                memos: serde_json::Map::from_iter([
                    (crate::child::NATIVE_CHILD.into(), serde_json::json!(true)),
                    (crate::child::NATIVE_INPUT.into(), serde_json::json!("object")),
                ]),
                residual_case_ids: vec![],
                created_by_step_id: None,
                dispatch_eligibility: DispatchEligibility::Ready,
                no_progress_crashes: 0,
                first_run_at: None,
                terminal_at: None,
                created_commit: commit,
                updated_commit: commit,
            };
            let mut batch = WriteBatch::new();
            batch.task_upserts.push(task.clone());
            store.commit(batch).unwrap();
            let claim = store
                .claim_native_task(task.task_id, task.implementation_ref.clone(), false)
                .unwrap()
                .expect("claim");
            let version_ref = VersionRef {
                artifact: ArtifactRef {
                    digest: input_ref.digest.clone(),
                    locator: "cas://fixture".into(),
                },
                symbol: kind.into(),
                schema: SchemaRef {
                    name: kind.into(),
                    major: 1,
                    digest: input_ref.digest.clone(),
                },
            };
            let mut op = OperationRecord {
                record_schema_version: 1,
                operation_id: claim.operation_id,
                record_revision: RecordRevision(0),
                task_id: claim.task.task_id,
                logical_key: format!("{kind}/case"),
                operation_name: kind.into(),
                input_schema_version: 1,
                output_schema_version: 1,
                final_input_ref: input_ref.clone(),
                input_digest: input_ref.digest.clone(),
                contract_ref: OperationContractRef {
                    plugin_id: head.agent_id,
                    artifact_digest: input_ref.digest.clone(),
                    contract_digest: input_ref.digest.clone(),
                    receipt_reader_ref: version_ref.clone(),
                },
                resource_bindings_ref: input_ref.clone(),
                authority_ref: AuthorityRef {
                    delegation_id: claim.task.task_id,
                    delegation_revision: RecordRevision(1),
                    decision_ref: EntityId::new(),
                },
                acceptance_predicate_ref: input_ref.clone(),
                retry_contract_ref: input_ref.clone(),
                checkpoint_scope_ref: None,
                state: OperationState::InFlight,
                outcome: None,
                outcome_conflict: false,
                effect_status: EffectStatus::Unknown,
                retry_of: None,
                compensates: None,
                possible_duplicate_of: vec![],
                prepared_commit: commit,
                evidence_through: None,
            };
            let mut attempt = AttemptRecord {
                record_schema_version: 1,
                attempt_id: EntityId::new(),
                operation_id: claim.operation_id,
                attempt_no: 1,
                invocation_id: claim.invocation.invocation_id,
                worker_id: claim.invocation.worker_id,
                node_id: claim.invocation.node_id,
                epoch: claim.invocation.epoch,
                implementation_ref: version_ref,
                dispatch_stage: AttemptDispatchStage::Armed,
                armed_commit: commit,
                provider_handle: None,
                provider_idempotency: None,
                transport_ref: None,
                started_at: Some(chrono::Utc::now()),
                last_observed_at: Some(chrono::Utc::now()),
                final_receipt_id: None,
            };
            assert!(store.arm_external_operation(&claim.invocation, &mut op, &mut attempt).unwrap().is_none());
            let raw_ref = store
                .cas
                .seal_object(raw_bytes, raw_media, "test", "raw-evidence", 1)
                .unwrap()
                .object;
            let normalized_ref = normalized_json.as_ref().map(|val| {
                store
                    .cas
                    .seal_object(&serde_json::to_vec(val).unwrap(), "application/json", "test", "norm", 1)
                    .unwrap()
                    .object
            });
            let receipt = EvidenceReceipt {
                record_schema_version: 1,
                receipt_id: EntityId::new(),
                operation_id: Some(op.operation_id),
                attempt_id: Some(attempt.attempt_id),
                source_id: kind.into(),
                source_instance_id: "fixture".into(),
                source_event_key: None,
                producer_epoch: None,
                producer_schema_version: Some("1".into()),
                raw_ref: raw_ref.clone(),
                decoder_ref: None,
                decode_status: DecodeStatus::Decoded,
                observation_level: Some(ObservationLevel::RemoteCompleted),
                normalized_ref,
                observed_at: Some(chrono::Utc::now()),
                received_commit: attempt.armed_commit,
            };
            let resolved_op = store
                .record_external_evidence(
                    op.operation_id,
                    attempt.attempt_id,
                    receipt.clone(),
                    Some(OperationOutcome::Failed),
                    EffectStatus::None,
                )
                .unwrap();
            let running_task = store.external_task(claim.task.task_id).unwrap();
            let ended_attempt = store.external_operation_attempt(op.operation_id).unwrap();
            let stored_receipt = store.external_evidence(receipt.receipt_id).unwrap();
            let settled = store
                .complete_native_task(&claim, &resolved_op)
                .unwrap()
                .expect("task result");
            (claim, running_task, resolved_op, ended_attempt, stored_receipt, raw_ref, settled)
        };

        // Case A: bash failure populates exit_code + stderr tail while preserving full raw CAS evidence.
        let full_raw = format!("{{\"exit_code\":127,\"stderr\":\"{}\\nsh: missing_bin: not found\"}}", "x".repeat(600));
        let norm_bash = serde_json::from_str::<serde_json::Value>(&full_raw).unwrap();
        let (claim, running_task, resolved_op, ended_attempt, receipt, raw_ref, bash_res) =
            run_case("bash", Some(norm_bash.clone()), full_raw.as_bytes(), "application/json");
        match &bash_res.outcome {
            TaskOutcome::Failed { reason } => {
                assert!(reason.contains("exit_code=127"), "{reason}");
                assert!(reason.contains("sh: missing_bin: not found"), "{reason}");
                assert!(reason.chars().count() <= MAX_NATIVE_FAILED_REASON_CHARS);
            }
            other => panic!("expected Failed outcome, got {other:?}"),
        }
        assert_eq!(bash_res.evidence_ref, raw_ref);
        assert_eq!(store.cas.read_object(&bash_res.evidence_ref.digest).unwrap(), full_raw.as_bytes());

        // Legacy persisted NativeT2Plan with LEGACY_NATIVE_FAILED_REASON must still validate cleanly,
        // while a tampered arbitrary reason must be rejected.
        let legacy_plan = NativeT2Plan {
            phase: NativeT2Phase::Complete { invocation: claim.invocation.clone() },
            task: running_task.clone(),
            completion: CompletionMemo {
                operation_id: resolved_op.operation_id,
                receipt_id: receipt.receipt_id,
                invocation_id: ended_attempt.invocation_id,
                outcome: TaskOutcome::Failed {
                    reason: LEGACY_NATIVE_FAILED_REASON.into(),
                },
                result: Some(norm_bash.clone()),
                evidence_ref: raw_ref.clone(),
            },
            operation: resolved_op.clone(),
            attempt: ended_attempt.clone(),
            evidence: receipt.clone(),
        };
        legacy_plan.validate(&head).expect("legacy failed reason remains replay-compatible");
        store.verify_native_evidence(&legacy_plan).expect("legacy failed reason passes evidence check");

        let mut tampered_plan = legacy_plan.clone();
        tampered_plan.completion.outcome = TaskOutcome::Failed {
            reason: "forged reason not present in E1".into(),
        };
        assert!(tampered_plan.validate(&head).is_err(), "tampered reason must fail plan validation");
        assert!(store.verify_native_evidence(&tampered_plan).is_err(), "tampered reason must fail evidence check");

        // Case B: binary/unreadable failure with no normalized JSON falls back safely to LEGACY_NATIVE_FAILED_REASON.
        let (_, _, _, _, _, _, fallback_res) =
            run_case("opaque.tool", None, &[0xff, 0x00, 0xfe, 0x01], "application/octet-stream");
        assert_eq!(
            fallback_res.outcome,
            TaskOutcome::Failed {
                reason: LEGACY_NATIVE_FAILED_REASON.into(),
            }
        );

        // Case C: `normalized_ref = None` with valid `application/json` `raw_ref` extracts
        // the bounded failure summary consistently across `complete_native_task`,
        // `NativeT2Plan::validate`, and `verify_native_evidence`.
        let raw_json_bytes = br#"{"http_status":503,"error":"upstream gateway timeout"}"#;
        let (raw_claim, raw_running, raw_op, raw_attempt, raw_receipt, raw_obj_ref, raw_res) =
            run_case("web.read", None, raw_json_bytes, "application/json");
        match &raw_res.outcome {
            TaskOutcome::Failed { reason } => {
                assert!(reason.contains("http=503"), "{reason}");
                assert!(reason.contains("upstream gateway timeout"), "{reason}");
                assert!(reason.chars().count() <= MAX_NATIVE_FAILED_REASON_CHARS);
            }
            other => panic!("expected Failed outcome from raw JSON, got {other:?}"),
        }
        let raw_plan = NativeT2Plan {
            phase: NativeT2Phase::Complete { invocation: raw_claim.invocation.clone() },
            task: raw_running.clone(),
            completion: CompletionMemo {
                operation_id: raw_op.operation_id,
                receipt_id: raw_receipt.receipt_id,
                invocation_id: raw_attempt.invocation_id,
                outcome: raw_res.outcome.clone(),
                result: None,
                evidence_ref: raw_obj_ref.clone(),
            },
            operation: raw_op.clone(),
            attempt: raw_attempt.clone(),
            evidence: raw_receipt.clone(),
        };
        raw_plan.validate(&head).expect("raw JSON failure reason validates in plan");
        store.verify_native_evidence(&raw_plan).expect("raw JSON failure reason matches E1");

        let mut raw_legacy_plan = raw_plan.clone();
        raw_legacy_plan.completion.outcome = TaskOutcome::Failed {
            reason: LEGACY_NATIVE_FAILED_REASON.into(),
        };
        raw_legacy_plan.validate(&head).expect("legacy fallback remains valid for normalized=None");
        store.verify_native_evidence(&raw_legacy_plan).expect("legacy fallback passes evidence check");

        let mut raw_tampered_plan = raw_plan;
        raw_tampered_plan.completion.outcome = TaskOutcome::Failed {
            reason: "forged raw failure reason".into(),
        };
        assert!(
            store.verify_native_evidence(&raw_tampered_plan).is_err(),
            "tampered reason must fail raw E1 verification when normalized_ref is None"
        );
    }
}
