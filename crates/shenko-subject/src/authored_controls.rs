//! Authored input controls: `[dispose]`, `[obligation]`, `[dialogue]`,
//! `[dnd]`, `[steer]`, `[reconcile]`. These are the subject's own durable
//! decisions about its inputs, attention and unfinished external effects —
//! dispositions with reasons/priority/review times, durable obligations,
//! dialogue turns to children, bounded do-not-disturb switches, adopted
//! steers and explicit acceptance of an unknown effect. Parsing rejects
//! malformed or unbounded controls at the model boundary; the store
//! re-validates the sealed decision at S1.

use shenko_types::error::{ErrorScope, ProtocolError, RetryStrategy, ShenkoError};
use shenko_types::ids::EntityId;
use shenko_types::output::{
    AttentionSpec,
    DialogueSpec,
    DispositionSpec,
    ObligationSpec,
    PolicySpec,
    ReconcileSpec,
    SteerSpec,
    TaskCancelSpec,
};
use shenko_types::subject::{AttentionPhase, AttentionState, Disposition, ObligationTerminalChange};
pub(super) trait ControlLocation: Copy {
    fn rejection(self, reason: &str) -> serde_json::Value;
}
impl ControlLocation for u64 {
    fn rejection(self, reason: &str) -> serde_json::Value { serde_json::json!({"line":self,"reason":reason,"protocol":3}) }
}
impl ControlLocation for &shenko_types::output::ProviderToolCall {
    fn rejection(self, reason: &str) -> serde_json::Value { serde_json::json!({"tool_call_id":self.id,"tool":self.name,"reason":reason}) }
}
fn invalid(line: impl ControlLocation, reason: &str) -> ShenkoError {
    ProtocolError::new(
        "CONTROL_PROTOCOL_INVALID",
        ErrorScope::Request,
        RetryStrategy::NewRevision,
    )
    .with_details(line.rejection(reason))
    .into()
}

/// Keep the original typed parse cause in durable R0 feedback. A complete
/// JSON object can still contain an invalid UUID, missing field or unknown
/// enum value; reporting all of these as an object-syntax error misdirects
/// the next correction. Parsing and the subsequent semantic checks stay
/// identical to the direct `from_str` calls.
fn parse_json<T: serde::de::DeserializeOwned>(
    value: &str,
    line_no: impl ControlLocation,
    control: &str,
) -> Result<T, ShenkoError> {
    serde_json::from_str(value).map_err(|error| {
        let category = match error.classify() {
            serde_json::error::Category::Io => "read",
            serde_json::error::Category::Syntax => "syntax",
            serde_json::error::Category::Data => "field/type",
            serde_json::error::Category::Eof => "incomplete",
        };
        invalid(line_no, &format!("{control} JSON {category} error: {error}"))
    })
}

/// `[dispose] {"event_id":..., ...}` — the subject's authored disposition of
/// one input event selected into this step's S0.
pub(super) fn parse_disposition(value: &str, line_no: impl ControlLocation) -> Result<DispositionSpec, ShenkoError> {
    let spec: DispositionSpec = parse_json(value, line_no, "dispose")?;
    validate_disposition_spec(spec, line_no)
}

/// Native `dispose` tool parser: resolves unambiguous 8–35 char hex/hyphen
/// `event_id` / `event_ids` prefixes against the current step's visible events
/// into full canonical UUIDs before validating `DispositionSpec`.
pub(super) fn parse_disposition_with_candidates(
    value: &str,
    line_no: impl ControlLocation,
    candidates: &[EntityId],
) -> Result<DispositionSpec, ShenkoError> {
    let raw: serde_json::Value = parse_json(value, line_no, "dispose")?;
    let resolved = shenko_types::output::resolve_disposition_args(raw, candidates)
        .map_err(|reason| invalid(line_no, &reason))?;
    let spec: DispositionSpec = serde_json::from_value(resolved).map_err(|error| {
        let category = match error.classify() {
            serde_json::error::Category::Io => "read",
            serde_json::error::Category::Syntax => "syntax",
            serde_json::error::Category::Data => "field/type",
            serde_json::error::Category::Eof => "incomplete",
        };
        invalid(line_no, &format!("dispose JSON {category} error: {error}"))
    })?;
    validate_disposition_spec(spec, line_no)
}

