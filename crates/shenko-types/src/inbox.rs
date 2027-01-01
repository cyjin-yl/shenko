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

    /// Purely structural origin classification derived from ingress metadata
    /// (`source`, `kind`, `reply_target`, `account`, platform `mentions`).
    /// Never inspects message body text or keywords.
    pub fn category(&self) -> InboxEventCategory {
        let kind_str = match self.kind {
            InboxEventKind::Message => "message",
            InboxEventKind::TaskResult => "task_result",
            InboxEventKind::MemoryResult => "memory_result",
            InboxEventKind::SemanticWaitCheck => "semantic_wait_check",
            InboxEventKind::SystemEvent => "system_event",
            InboxEventKind::ArtifactChanged => "artifact_changed",
            InboxEventKind::MediaRevision => "media_revision",
            InboxEventKind::MediaStream => "media_stream",
            InboxEventKind::MediaRecording => "media_recording",
            InboxEventKind::MediaPriority => "media_priority",
            InboxEventKind::SelfWake => "self_wake",
        };
        classify_inbox_event_parts(&self.source, kind_str, &self.payload)
    }
}

/// Structural origin category of one inbox event for grouped projection and
/// objective `dispose` receipt reporting. Derived strictly from platform/ingress
/// metadata, never from message prose or keywords.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxEventCategory {
    /// Direct console (`web_ui`) or one-to-one private conversation.
    Direct {
        conversation_key: String,
        label: String,
    },
    /// Group conversation where platform-structured `mentions` explicitly hits self.
    GroupMentionSelf {
        conversation_key: String,
        label: String,
    },
    /// Non-message / system / child-dialogue / unclassified event.
    Other {
        conversation_key: String,
        label: String,
    },
    /// Group conversation without platform-structured `@self` mention.
    GroupOther {
        conversation_key: String,
        label: String,
    },
}

impl InboxEventCategory {
    pub fn label(&self) -> &str {
        match self {
            Self::Direct { label, .. }
            | Self::GroupMentionSelf { label, .. }
            | Self::Other { label, .. }
            | Self::GroupOther { label, .. } => label,
        }
    }

    pub fn conversation_key(&self) -> &str {
        match self {
            Self::Direct { conversation_key, .. }
            | Self::GroupMentionSelf { conversation_key, .. }
            | Self::Other { conversation_key, .. }
            | Self::GroupOther { conversation_key, .. } => conversation_key,
        }
    }
}

/// Whether platform-structured mention metadata explicitly targets this bot's
/// own account (not `@all`, not another member, and not an echo of own output).
pub fn payload_mentions_self(payload: &serde_json::Value) -> bool {
    if payload
        .pointer("/actor/own_account")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return false;
    }
    let segment_mentions_you = payload
        .pointer("/content/segments")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|segments| {
            segments.iter().any(|seg| {
                seg.get("kind").and_then(serde_json::Value::as_str) == Some("mention")
                    && seg.get("is_you").and_then(serde_json::Value::as_bool) == Some(true)
            })
        });
    if segment_mentions_you {
        return true;
    }
    let Some(mentions) = payload
        .pointer("/content/mentions")
        .and_then(serde_json::Value::as_array)
    else {
        return false;
    };
    if mentions.is_empty() {
        return false;
    }
    let account = payload
        .get("account")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            payload
                .pointer("/reply_target/account")
                .and_then(serde_json::Value::as_str)
        })
        .map(str::trim)
        .filter(|acct| !acct.is_empty());
    let own_id = account.and_then(|acct| {
        acct.strip_prefix("qq:")
            .or_else(|| acct.strip_prefix("qq_official:"))
            .or_else(|| acct.strip_prefix("napcat:"))
            .or_else(|| acct.strip_prefix("discord:"))
            .map(str::trim)
            .filter(|id| !id.is_empty())
    });
    mentions
        .iter()
        .filter_map(serde_json::Value::as_str)
        .any(|id| {
            own_id.is_some_and(|own| id == own)
                || account.is_some_and(|acct| id == acct)
        })
}

/// Classify an inbox event from its stored `source`, serialized `kind` string,
/// and `payload` JSON value.
pub fn classify_inbox_event_parts(
    source: &str,
    kind: &str,
    payload: &serde_json::Value,
) -> InboxEventCategory {
    if source == WEB_INPUT_SOURCE {
        return InboxEventCategory::Direct {
            conversation_key: WEB_INPUT_SOURCE.to_owned(),
            label: "网页直聊".to_owned(),
        };
    }
    if kind != "message" {
        let label = match source {
            CHILD_DIALOGUE_SOURCE => "子任务消息",
            SUBJECT_WAKE_SOURCE => "系统提醒",
            SUBJECT_ATTENTION_SOURCE => "注意力提醒",
            _ => source,
        };
        return InboxEventCategory::Other {
            conversation_key: format!("other:{source}:{kind}"),
            label: label.to_owned(),
        };
    }
    if let Some(reply_target) = payload.get("reply_target").and_then(serde_json::Value::as_object) {
        let shape = reply_target.get("shape").and_then(serde_json::Value::as_str);
        let rt_kind = reply_target.get("kind").and_then(serde_json::Value::as_str);
        let rt_id = reply_target
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let rt_label = reply_target
            .get("label")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let is_direct = shape == Some("one_to_one")
            || (shape.is_none()
                && matches!(
                    rt_kind,
                    Some("private" | "c2c" | "dm" | "p2p" | "direct")
                ));
        if is_direct {
            let label = rt_label
                .map(str::to_owned)
                .or_else(|| rt_id.map(|id| format!("私聊 {id}")))
                .unwrap_or_else(|| source.to_owned());
            return InboxEventCategory::Direct {
                conversation_key: format!(
                    "direct:{source}:{}:{}",
                    rt_kind.unwrap_or("private"),
                    rt_id.unwrap_or("")
                ),
                label,
            };
        }

        let is_group = shape == Some("group")
            || (shape.is_none()
                && matches!(rt_kind, Some("group" | "channel" | "guild" | "thread")));
        if is_group {
            let label = rt_label
                .map(str::to_owned)
                .or_else(|| rt_id.map(|id| format!("群 {id}")))
                .unwrap_or_else(|| format!("{source} 群聊"));
            let conversation_key = format!(
                "group:{source}:{}:{}",
                rt_kind.unwrap_or("group"),
                rt_id.unwrap_or("")
            );
            return if payload_mentions_self(payload) {
                InboxEventCategory::GroupMentionSelf {
                    conversation_key,
                    label,
                }
            } else {
                InboxEventCategory::GroupOther {
                    conversation_key,
                    label,
                }
            };
        }
    }
    InboxEventCategory::Other {
        conversation_key: format!("other:{source}"),
        label: source.to_owned(),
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
