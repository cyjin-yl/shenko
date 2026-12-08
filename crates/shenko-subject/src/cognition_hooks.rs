//! Async dispatch of installed cognition capability decisions.

use shenko_kernel::hooks::{HookPayload, HookPointId, HookSnapshot};
use shenko_types::cognition::{
    CAP_ATTENTION_POLICY, CAP_IDLE_PERCEPTION, CAP_SUBJECT_FRAME, CapabilityDecision,
};

#[derive(Debug, Default)]
pub(super) struct CognitionDecisions {
    pub frame: Option<CapabilityDecision>,
    pub idle: Option<CapabilityDecision>,
    pub attention: Option<CapabilityDecision>,
}

pub(super) async fn resolve_cognition(hooks: Option<&HookSnapshot>) -> CognitionDecisions {
    CognitionDecisions {
        frame: dispatch_capability(hooks, HookPointId::SUBJECT_ROLE_FRAME, CAP_SUBJECT_FRAME).await,
        idle: dispatch_capability(
            hooks,
            HookPointId::SUBJECT_IDLE_PERCEPTION,
            CAP_IDLE_PERCEPTION,
        )
        .await,
        attention: dispatch_capability(
            hooks,
            HookPointId::SUBJECT_ATTENTION_POLICY,
            CAP_ATTENTION_POLICY,
        )
        .await,
    }
}

/// Dispatch one capability point under the step's already-leased hook graph.
/// Missing points, handler failures and malformed decisions all preserve the
/// compiled fallback; ambiguity remains a typed decision for disclosure.
pub(super) async fn dispatch_capability(
    hooks: Option<&HookSnapshot>,
    point: HookPointId,
    capability: &'static str,
) -> Option<CapabilityDecision> {
    let hooks = hooks?;
    let dispatch = hooks
        .dispatch(&HookPayload::Custom {
            point: point.clone(),
            value: serde_json::json!({ "capability": capability }),
        })
        .await;
    if !dispatch.point_declared {
        return None;
    }
    if !dispatch.allows() || dispatch.results.iter().any(|result| result.error.is_some()) {
        tracing::warn!(
            %point,
            capability,
            "cognition capability hook failed; the compiled fallback stays in force"
        );
        return None;
    }
    let value = dispatch.decision?;
    match serde_json::from_value::<CapabilityDecision>(value) {
        Ok(decision) => Some(decision),
        Err(error) => {
            tracing::warn!(
                %point,
                capability,
                %error,
                "cognition capability hook returned an invalid decision; the compiled fallback stays in force"
            );
            None
        }
    }
}