fn validate_disposition_spec(
    spec: DispositionSpec,
    line_no: impl ControlLocation,
) -> Result<DispositionSpec, ShenkoError> {
    let targets = spec.target_event_ids();
    if targets.is_empty() {
        return Err(invalid(line_no, "dispose requires event_id or a non-empty event_ids array"));
    }
    if targets.iter().any(|id| *id == EntityId::nil()) {
        return Err(invalid(line_no, "dispose requires real durable event ids, not nil"));
    }
    // `observed` is read-only history: sealed decisions written before the
    // disposition language was fixed recorded an unhandled input that way.
    // A new decision has to say what it did with the event — acknowledged,
    // deferred, delegated or ignored — so the legacy value is refused here
    // instead of being newly authored.
    if spec.disposition == Disposition::Observed {
        return Err(invalid(
            line_no,
            "obsolete disposition observed; name acknowledged, deferred, delegated or ignored",
        ));
    }
    // `reason` is optional for every disposition. The spec is kept verbatim
    // so sealed call arguments round-trip; the neutral default reason is
    // written into the durable EventDisposition at S1 assembly.
    Ok(spec)
}

/// `[obligation] {...}` — a durable obligation read back into later S0
/// projections until completed or cancelled.
pub(super) fn parse_obligation(value: &str, line_no: impl ControlLocation) -> Result<ObligationSpec, ShenkoError> {
    let spec: ObligationSpec = parse_json(value, line_no, "obligation")?;
    validate_obligation_spec(spec, line_no)
}

/// Native `obligation` tool parser: resolves an optional 8–35 char hex/hyphen
/// `origin_event_id` prefix into a full canonical UUID before validating
/// `ObligationSpec`.
pub(super) fn parse_obligation_with_resolver<F>(
    value: &str,
    line_no: impl ControlLocation,
    resolve_origin: F,
) -> Result<ObligationSpec, ShenkoError>
where
    F: FnMut(&str) -> Result<EntityId, String>,
{
    let raw: serde_json::Value = parse_json(value, line_no, "obligation")?;
    let resolved = shenko_types::output::resolve_obligation_args_with(raw, resolve_origin)
        .map_err(|reason| invalid(line_no, &reason))?;
    let spec: ObligationSpec = serde_json::from_value(resolved).map_err(|error| {
        let category = match error.classify() {
            serde_json::error::Category::Io => "read",
            serde_json::error::Category::Syntax => "syntax",
            serde_json::error::Category::Data => "field/type",
            serde_json::error::Category::Eof => "incomplete",
        };
        invalid(line_no, &format!("obligation JSON {category} error: {error}"))
    })?;
    validate_obligation_spec(spec, line_no)
}

fn validate_obligation_spec(
    spec: ObligationSpec,
    line_no: impl ControlLocation,
) -> Result<ObligationSpec, ShenkoError> {
    if spec.description.trim().is_empty() {
        return Err(invalid(line_no, "obligation description must not be blank"));
    }
    if spec.description.len() > 64 * 1024 {
        return Err(invalid(line_no, "obligation description too large"));
    }
    Ok(spec)
}

/// Explicit terminal change of one obligation shown in this step’s S0.
pub(super) fn parse_obligation_terminal(
    value: &str,
    line_no: impl ControlLocation,
) -> Result<ObligationTerminalChange, ShenkoError> {
    let change: ObligationTerminalChange = parse_json(value, line_no, "obligation:terminal")?;
    if change.obligation_id == EntityId::nil() || change.reason.trim().is_empty() {
        return Err(invalid(line_no, "obligation:terminal requires a durable target and nonblank reason"));
    }
    Ok(change)
}

/// `[dialogue] {...}` — an authored turn to a durable task.
pub(super) fn parse_dialogue(value: &str, line_no: impl ControlLocation) -> Result<DialogueSpec, ShenkoError> {
    let spec: DialogueSpec = parse_json(value, line_no, "dialogue")?;
    if spec.target_task_id == EntityId::nil() {
        return Err(invalid(line_no, "dialogue requires the target task id"));
    }
    if spec.message.trim().is_empty() {
        return Err(invalid(line_no, "dialogue message must not be blank"));
    }
    if spec.message.len() > 64 * 1024 {
        return Err(invalid(line_no, "dialogue message too large"));
    }
    // `to_subject` is how a child answers its parent. The subject loop only
    // addresses a child, so an authored `to_subject` turn is a protocol
    // error rather than a message delivered in the wrong direction.
    if spec.direction != shenko_types::subject::DialogueDirection::ToChild {
        return Err(invalid(
            line_no,
            "dialogue from the subject addresses a child; to_subject is a child's own direction",
        ));
    }
    Ok(spec)
}

pub(super) fn parse_task_cancel(value: &str, line_no: u64) -> Result<TaskCancelSpec, ShenkoError> {
    let spec: TaskCancelSpec = parse_json(value, line_no, "task:cancel")?;
    if spec.task_id == EntityId::nil() {
        return Err(invalid(line_no, "task cancellation requires a real task id"));
    }
    if spec.reason.trim().is_empty() || spec.reason.len() > 600 {
        return Err(invalid(line_no, "task cancellation requires a bounded reason"));
    }
    Ok(spec)
}

