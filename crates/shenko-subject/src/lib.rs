//! Continuous subject loop
//! "没有外部消息也继续下一步" — subject never stops for empty queue.
pub mod child;
pub mod dispatch;
pub mod inbox;
mod attitude_application;
mod authored_controls;
mod child_receipt_verdicts;
mod cognition_hooks;
mod context_projection;
mod interrupt_policy;
mod not_executed;
mod observability;
pub mod loop_runner;
pub mod outbox;
mod own_time;
pub use own_time::{
    MAX_WAIT_CONDITION_SUMMARY_CHARS, summarize_wait_condition, summarize_wake_filter,
    wait_status_line,
};
pub mod model_child;
mod model_child_calls;
mod tool_lookup;
pub mod intervention;
mod quota_gate;
mod resource_policy;
mod subject_receipt;
pub mod quota_runtime;
pub mod quota_strategies;
pub mod stream_journal;
mod runtime_hygiene;
pub use runtime_hygiene::{inflight_tasks_text, outbound_publications_text};
mod time_awareness;
pub use time_awareness::{inbox_backlog_text, interruption_text, time_awareness_text};

pub use child::*;
pub use dispatch::*;
pub use inbox::*;
pub use loop_runner::*;
pub use outbox::*;
pub use model_child::ModelChildHandler;
pub use intervention::PmaEvaluateHandler;
pub use quota_strategies::{QuotaStrategyPlugin, QuotaStrategyService};
pub use stream_journal::SubjectStreamJournal;

pub mod output;
pub mod native_output;

pub use context_projection::{
    IDLE_CONTINUATION_PROMPT, input_model_caps, runtime_tool_result_message, selectable_event_text,
    selectable_events_prompt, selectable_events_prompt_with_universe, staged_message_text,
    staged_message_text_for_agent, staged_quoted_author, web_attachments_text,
};

/// The stable system-prompt prefix every subject step ships: the subject
/// contract followed by the output protocol, in the order
/// defines. Behavior evaluation binds to this exact text instead of a copy, so
/// a prompt change cannot silently pass a stale harness.
pub fn canonical_system_prompt(_channels: &shenko_types::channel::ChannelRegistry) -> String {
    let mut prompt = String::from(loop_runner::SUBJECT_CONTRACT);
    prompt.push_str("\n\n");
    prompt.push_str(native_output::CONTRACT);
    prompt
}

/// The stable prefix with the subject's own role frame.
///
/// The frame replaces only the role text; the output protocol stays the
/// kernel's, because it is the ABI the control-line parser and the channel
/// plugins depend on. A frame that wanted a different output protocol would
/// be a different kernel, not a different frame.
pub fn subject_prompt_with_frame(
    frame: &str,
    _channels: &shenko_types::channel::ChannelRegistry,
) -> String {
    let mut prompt = String::from(frame);
    prompt.push_str("\n\n");
    prompt.push_str(native_output::CONTRACT);
    prompt
}
