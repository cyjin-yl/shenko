//! Pure verdicts shared by model-child and memory-intervention inference receipts.

use shenko_broker::{
    broker::DispatchFence,
    request::{InferenceStatus, TerminationKind},
};
use shenko_store::child::NativeDispatchTransition;

/// Convert the durable native send transition into the broker's send fence.
/// `AlreadyCommitted` remains recoverable debt and can never authorize a resend.
pub(crate) const fn dispatch_fence(transition: NativeDispatchTransition) -> DispatchFence {
    match transition {
        NativeDispatchTransition::Won => DispatchFence::Send,
        NativeDispatchTransition::Fenced => DispatchFence::Fenced,
        NativeDispatchTransition::AlreadyCommitted => DispatchFence::Unknown,
    }
}

/// Whether a provider response reached the terminal stop boundary accepted by
/// the inference contract. The caller retains its own receipt and settlement
/// behavior after applying this pure classification.
pub(crate) fn generation_complete(
    status: InferenceStatus,
    termination: TerminationKind,
    stop_reason: Option<&str>,
    called_tools: bool,
) -> bool {
    status == InferenceStatus::Success
        && termination == TerminationKind::ProviderTerminal
        && stop_reason.is_some_and(|reason| matches!(reason, "stop" | "end_turn" | "stop_sequence")
            || (called_tools && matches!(reason, "tool_calls" | "tool_use" | "function_call")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_transitions_preserve_send_fence_semantics() {
        assert_eq!(
            dispatch_fence(NativeDispatchTransition::Won),
            DispatchFence::Send
        );
        assert_eq!(
            dispatch_fence(NativeDispatchTransition::Fenced),
            DispatchFence::Fenced
        );
        assert_eq!(
            dispatch_fence(NativeDispatchTransition::AlreadyCommitted),
            DispatchFence::Unknown
        );
    }

    #[test]
    fn generation_completion_accepts_only_contract_stop_reasons() {
        for stop_reason in ["stop", "end_turn", "stop_sequence"] {
            assert!(generation_complete(
                InferenceStatus::Success,
                TerminationKind::ProviderTerminal,
                Some(stop_reason),
                false,
            ));
        }
        for (status, termination, stop_reason) in [
            (
                InferenceStatus::Failed,
                TerminationKind::ProviderTerminal,
                Some("stop"),
            ),
            (
                InferenceStatus::Success,
                TerminationKind::TransportRejected,
                Some("stop"),
            ),
            (
                InferenceStatus::Success,
                TerminationKind::ProviderTerminal,
                None,
            ),
            (
                InferenceStatus::Success,
                TerminationKind::ProviderTerminal,
                Some("length"),
            ),
        ] {
            assert!(!generation_complete(status, termination, stop_reason, false));
        }
    }
}