/// `[dnd] {...}` — the subject's own attention switch. Off is bounded:
/// it names the silenced sources and a review time, never an unbounded
/// silent switch.
pub(super) fn parse_dnd(value: &str, line_no: impl ControlLocation) -> Result<AttentionSpec, ShenkoError> {
    let spec: AttentionSpec = parse_json(value, line_no, "dnd")?;
    if spec.reason.trim().is_empty() {
        return Err(invalid(line_no, "attention decision requires a reason"));
    }
    let phase = spec.phase.unwrap_or(if spec.state == AttentionState::Off {
        AttentionPhase::Active
    } else {
        AttentionPhase::Off
    });
    if matches!(phase, AttentionPhase::Proposed | AttentionPhase::Active)
        && (spec.sources.is_empty() || spec.review_after.is_none())
    {
        return Err(invalid(
            line_no,
            "proposed or active attention requires the silenced sources and a review time",
        ));
    }
    if (matches!(phase, AttentionPhase::Proposed | AttentionPhase::Active)
        && spec.state != AttentionState::Off)
        || (matches!(phase, AttentionPhase::Ending | AttentionPhase::Off)
            && spec.state != AttentionState::Active)
    {
        return Err(invalid(line_no, "attention phase contradicts the effective state"));
    }
    if spec.tasks.iter().any(|task| *task == shenko_types::ids::EntityId::nil()) {
        return Err(invalid(line_no, "attention task scope contains a nil task id"));
    }
    if let Some(rule) = &spec.penetration
        && (rule.sources.is_empty() && rule.tasks.is_empty())
    {
        return Err(invalid(line_no, "attention penetration rule must name a source or task"));
    }
    Ok(spec)
}

/// `[steer] {"submission_id":"..."}` — the subject's adoption of one live
/// steer carried into this step. The submission key must be a real one; the
/// loop binds it to the selected event and the store re-checks that binding
/// at S1, so a fabricated key cannot enter the decision.
pub(super) fn parse_steer(value: &str, line_no: impl ControlLocation) -> Result<SteerSpec, ShenkoError> {
    let spec: SteerSpec = parse_json(value, line_no, "steer")?;
    if spec.submission_id.trim().is_empty() {
        return Err(invalid(line_no, "steer requires the submission key"));
    }
    Ok(spec)
}

/// `[reconcile] {...}` — the subject accepts one unknown external effect for
/// now. It names a case that was carried into this step's S0 and the receipts
/// its reading rests on; it never claims the effect did not happen.
/// `[policy] {...}` — the subject's own request about its runtime policy.
///
/// The request is durable and visible; whether this installation can serve
/// it is a fact the subject sees in its next step.
pub(super) fn parse_policy(value: &str, line_no: impl ControlLocation) -> Result<PolicySpec, ShenkoError> {
    let spec: PolicySpec = parse_json(value, line_no, "policy")?;
    if spec.description.trim().is_empty() {
        return Err(invalid(line_no, "policy request requires a description"));
    }
    if spec.description.len() > 4096 {
        return Err(invalid(line_no, "policy description too large"));
    }
    if spec.resource_share.is_some()
        && spec.kind != shenko_types::output::PolicyRequestKind::ResourceShare
    {
        return Err(invalid(line_no, "resource_share preferences require resource_share policy"));
    }
    if spec.target_revision.is_some()
        && spec.kind != shenko_types::output::PolicyRequestKind::ResourceShare
    {
        return Err(invalid(line_no, "target_revision is only valid for resource_share policy"));
    }
    if let Some(change) = &spec.resource_share {
        change
            .validate()
            .map_err(|reason| invalid(line_no, reason))?;
    }
    Ok(spec)
}

pub(super) fn parse_reconcile(value: &str, line_no: impl ControlLocation) -> Result<ReconcileSpec, ShenkoError> {
    let spec: ReconcileSpec = parse_json(value, line_no, "reconcile")?;
    if spec.case_id == EntityId::nil() {
        return Err(invalid(line_no, "reconcile requires the case id"));
    }
    if spec.reason_refs.is_empty() {
        return Err(invalid(
            line_no,
            "reconcile requires the evidence its reading rests on",
        ));
    }
    if spec.reason_refs.iter().any(|id| *id == EntityId::nil()) {
        return Err(invalid(line_no, "reconcile reason refs must be identities"));
    }
    if spec.remaining_impact.trim().is_empty() {
        return Err(invalid(
            line_no,
            "reconcile requires the remaining impact",
        ));
    }
    if spec.remaining_impact.len() > 64 * 1024 {
        return Err(invalid(line_no, "reconcile remaining impact too large"));
    }
    Ok(spec)
}

