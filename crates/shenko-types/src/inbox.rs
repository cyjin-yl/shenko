//! Inbox event protocol data
//!
//! What arrives in the subject's inbox is plain data. It is defined here so
//! that a plugin that produces or inspects inbox events does not have to
//! depend on the subject crate. The queue
//! that carries these events stays with the subject.
use crate::ids::EntityId;
use serde::{Deserialize, Serialize};

/// The inbox event kind the subject's own due-obligation wakes arrive under.
///
/// The value is the serialized [`InboxEventKind::SelfWake`] name: the durable
/// admission contract binds the kind argument to the complete original, so
/// the two spellings can never drift apart.
pub const SELF_WAKE_KIND: &str = "self_wake";

/// The inbox source the subject's own wakes arrive from (the
/// subject produces this fact about itself, no external channel does).
pub const SUBJECT_WAKE_SOURCE: &str = "subject";

/// The inbox source of the subject's own do-not-disturb expiry notice.
pub const SUBJECT_ATTENTION_SOURCE: &str = "subject-attention";

/// The payload kind of a recoverable do-not-disturb expiry notice.
pub const DND_ENDED_KIND: &str = "dnd.ended";

/// The payload kind of a merged Progress/InterruptPolicy stall suggestion.
pub const INTERRUPT_STALL_KIND: &str = "interrupt.stall";

/// The inbox source of a finite child's durable dialogue to its subject.
pub const CHILD_DIALOGUE_SOURCE: &str = "model-child";

/// The internal control source for independent filter-health evidence.
pub const FILTER_HEALTH_SOURCE: &str = "subject-filter-health";

/// Default bounded page size for reading the originals held by DND.
pub const INTERRUPTION_PAGE_SIZE: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxEvent {
    pub event_id: EntityId,
    pub kind: InboxEventKind,
    pub payload: serde_json::Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub source: String,
}

/// 网页入站记录使用服务器实际接受提交的时间。
pub const WEB_INPUT_SOURCE: &str = "web_ui";

impl InboxEvent {
    /// 从持久消息读取时刻和出处，供模型和 Inspect 使用同一事实。
    pub fn message_time(&self) -> Option<(&'static str, chrono::DateTime<chrono::Utc>)> {
        if self.kind != InboxEventKind::Message {
            return None;
        }
        if self.source == WEB_INPUT_SOURCE {
            return Some(("网页提交时间", self.created_at));
        }
        if let Ok(envelope) = crate::channel::ChannelEnvelope::deserialize(&self.payload) {
            if let Some(at) = envelope.occurred_at {
                return Some(("平台发送时间", at));
            }
            return Some(("接收时间（来源时间未知）", envelope.received_at));
        }
        Some(("接收时间（来源时间未知）", self.created_at))
    }

    /// Classification supplied by the ingress owner, never by message text.
    /// Urgency changes attention only; it conveys no authority.
    pub fn is_interactive(&self) -> bool {
        matches!(self.kind, InboxEventKind::Message | InboxEventKind::MediaPriority)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxEventKind {
    Message,
    TaskResult,
    MemoryResult,
    SemanticWaitCheck,
    SystemEvent,
    /// A Playground artifact changed (PUT or backend action).
    ArtifactChanged,
    /// A durable transcript revision of one continuous-media stream segment
    /// (partial, final, superseded or final-correction).
    MediaRevision,
    /// A media stream opened or reached a terminal state (cancelled,
    /// disconnected, ended).
    MediaStream,
    /// An admitted recording control (start/stop) with the recording's
    /// projection state.
    MediaRecording,
    /// A media session priority input (barge-in, interjection, stop
    /// playback, urgent message).
    MediaPriority,
    /// A durable subject obligation reached its `due_at` time (
    /// R071/R072 proactive steps). The subject itself produces this fact;
    /// the obligation row, not this wake, remains the authority.
    SelfWake,
}
