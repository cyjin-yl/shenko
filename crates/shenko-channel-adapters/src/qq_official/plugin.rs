//! The official QQ bot channel plugin.
//!
//! The plugin owns everything QQ-specific: the OpenAPI endpoints, the
//! OpenID namespaces, the reply audience kinds and the acceptance predicate
//! of a send. The core only ever sees the normalized envelope and the opaque
//! target.
//!
//! Ordinary reachability is open: any user who can reach the account may
//! talk. Administration is a separate, owner-set fact
//! (`config.admin_openids`); it is never derived from a group role, the app
//! ticket or familiarity.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use shenko_types::capabilities::ChannelCapabilities;
use shenko_types::channel::{
    AttachmentError, BoxFuture, ChannelAction, ChannelAttachment, ChannelDispatch, ChannelEnvelope,
    ChannelError, ChannelOperation, ChannelPlugin, ChannelReceipt, ChannelRegistry,
    ChannelRegistryError, ConfirmedOutboundLookup, OutboundLookupError, ReplyKind,
    ResolvedAttachment, ADMITTED_ATTACHMENT_LOCATOR, STORED_OBJECT_LOCATOR, SUBJECT_FILE_LOCATOR,
    is_stored_object_prefix, parse_stored_object_digest,
};
use shenko_types::ids::EntityId;
use shenko_types::object::Digest;
use shenko_types::output::PublicationTarget;

use crate::common::{
    BotMentionIdentity, ChannelHealth, HealthState, QuotedAuthor, ReplyContextCache,
    StagedMessageOptions, format_speaker_label, staged_message_with_options,
};
use crate::ingress::{SharedAdapterIngress, StoredAdapterEvent};

use super::api::{MediaScope, QqApiError, QqOfficialApi};
use super::config::QqOfficialConfig;
use super::events::{
    QQ_OFFICIAL_CHANNEL_ID, QQ_OFFICIAL_KIND_CHANNEL, QQ_OFFICIAL_KIND_GROUP,
    QQ_OFFICIAL_KIND_GROUP_ADMIN, QQ_OFFICIAL_KIND_PRIVATE, QQ_OFFICIAL_KIND_RETRACT,
    QQ_OFFICIAL_KIND_STRATEGY_ADMIN, QQ_OFFICIAL_KIND_USER_ADMIN, QQ_OFFICIAL_SOURCE,
};

use super::group_names::{GroupNameCache, group_name_from_label};
use super::outbound::{OutboundScope, build_outbound_with_options, caption_with_options};
use super::{operations, rich};

/// The platform action of a single-chat send.
pub const ACTION_SEND_PRIVATE: &str = "send_private_message";
/// The platform action of a group send.
pub const ACTION_SEND_GROUP: &str = "send_group_message";
/// The platform action of a channel send.
pub const ACTION_SEND_CHANNEL: &str = "send_channel_message";
/// How long the platform still accepts a retract for a message it sent.
///
/// The official docs state it plainly: a bot can retract its own message,
/// but not one that was sent more than two minutes ago.
pub const RETRACT_WINDOW: chrono::Duration = chrono::Duration::minutes(2);

/// The platform action of a retract.
pub const ACTION_RETRACT: &str = "retract_message";
/// The platform action of a typing indicator.
pub const ACTION_TYPING: &str = "send_typing";

/// The contract digest of one official QQ send.
///
/// It states the real boundary: the platform answers, a human does not read,
/// and a lost answer is reconciled instead of repeated.
pub const QQ_OFFICIAL_SEND_CONTRACT: &[u8] =
    b"shenko.qq-official/openapi-v2-send/3;ingress-audience;http-200-id-timestamp;explicit-client-refusal;no-blind-replay;provider-accepted-not-read";

/// The contract digest of one official QQ retract.
pub const QQ_OFFICIAL_RETRACT_CONTRACT: &[u8] =
    b"shenko.qq-official/openapi-v2-retract/2;http-delete-success;no-blind-replay;retract-window-is-platform-owned";

/// The contract digest of one official QQ typing indicator.
pub const QQ_OFFICIAL_TYPING_CONTRACT: &[u8] =
    b"shenko.qq-official/openapi-v2-typing/1;channel-only";

/// The reply audience kinds this plugin serves.
pub const QQ_OFFICIAL_REPLY_KINDS: &[ReplyKind] = &[
    ReplyKind {
        tag: QQ_OFFICIAL_KIND_GROUP,
        id_hint: "群开放ID",
        audience: "QQ 群",
    },
    ReplyKind {
        tag: QQ_OFFICIAL_KIND_PRIVATE,
        id_hint: "用户开放ID",
        audience: "QQ 单聊",
    },
    ReplyKind {
        tag: QQ_OFFICIAL_KIND_CHANNEL,
        id_hint: "频道ID",
        audience: "QQ 频道",
    },
    ReplyKind {
        tag: QQ_OFFICIAL_KIND_RETRACT,
        id_hint: "会话ID",
        audience: "撤回本账号在该会话的最后一条消息",
    },
];

/// The management audience kinds of this plugin.
///
/// They are never replyable: they do not appear in [`QQ_OFFICIAL_REPLY_KINDS`]
/// and the send tool never offers them. 会话发送按参数解析为真实受众，
/// 只有非会话操作保留这里的管理类型。
pub const QQ_OFFICIAL_ADMIN_KINDS: &[&str] = &[
    QQ_OFFICIAL_KIND_GROUP_ADMIN,
    QQ_OFFICIAL_KIND_USER_ADMIN,
    QQ_OFFICIAL_KIND_STRATEGY_ADMIN,
    operations::AUDIENCE,
];

/// The contract digest of one official QQ management call.
///
/// It states the real boundary: the platform decides what the bot may do in
/// a group and answers its own permission errors, a 2xx answer without a
/// business error is the platform's acceptance, a lost answer is reconciled
/// instead of repeated, and a 5xx answer stays unknown.
pub const QQ_OFFICIAL_ADMIN_CONTRACT: &[u8] =
    b"shenko.qq-official/openapi-v2-management/1;platform-decides-permission;2xx-without-business-error;no-blind-replay;5xx-stays-unknown";

/// The channel management operations of the official QQ plugin.
///
/// Every operation is a real, named endpoint of the official platform's
/// management family. The parameter schemas state what the platform itself
/// requires: member muting is capped at 30 days and 20 members per call,
/// batch removal at 20 members, blacklist operations at 20 members, strategy
/// whitelist at 10000 numbers. The platform's own permission errors (a
/// closed owner switch, a missing interface permission) are reported
/// verbatim; the table never promises a permission the platform decides.
pub fn admin_operations() -> &'static [ChannelOperation] {
    static OPERATIONS: std::sync::LazyLock<Vec<ChannelOperation>> =
        std::sync::LazyLock::new(|| {
            let openid = json!({"type": "string", "minLength": 1, "maxLength": 128});
            let group_openid = json!({
                "type": "string", "minLength": 1, "maxLength": 128,
                "description": "群OpenID",
            });
            let cursor = json!({"type": "string", "description": "平台返回的分页游标"});
            let op = |values: &[&'static str]| json!({"type": "string", "enum": values});
            let mut operations = vec![
                ChannelOperation {
                    name: "user_info",
                    audience: QQ_OFFICIAL_KIND_USER_ADMIN,
                    id_param: "user_openid",
                    description: "获取用户基础信息（昵称、头像等）。",
                    params: json!({
                        "type": "object",
                        "properties": {"user_openid": openid},
                        "required": ["user_openid"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "group_info",
                    audience: QQ_OFFICIAL_KIND_GROUP_ADMIN,
                    id_param: "group_openid",
                    description: "获取群基础信息（群名、群主、人数等）。",
                    params: json!({
                        "type": "object",
                        "properties": {"group_openid": group_openid},
                        "required": ["group_openid"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "bot_state",
                    audience: QQ_OFFICIAL_KIND_GROUP_ADMIN,
                    id_param: "group_openid",
                    description: "获取本机器人在群内的状态，包括管理员权限（移除成员、撤回他人消息、@全体成员）。",
                    params: json!({
                        "type": "object",
                        "properties": {"group_openid": group_openid},
                        "required": ["group_openid"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "member_list",
                    audience: QQ_OFFICIAL_KIND_GROUP_ADMIN,
                    id_param: "group_openid",
                    description: "获取群成员列表，支持游标分页（官方接口单页上限 30，通常仅传 cursor 翻页即可）。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "group_openid": group_openid,
                            "cursor": cursor,
                            "limit": {"type": "integer", "minimum": 1, "maximum": 30},
                        },
                        "required": ["group_openid"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "member_info",
                    audience: QQ_OFFICIAL_KIND_GROUP_ADMIN,
                    id_param: "group_openid",
                    description: "获取指定群成员的详细信息。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "group_openid": group_openid,
                            "member_openid": openid,
                        },
                        "required": ["group_openid", "member_openid"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "blacklist_list",
                    audience: QQ_OFFICIAL_KIND_GROUP_ADMIN,
                    id_param: "group_openid",
                    description: "获取群黑名单列表（平台侧白名单接口，无权限时返回 11253）。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "group_openid": group_openid,
                            "cursor": cursor,
                            "limit": {"type": "integer", "minimum": 1, "maximum": 100},
                        },
                        "required": ["group_openid"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "join_requests",
                    audience: QQ_OFFICIAL_KIND_GROUP_ADMIN,
                    id_param: "group_openid",
                    description: "获取申请入群列表。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "group_openid": group_openid,
                            "cursor": cursor,
                            "limit": {"type": "integer", "minimum": 1, "maximum": 100},
                        },
                        "required": ["group_openid"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "restrict_chat_status",
                    audience: QQ_OFFICIAL_KIND_GROUP_ADMIN,
                    id_param: "group_openid",
                    description: "查询群禁言状态。",
                    params: json!({
                        "type": "object",
                        "properties": {"group_openid": group_openid},
                        "required": ["group_openid"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "announce_list",
                    audience: QQ_OFFICIAL_KIND_GROUP_ADMIN,
                    id_param: "group_openid",
                    description: "查询群公告列表。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "group_openid": group_openid,
                            "cursor": cursor,
                            "limit": {"type": "integer", "minimum": 1, "maximum": 50},
                        },
                        "required": ["group_openid"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "batch_remove_members",
                    audience: QQ_OFFICIAL_KIND_GROUP_ADMIN,
                    id_param: "group_openid",
                    description: "批量移除群成员，单次最多 20 个；需机器人具备移除成员权限。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "group_openid": group_openid,
                            "member_openids": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 20},
                        },
                        "required": ["group_openid", "member_openids"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "blacklist_operate",
                    audience: QQ_OFFICIAL_KIND_GROUP_ADMIN,
                    id_param: "group_openid",
                    description: "加入或移出群黑名单，单次最多 20 个；仅当目标用户不在群中时可加入。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "group_openid": group_openid,
                            "op": op(&["add", "del"]),
                            "member_openids": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 20},
                        },
                        "required": ["group_openid", "op", "member_openids"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "set_member_mute",
                    audience: QQ_OFFICIAL_KIND_GROUP_ADMIN,
                    id_param: "group_openid",
                    description: "设置群成员禁言，单次最多 20 人，最长 30 天；需机器人具备群管理员身份。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "group_openid": group_openid,
                            "members": {
                                "type": "array",
                                "minItems": 1,
                                "maxItems": 20,
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "op": op(&["add", "update", "del"]),
                                        "member_openid": {"type": "string", "minLength": 1, "maxLength": 128},
                                        "mute_expire_at": {"type": "string", "description": "禁言到期时间（RFC3339）；op=del 时可传空串立即解除"},
                                    },
                                    "required": ["op", "member_openid"],
                                    "additionalProperties": false,
                                },
                            },
                        },
                        "required": ["group_openid", "members"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "approval_join_request",
                    audience: QQ_OFFICIAL_KIND_GROUP_ADMIN,
                    id_param: "group_openid",
                    description: "审批入群申请：approve 通过，decline 拒绝。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "group_openid": group_openid,
                            "member_openid": {"type": "string", "minLength": 1, "maxLength": 128},
                            "op": op(&["approve", "decline"]),
                            "join_request_id": {"type": "string"},
                            "reject_reason": {"type": "string"},
                            "add_to_member_blacklist": {"type": "boolean"},
                        },
                        "required": ["group_openid", "member_openid", "op"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "strategy_list",
                    audience: QQ_OFFICIAL_KIND_STRATEGY_ADMIN,
                    id_param: "",
                    description: "查询入群自动审批策略列表（机器人级列表，与目标群无关）。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "cursor": cursor,
                            "limit": {"type": "integer", "minimum": 1, "maximum": 50},
                        },
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "create_approval_strategy",
                    audience: QQ_OFFICIAL_KIND_STRATEGY_ADMIN,
                    id_param: "",
                    description: "创建入群自动审批策略：group_openids 与 group_ids 二选一；一个机器人最多 20 个策略。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "group_openids": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 100},
                            "group_ids": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 100},
                            "is_enable": op(&["on", "off"]),
                            "expire_at": {"type": "string", "description": "过期时间（RFC3339）；不传默认一年过期"},
                            "remark": {"type": "string", "maxLength": 255},
                        },
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "update_approval_strategy",
                    audience: QQ_OFFICIAL_KIND_STRATEGY_ADMIN,
                    id_param: "strategy_id",
                    description: "修改入群自动审批策略的启用状态、过期时间或关联群。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "strategy_id": {"type": "string", "minLength": 1, "maxLength": 128},
                            "is_enable": op(&["on", "off"]),
                            "expire_at": {"type": "string"},
                            "remark": {"type": "string", "maxLength": 255},
                            "group_action": {
                                "type": "object",
                                "properties": {
                                    "op": op(&["add", "del"]),
                                    "group_openids": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 100},
                                    "group_ids": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 100},
                                },
                                "required": ["op"],
                                "additionalProperties": false,
                            },
                        },
                        "required": ["strategy_id"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "execute_approval_strategy",
                    audience: QQ_OFFICIAL_KIND_STRATEGY_ADMIN,
                    id_param: "strategy_id",
                    description: "执行入群自动审批策略：对关联群全量扫描，异步执行约 10 分钟完成。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "strategy_id": {"type": "string", "minLength": 1, "maxLength": 128},
                        },
                        "required": ["strategy_id"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "strategy_whitelist",
                    audience: QQ_OFFICIAL_KIND_STRATEGY_ADMIN,
                    id_param: "strategy_id",
                    description: "修改策略白名单号码：add 新增，del 删除；单次最多 10000 个。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "strategy_id": {"type": "string", "minLength": 1, "maxLength": 128},
                            "op": op(&["add", "del"]),
                            "whitelist_users": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 10000},
                        },
                        "required": ["strategy_id", "op", "whitelist_users"],
                        "additionalProperties": false,
                    }),
                },
                ChannelOperation {
                    name: "delete_approval_strategy",
                    audience: QQ_OFFICIAL_KIND_STRATEGY_ADMIN,
                    id_param: "strategy_id",
                    description: "删除入群自动审批策略。",
                    params: json!({
                        "type": "object",
                        "properties": {
                            "strategy_id": {"type": "string", "minLength": 1, "maxLength": 128},
                        },
                        "required": ["strategy_id"],
                        "additionalProperties": false,
                    }),
                },
            ];
            operations.extend(rich::operations());
            operations.extend(operations::ENDPOINTS.iter().map(|e| e.operation.clone()));
            operations
        },
    );
    &OPERATIONS
}

/// One mapping for target resolution, sealed parameters and the actual wire.
struct SendRoute {
    kind: &'static str,
    action: &'static str,
    parameter: &'static str,
    scope: OutboundScope,
}

const SEND_ROUTES: &[SendRoute] = &[
    SendRoute {
        kind: QQ_OFFICIAL_KIND_GROUP,
        action: ACTION_SEND_GROUP,
        parameter: "group_openid",
        scope: OutboundScope::Group,
    },
    SendRoute {
        kind: QQ_OFFICIAL_KIND_PRIVATE,
        action: ACTION_SEND_PRIVATE,
        parameter: "user_openid",
        scope: OutboundScope::Private,
    },
    SendRoute {
        kind: QQ_OFFICIAL_KIND_CHANNEL,
        action: ACTION_SEND_CHANNEL,
        parameter: "channel_id",
        scope: OutboundScope::Channel,
    },
];

const PRIVATE_MENTION_ALL_ERROR: &str =
    "私聊没有全体成员，不能使用 mention_all；仅群聊或频道支持 @全体成员。";

fn reject_pseudo_target_id(id: &str) -> Option<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Some(
            "目标 id 不能为空；请填写真实的 QQ 群 OpenID、用户 OpenID 或频道 ID。".into(),
        );
    }
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "web" | "webui" | "web-ui" | "web_ui" | "owner" | "local" | "ui"
    ) {
        return Some(format!(
            "`id=\"{trimmed}\"` 不是 QQ 用户的 OpenID；网页直聊回复不需要调用 `send_qq_official`，直接输出正常正文即可。"
        ));
    }
    None
}

impl SendRoute {
    fn for_operation(name: &str, p: &Value) -> Option<&'static Self> {
        let scope = match rich::scope(name, p)? {
            "group" => OutboundScope::Group,
            "private" => OutboundScope::Private,
            _ => OutboundScope::Channel,
        };
        SEND_ROUTES.iter().find(|r| r.scope == scope)
    }

    fn validate(&self, ledger: &SharedAdapterIngress, id: &str) -> Result<(), ChannelError> {
        let reject = |detail| ChannelError::Rejected {
            channel: QQ_OFFICIAL_CHANNEL_ID.into(),
            detail,
        };
        if let Some(detail) = reject_pseudo_target_id(id) {
            return Err(reject(detail));
        }
        if matches!(id, "" | "." | "..") || id.chars().any(char::is_whitespace)
            || id.contains(['/', '?', '#', '%', '\\'])
        {
            return Err(reject("invalid QQ audience id".into()));
        }
        let requires_room = self.scope != OutboundScope::Private;
        let conflict = ledger.conflicting_reply_kind(id, self.kind, requires_room).map_err(|detail| {
            ChannelError::ValidationUnavailable {
                channel: QQ_OFFICIAL_CHANNEL_ID.into(),
                detail,
            }
        })?;
        if let Some(observed) = conflict {
            return Err(reject(format!(
                "QQ inbound audience {observed} conflicts with {}", self.kind
            )));
        }
        Ok(())
    }
}

/// The official QQ bot channel plugin.
pub struct QqOfficialChannel {
    config: Arc<QqOfficialConfig>,
    api: QqOfficialApi,
    health: HealthState,
    replies: ReplyContextCache,
    ledger: SharedAdapterIngress,
    /// The bot's own last message per conversation: what an edit or a
    /// retract addresses. The platform edits and retracts by message id, and
    /// the bot may only touch its own message.
    own: Arc<parking_lot::Mutex<std::collections::HashMap<String, OwnMessage>>>,
    /// Bounded TTL cache resolving opaque group OpenIDs to human-readable
    /// group names for staged message headers.
    group_names: GroupNameCache,
    /// Optional read-only lookup of locally confirmed outbound messages, used
    /// by `retract_message` when called with `operation_id` / `intent_id` /
    /// `message_hash`.
    outbound_lookup: Option<Arc<dyn ConfirmedOutboundLookup>>,
}

fn rejected(detail: String) -> ChannelError {
    ChannelError::Rejected { channel: QQ_OFFICIAL_CHANNEL_ID.into(), detail }
}

/// The bot's own last message in one conversation.
#[derive(Clone, Debug)]
pub(crate) struct OwnMessage {
    message_id: String,
    /// "group" or "private": which audience the message belongs to.
    scope: String,
    /// The group openid or the user openid the message was sent to.
    audience: String,
    /// When the bot sent it. The platform's own windows decide how long an
    /// edit or a retract can still succeed.
    at: chrono::DateTime<chrono::Utc>,
}

impl QqOfficialChannel {
    /// Bind the plugin to one bot account.
    pub fn new(
        config: Arc<QqOfficialConfig>,
        api: QqOfficialApi,
        health: HealthState,
        replies: ReplyContextCache,
        ledger: SharedAdapterIngress,
    ) -> Self {
        Self {
            config,
            api,
            health,
            replies,
            ledger,
            own: Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
            group_names: GroupNameCache::new(),
            outbound_lookup: None,
        }
    }

    /// Share a group-name cache with the gateway ingress session.
    pub fn with_group_names(mut self, group_names: GroupNameCache) -> Self {
        self.group_names = group_names;
        self
    }

    /// Attach a read-only confirmed-outbound lookup so `retract_message` can
    /// resolve `operation_id`, `intent_id`, or `message_hash` from durable
    /// local receipts without calling QQ on unresolved references.
    pub fn with_outbound_lookup(mut self, lookup: Arc<dyn ConfirmedOutboundLookup>) -> Self {
        self.outbound_lookup = Some(lookup);
        self
    }

    /// The bounded TTL cache of resolved group names.
    pub fn group_names(&self) -> &GroupNameCache {
        &self.group_names
    }

    /// The message of this conversation the subject named by its short id.
    fn named_message(&self, conversation: &str, short: &str) -> Result<StoredAdapterEvent, ChannelError> {
        let found = self.ledger.message_by_short_id(short.trim()).map_err(|detail| {
            ChannelError::ValidationUnavailable { channel: QQ_OFFICIAL_CHANNEL_ID.into(), detail }
        })?;
        match found {
            Some((home, event)) if home == conversation => Ok(event),
            // The subject may have mixed up two conversations: say where the
            // message it named really is.
            Some((home, _)) => Err(rejected(format!(
                "message_id={short} 的消息在另一个会话 id={home}，不在 id={conversation}，消息未发送"))),
            None => Err(rejected(format!("没有 message_id={short} 的消息，消息未发送"))),
        }
    }

    /// What the platform wants for quoting one message: its own `msg_idx` in
    /// a group or single chat, the message id in a guild channel.
    fn quote_id(&self, route: &SendRoute, conversation: &str, short: &str) -> Result<String, ChannelError> {
        let named = self.named_message(conversation, short)?;
        if route.scope == OutboundScope::Channel {
            return Ok(named.envelope.message_id);
        }
        super::events::scene_ext(&named.raw["d"]["message_scene"], "msg_idx")
            .ok_or_else(|| rejected(format!("平台没有给 message_id={short} 的引用编号，消息未发送")))
    }

    /// The image the subject named. Its bytes stay where they are: a public
    /// address is fetched by the platform, the rest is loaded by the runtime.
    fn outbound_image(&self, route: &SendRoute, conversation: &str, image: &str) -> Result<ChannelAttachment, ChannelError> {
        if route.scope == OutboundScope::Channel {
            return Err(rejected("频道会话不能发送图片，消息未发送".into()));
        }
        self.media_source(conversation, image)
    }

    fn media_source(&self, conversation: &str, image: &str) -> Result<ChannelAttachment, ChannelError> {
        let mut attachment = ChannelAttachment {
            attachment_id: "image".into(), kind: "image".into(), name: None, mime: None, bytes: None, hash: None,
            locator: shenko_types::channel::AttachmentLocator {
                kind: "url".into(), host: None, path: None, url: None, params: None,
            },
            object: None, expires_at: None,
            perceived: Vec::new(),
        };
        let image = image.trim();
        if image.starts_with("https://") && !image.contains(char::is_whitespace) {
            super::api::validate_media_url(image).map_err(rejected)?;
            attachment.locator.url = Some(image.into());
        } else if image.starts_with("/home/") {
            attachment.locator.kind = SUBJECT_FILE_LOCATOR.into();
            attachment.locator.path = Some(image.into());
        } else if let Some(digest) = parse_stored_object_digest(image) {
            attachment.locator.kind = STORED_OBJECT_LOCATOR.into();
            attachment.locator.params = Some(json!({"digest": digest.0}));
        } else if is_stored_object_prefix(image) {
            return Err(rejected(
                "对象编号无效：需要 blake3:<64位十六进制> 或 /objects/<64位十六进制>，消息未发送".into(),
            ));
        } else {
            let named = self.named_message(conversation, image)?;
            let original = named.envelope.attachments.iter().find(|item| item.kind == "image")
                .ok_or_else(|| rejected(format!("message_id={image} 的消息里没有图片，消息未发送")))?;
            attachment.name = original.name.clone();
            attachment.locator.kind = ADMITTED_ATTACHMENT_LOCATOR.into();
            attachment.locator.params = Some(json!({"event_id": named.event_id, "attachment_id": original.attachment_id}));
        }
        Ok(attachment)
    }

    /// Remember the message this bot just sent, so a later retract
    /// has something real to address.
    fn remember_own(
        own: &Arc<parking_lot::Mutex<std::collections::HashMap<String, OwnMessage>>>,
        window: chrono::Duration,
        conversation: &str,
        message_id: &str,
        scope: &str,
        audience: &str,
    ) {
        Self::remember_own_at(
            own,
            window,
            conversation,
            message_id,
            scope,
            audience,
            chrono::Utc::now(),
        );
    }

    /// Remember a message with the moment it was sent.
    ///
    /// The platform's own rules are about AGE ("a message sent more than two
    /// minutes ago can no longer be retracted"), so the age has to be part of
    /// what the plugin remembers — and testable without waiting.
    fn remember_own_at(
        own: &Arc<parking_lot::Mutex<std::collections::HashMap<String, OwnMessage>>>,
        window: chrono::Duration,
        conversation: &str,
        message_id: &str,
        scope: &str,
        audience: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        if conversation.is_empty() || message_id.is_empty() {
            return;
        }
        let mut guard = own.lock();
        guard.insert(
            conversation.to_string(),
            OwnMessage {
                message_id: message_id.to_string(),
                scope: scope.to_string(),
                audience: audience.to_string(),
                at: now,
            },
        );
        // The cache stays as small as the platform's own answer window: an
        // retract that targets a message from hours ago is not something this
        // bot can still change, so keeping it would promise something the
        // platform will refuse.
        guard.retain(|_, message| now - message.at <= window);
        while guard.len() > 64 {
            let oldest = guard
                .iter()
                .min_by_key(|(_, own)| own.at)
                .map(|(key, _)| key.clone());
            match oldest {
                Some(key) => {
                    guard.remove(&key);
                }
                None => break,
            }
        }
    }

    /// The cache of the bot's own messages, for this crate's tests.
    pub(crate) fn own_cache(
        &self,
    ) -> &Arc<parking_lot::Mutex<std::collections::HashMap<String, OwnMessage>>> {
        &self.own
    }

    /// The bot's own last message in one conversation, if it is still within
    /// the platform's window.
    fn own_message(&self, conversation: &str) -> Option<OwnMessage> {
        let guard = self.own.lock();
        guard.get(conversation).cloned()
    }

    /// The configuration this plugin serves.
    pub fn config(&self) -> &QqOfficialConfig {
        &self.config
    }

    /// The API client this plugin dispatches through.
    pub fn api(&self) -> &QqOfficialApi {
        &self.api
    }

    /// The current health of this connector.
    pub async fn health(&self) -> ChannelHealth {
        self.health.snapshot().await
    }

    /// The remembered reply contexts of this connector.
    pub fn replies(&self) -> &ReplyContextCache {
        &self.replies
    }

    /// The reply window this connector honours.
    pub fn reply_window(&self) -> Duration {
        Duration::from_secs(self.config.reply_window_seconds)
    }

    /// Resolve `retract_message` parameters into explicit `(scope, target_id,
    /// message_id)` plus the confirmed outbound `operation_id` when resolved
    /// via local receipt lookup. Explicit `scope` + `target_id` + `message_id`
    /// is passed through as-is; `operation_id` / `intent_id` / `message_hash`
    /// is resolved from locally confirmed outbound receipts without contacting QQ.
    fn resolve_retract_params(
        &self,
        params: &Value,
    ) -> Result<ResolvedRetract, RetractResolveError> {
        if let Some(message_id) = params.get("message_id").and_then(Value::as_str) {
            let scope = params
                .get("scope")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "group" | "private" | "channel"))
                .ok_or_else(|| {
                    RetractResolveError::Rejected(
                        "显式撤回缺少有效的 scope（group / private / channel）".into(),
                    )
                })?;
            let target_id = params
                .get("target_id")
                .and_then(Value::as_str)
                .filter(|id| valid_retract_target_id(id))
                .ok_or_else(|| RetractResolveError::Rejected("显式撤回的 target_id 无效".into()))?;
            let trimmed_mid = message_id.trim();
            if matches!(trimmed_mid, "" | "." | "..") {
                return Err(RetractResolveError::Rejected("无效消息 ID".into()));
            }
            return Ok(ResolvedRetract {
                scope: scope.to_owned(),
                target_id: target_id.to_owned(),
                message_id: trimmed_mid.to_owned(),
                source_operation_id: None,
            });
        }

        let op_ref = params
            .get("operation_id")
            .and_then(Value::as_str)
            .or_else(|| params.get("intent_id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let hash_ref = params
            .get("message_hash")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if op_ref.is_none() && hash_ref.is_none() {
            return Err(RetractResolveError::Rejected(
                "撤回消息需要提供 operation_id / intent_id / message_hash，或显式提供 scope + target_id + message_id。".into(),
            ));
        }
        let lookup = self.outbound_lookup.as_ref().ok_or_else(|| {
            RetractResolveError::Rejected(
                "当前运行环境未挂载已确认出站回执查询能力，无法按 operation_id 或 message_hash 自动解析；请改传完整的 scope + target_id + message_id。".into(),
            )
        })?;
        let target_kind_filter = match params.get("scope").and_then(Value::as_str) {
            Some("group") => Some(QQ_OFFICIAL_KIND_GROUP),
            Some("private") => Some(QQ_OFFICIAL_KIND_PRIVATE),
            Some("channel") => Some(QQ_OFFICIAL_KIND_CHANNEL),
            Some(other) => {
                return Err(RetractResolveError::Rejected(format!(
                    "不支持的撤回 scope：{other}"
                )));
            }
            None => None,
        };
        let target_id_filter = params
            .get("target_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let found = lookup
            .resolve_confirmed_outbound(
                QQ_OFFICIAL_CHANNEL_ID,
                &self.config.account_scope(),
                op_ref,
                hash_ref,
                target_kind_filter,
                target_id_filter,
            )
            .map_err(|err| match err {
                OutboundLookupError::Unavailable(detail) => {
                    RetractResolveError::Unavailable(format!("{detail}，未向 QQ 发起撤回请求。"))
                }
                OutboundLookupError::NotFound(detail) | OutboundLookupError::Ambiguous(detail) => {
                    RetractResolveError::Rejected(format!("{detail}，未向 QQ 发起撤回请求。"))
                }
            })?;
        let scope = match found.target_kind.as_str() {
            QQ_OFFICIAL_KIND_GROUP => "group",
            QQ_OFFICIAL_KIND_PRIVATE => "private",
            QQ_OFFICIAL_KIND_CHANNEL => "channel",
            other => {
                return Err(RetractResolveError::Rejected(format!(
                    "已确认发送记录 {} 的受众类型 {other} 不支持撤回，未向 QQ 发起撤回请求。",
                    found.operation_id
                )));
            }
        };
        if !valid_retract_target_id(&found.target_id)
            || matches!(found.provider_message_id.as_str(), "" | "." | "..")
        {
            return Err(RetractResolveError::Rejected(format!(
                "已确认发送记录 {} 缺少可用的目标或平台消息 ID，未向 QQ 发起撤回请求。",
                found.operation_id
            )));
        }
        Ok(ResolvedRetract {
            scope: scope.to_owned(),
            target_id: found.target_id,
            message_id: found.provider_message_id,
            source_operation_id: Some(found.operation_id),
        })
    }

    /// Reconstruct a dispatch-ready `retract_message` payload from the sealed
    /// target identity bound at admission.
    ///
    /// Lookup-based retracts (`operation_id` / `intent_id` / `message_hash`)
    /// MUST carry a sealed `(operation_id, provider_message_id)` inside
    /// `target.conversation` and NEVER re-query by fuzzy hash or prefix at
    /// dispatch time (eliminating TOCTOU races). When `outbound_lookup` is
    /// mounted, the sealed `operation_id` is verified by exact ID, preserving
    /// transient storage/CAS failures as `ChannelError::ValidationUnavailable`.
    fn materialize_sealed_retract(
        &self,
        target: &PublicationTarget,
        params: &Value,
    ) -> Result<Value, ChannelError> {
        let rejected = |detail: &str| ChannelError::Rejected {
            channel: QQ_OFFICIAL_CHANNEL_ID.into(),
            detail: detail.to_string(),
        };
        let hidetip = params.get("hidetip").and_then(Value::as_bool);
        if params.get("message_id").is_some() {
            let resolved = self.resolve_retract_params(params).map_err(|err| match err {
                RetractResolveError::Rejected(msg) => rejected(&msg),
                RetractResolveError::Unavailable(msg) => ChannelError::ValidationUnavailable {
                    channel: QQ_OFFICIAL_CHANNEL_ID.into(),
                    detail: msg,
                },
            })?;
            let expected_kind = retract_kind_for_scope(&resolved.scope)
                .ok_or_else(|| rejected("不支持的撤回 scope"))?;
            if target.kind != expected_kind {
                return Err(ChannelError::UnsupportedTarget {
                    channel: QQ_OFFICIAL_CHANNEL_ID.into(),
                    kind: target.kind.clone(),
                });
            }
            let expected_conv = format!("op/{ACTION_RETRACT}/{}", resolved.target_id);
            if target.id != resolved.target_id
                || target.conversation.as_deref() != Some(expected_conv.as_str())
            {
                return Err(rejected("操作目标与参数不符"));
            }
            let mut materialized = json!({
                "scope": resolved.scope,
                "target_id": resolved.target_id,
                "message_id": resolved.message_id,
            });
            if let Some(hidetip) = hidetip {
                materialized["hidetip"] = json!(hidetip);
            }
            return Ok(materialized);
        }

        let scope = match target.kind.as_str() {
            QQ_OFFICIAL_KIND_GROUP => "group",
            QQ_OFFICIAL_KIND_PRIVATE => "private",
            QQ_OFFICIAL_KIND_CHANNEL => "channel",
            _ => {
                return Err(ChannelError::UnsupportedTarget {
                    channel: QQ_OFFICIAL_CHANNEL_ID.into(),
                    kind: target.kind.clone(),
                });
            }
        };
        let Some((sealed_target_id, sealed_op_id, sealed_mid)) =
            target.conversation.as_deref().and_then(parse_sealed_retract_conversation)
        else {
            return Err(rejected(
                "撤回目标缺少准入阶段封存的消息身份，拒绝重新模糊查询并停止撤回。",
            ));
        };
        if !valid_retract_target_id(&target.id)
            || sealed_target_id != target.id
            || matches!(sealed_mid.as_str(), "" | "." | "..")
        {
            return Err(rejected("操作目标与准入封存的撤回身份不符"));
        }
        if let Some(param_scope) = params.get("scope").and_then(Value::as_str)
            && param_scope != scope
        {
            return Err(rejected("撤回参数的 scope 与准入封存目标不一致"));
        }
        if let Some(param_tid) = params
            .get("target_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && param_tid != target.id
        {
            return Err(rejected("撤回参数的 target_id 与准入封存目标不一致"));
        }
        if let Some(op_ref) = params
            .get("operation_id")
            .and_then(Value::as_str)
            .or_else(|| params.get("intent_id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let sealed_op_str = sealed_op_id.to_string().to_ascii_lowercase();
            if !sealed_op_str.starts_with(&op_ref.to_ascii_lowercase()) {
                return Err(rejected("撤回参数的 operation_id 与准入封存身份不一致"));
            }
        }
        if let Some(lookup) = self.outbound_lookup.as_ref() {
            let exact_op = sealed_op_id.to_string();
            let found = lookup
                .resolve_confirmed_outbound(
                    QQ_OFFICIAL_CHANNEL_ID,
                    &self.config.account_scope(),
                    Some(&exact_op),
                    None,
                    Some(target.kind.as_str()),
                    Some(target.id.as_str()),
                )
                .map_err(|err| match err {
                    OutboundLookupError::Unavailable(detail) => {
                        ChannelError::ValidationUnavailable {
                            channel: QQ_OFFICIAL_CHANNEL_ID.into(),
                            detail: format!(
                                "{detail}，暂无法复核已封存撤回目标，未向 QQ 发起撤回请求。"
                            ),
                        }
                    }
                    OutboundLookupError::NotFound(detail)
                    | OutboundLookupError::Ambiguous(detail) => rejected(&format!(
                        "{detail}，已封存撤回目标无法复核，未向 QQ 发起撤回请求。"
                    )),
                })?;
            if found.operation_id != sealed_op_id
                || found.provider_message_id != sealed_mid
                || found.target_kind != target.kind
                || found.target_id != target.id
            {
                return Err(rejected(
                    "已封存的撤回目标身份与本机发送记录不一致，已停止撤回。",
                ));
            }
        }
        let mut materialized = json!({
            "scope": scope,
            "target_id": target.id,
            "message_id": sealed_mid,
        });
        if let Some(hidetip) = hidetip {
            materialized["hidetip"] = json!(hidetip);
        }
        Ok(materialized)
    }

    /// Describe one sealed management operation.
    ///
    /// The intent's content is the canonical operation document; the
    /// resolved audience and operation must match the sealed target.
    /// The platform's own exclusivity rule (a strategy addresses
    /// groups by OpenID or by group number, never both and never neither)
    /// is checked here, so a wrong call is refused before the platform sees
    /// it and the subject gets the reason on the next turn.
    fn describe_admin(
        &self,
        target: &PublicationTarget,
        content: &str,
    ) -> Result<ChannelDispatch, ChannelError> {
        let rejected = |detail: &str| ChannelError::Rejected {
            channel: QQ_OFFICIAL_CHANNEL_ID.into(),
            detail: detail.to_string(),
        };
        let envelope: Value = serde_json::from_str(content)
            .map_err(|error| rejected(&format!("management operation content is not a JSON document: {error}")))?;
        let operation = envelope["operation"]
            .as_str()
            .ok_or_else(|| rejected("management operation content carries no operation"))?;
        let declared = admin_operations()
            .iter()
            .find(|op| op.name == operation)
            .ok_or_else(|| rejected(&format!("unknown management operation {operation}")))?;
        let params = &envelope["params"];
        if !params.is_object() {
            return Err(rejected("management operation carries no params object"));
        }
        declared.validate_params(params).map_err(|e| rejected(&e))?;
        let resolved_params_owned;
        let effective_params: &Value = if operation == ACTION_RETRACT {
            resolved_params_owned = self.materialize_sealed_retract(target, params)?;
            &resolved_params_owned
        } else {
            let resolved = self
                .resolve_operation_checked(declared, params)
                .map_err(|e| rejected(&e))?;
            if resolved.kind != target.kind {
                return Err(ChannelError::UnsupportedTarget {
                    channel: QQ_OFFICIAL_CHANNEL_ID.into(),
                    kind: target.kind.clone(),
                });
            }
            if resolved.id != target.id || resolved.conversation != target.conversation {
                return Err(rejected("操作目标与参数不符"));
            }
            params
        };
        let mut attachments = vec![];
        let mut action = ChannelAction::Admin;
        let mut contract = QQ_OFFICIAL_ADMIN_CONTRACT;
        let mut predicate = "qq_official_management_2xx_without_business_error";
        if let Some(route) = SendRoute::for_operation(operation, effective_params) {
            route.validate(&self.ledger, &target.id)?;
            if operation == ACTION_RETRACT {
                action = ChannelAction::Retract;
                contract = QQ_OFFICIAL_RETRACT_CONTRACT;
                predicate = "qq_official_delete_success";
                if matches!(effective_params["message_id"].as_str(), Some("." | "..")) {
                    return Err(rejected("无效消息 ID"));
                }
            } else {
                action = ChannelAction::Send;
                contract = QQ_OFFICIAL_SEND_CONTRACT;
                predicate = "qq_official_message_id_timestamp";
                if operation == "send_media" {
                    let mut attachment = self.outbound_image(
                        route,
                        &target.id,
                        effective_params["source"]
                            .as_str()
                            .ok_or_else(|| rejected("缺少媒体来源"))?,
                    )?;
                    let kind = effective_params["media_type"]
                        .as_str()
                        .ok_or_else(|| rejected("缺少媒体类型"))?;
                    attachment.kind = kind.into();
                    attachment.attachment_id = kind.into();
                    attachment.name = effective_params["file_name"].as_str().map(str::to_owned);
                    attachments.push(attachment);
                }
            }
        } else if operation == "media_image_upload" {
            attachments.push(
                self.media_source(
                    &target.id,
                    effective_params["source"]
                        .as_str()
                        .ok_or_else(|| rejected("缺少素材来源"))?,
                )?,
            );
        } else if let Some(endpoint) = operations::endpoint(operation) {
            endpoint.request(effective_params).map_err(|e| rejected(&e))?;
            match operation {
                "dms_send" => {
                    action = ChannelAction::Send;
                    contract = QQ_OFFICIAL_SEND_CONTRACT;
                    predicate = "qq_official_message_id_timestamp";
                }
                "dms_retract" => {
                    action = ChannelAction::Retract;
                    contract = QQ_OFFICIAL_RETRACT_CONTRACT;
                    predicate = "qq_official_delete_success";
                }
                _ => {}
            }
        }
        // The platform's own exclusivity: a strategy addresses groups by
        // OpenID or by group number, exactly one form.
        let exclusive_group_forms = |value: &Value| {
            let openids = value.get("group_openids").is_some();
            let ids = value.get("group_ids").is_some();
            openids != ids
        };
        match declared.name {
            "create_approval_strategy" if !exclusive_group_forms(effective_params) => {
                return Err(rejected(
                    "group_openids and group_ids are exclusive: pass exactly one",
                ));
            }
            "update_approval_strategy" => {
                if let Some(action) = effective_params.get("group_action")
                    && !exclusive_group_forms(action)
                {
                    return Err(rejected(
                        "group_action group_openids and group_ids are exclusive: pass exactly one",
                    ));
                }
            }
            _ => {}
        }
        Ok(ChannelDispatch {
            channel: QQ_OFFICIAL_CHANNEL_ID.to_string(),
            action,
            platform_action: declared.name.to_string(),
            params: effective_params.clone(),
            account: self.config.account_scope(),
            tenant: None,
            conversation: Some(target.id.clone()),
            attachments,
            contract_digest: Digest::blake3(contract),
            acceptance_predicate: predicate.to_string(),
            echo: None,
        })
    }
}

/// The source labels of the official QQ plugin.
fn owned_sources() -> Vec<String> {
    vec![QQ_OFFICIAL_SOURCE.to_string()]
}

struct ResolvedRetract {
    scope: String,
    target_id: String,
    message_id: String,
    source_operation_id: Option<EntityId>,
}

enum RetractResolveError {
    Rejected(String),
    Unavailable(String),
}

impl RetractResolveError {
    fn into_message(self) -> String {
        match self {
            Self::Rejected(msg) | Self::Unavailable(msg) => msg,
        }
    }
}

fn valid_retract_target_id(id: &str) -> bool {
    !matches!(id, "" | "." | "..")
        && id.len() <= 1024
        && !id.chars().any(char::is_whitespace)
        && !id.contains(['/', '?', '#', '%', '\\'])
}

fn retract_kind_for_scope(scope: &str) -> Option<&'static str> {
    match scope {
        "group" => Some(QQ_OFFICIAL_KIND_GROUP),
        "private" => Some(QQ_OFFICIAL_KIND_PRIVATE),
        "channel" => Some(QQ_OFFICIAL_KIND_CHANNEL),
        _ => None,
    }
}

fn seal_retract_conversation(
    target_id: &str,
    source_operation_id: EntityId,
    provider_message_id: &str,
) -> String {
    format!(
        "op/{ACTION_RETRACT}/{target_id}/op/{source_operation_id}/msg/{}",
        super::api::encode_segment(provider_message_id)
    )
}

fn parse_sealed_retract_conversation(conversation: &str) -> Option<(&str, EntityId, String)> {
    let rest = conversation.strip_prefix("op/retract_message/")?;
    let (target_id, tail) = rest.split_once("/op/")?;
    let (op_str, encoded_mid) = tail.split_once("/msg/")?;
    let op_id: EntityId = op_str.parse().ok()?;
    let mid = super::api::decode_segment(encoded_mid)?;
    if target_id.is_empty() || mid.is_empty() {
        return None;
    }
    Some((target_id, op_id, mid))
}

impl ChannelPlugin for QqOfficialChannel {
    fn channel_id(&self) -> &str {
        QQ_OFFICIAL_CHANNEL_ID
    }

    fn account_scope(&self) -> String {
        self.config.account_scope()
    }

    /// What the official platform can really do for this bot.
    ///
    /// The differences are platform facts, not preferences:
    ///
    /// * typing exists only in a guild channel;
    /// * a group send answers with a message id that covers the whole group
    ///   audience, while a single chat answers for one person;
    /// * the passive reply window belongs to the platform and expires;
    /// * whether every group message arrives (not only the ones that mention
    ///   the bot) depends on a platform-side permission.
    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities {
            direct: true,
            group: true,
            thread: false,
            guild_channel: true,
            rich_text: true,
            message_reference: true,
            send_image: true,
            mention_all: true,
            attachments: true,
            // The official platform has no message-edit endpoint: its API
            // index offers send, retract and media upload for private and
            // group chats, and nothing that changes a message that was
            // already sent. Advertising an edit would promise an ability
            // the platform does not have (RT19).
            edit: false,
            retract: true,
            // The platform has a guild-only typing endpoint, and this adapter
            // can call it — but one reply is one effect, so a typing indicator
            // could only be sent instead of the answer, or after it (when it
            // says nothing). The capability table lists what `describe` can
            // really produce, so typing is not advertised.
            typing: false,
            proactive: true,
            administration: true,
            notes: vec![
                "typing is a channel-only endpoint, and one reply is one effect: the indicator would arrive after the answer, so it is not offered as a capability".to_string(),
                "the platform has no message-edit endpoint: a message that was sent cannot be changed, only retracted".to_string(),
                "a retract only works within 2 minutes of the message, and only for the bot's own message".to_string(),
                "the passive reply window belongs to the platform: 60 minutes and 4 replies in a private chat, 60 minutes and 5 replies in a group (50 for a group owner or admin), 5 minutes in a guild channel".to_string(),
                "active messages are the platform's business: a user can switch off the bot's active messages, a group owner has to allow the bot to speak in the group first, and the rate limits are 60 per minute per bot (30 unverified), 20 per minute per conversation, 1000 per day per conversation".to_string(),
                "full group traffic needs a platform-side permission; by default only messages that mention the bot arrive".to_string(),
                "the official platform issues per-application OpenIDs; the numeric QQ number is not available here".to_string(),
                "group management operations require the bot to hold the group admin identity in that group; the platform answers its own permission errors verbatim (40103012 the owner closed the member-removal switch, 40103011 the bot closed it, 11253 the app lacks the interface permission)".to_string(),
                "the official OpenAPI v2 has no endpoint to rename a group or to grant group admin; the adapter does not pretend otherwise".to_string(),
                "the member blacklist, join request list and approval strategy endpoints are whitelist-gated on the platform side: error 11253 when the app lacks the interface permission".to_string(),
                "member mute is capped at 30 days and 20 members per call; batch removal and blacklist operations are capped at 20 members per call; strategy execution is asynchronous (about 10 minutes) and a bot holds at most 20 strategies".to_string(),
                "group and channel sends support mention_all=true (wire markup <qqbot-at-everyone />), subject to group admin permission and platform daily quota (refused with 40034142 quota exceeded or 40034143 missing permission); private chats reject mention_all".to_string(),
            ],
        }
    }

    /// The channel management operations this plugin offers.
    ///
    /// They are the official platform's management family: group and member
    /// information, muting, member removal, blacklist, join requests and
    /// approval strategies. The platform decides what the bot may actually
    /// do in a group and answers its own permission errors.
    fn operations(&self) -> &[ChannelOperation] {
        admin_operations()
    }

    fn sources(&self) -> &[String] {
        // The registry keeps the labels unique; the value is computed once.
        static SOURCES: std::sync::LazyLock<Vec<String>> =
            std::sync::LazyLock::new(owned_sources);
        &SOURCES
    }

    fn kinds(&self) -> &[ReplyKind] {
        QQ_OFFICIAL_REPLY_KINDS
    }

    fn prompt_names(&self) -> &str {
        "QQ 群开放ID、用户开放ID 或频道ID"
    }

    fn classify(&self, source: &str, raw: &Value) -> Option<ChannelEnvelope> {
        if source != QQ_OFFICIAL_SOURCE {
            return None;
        }
        super::events::classify(&self.config, raw)
    }

    fn staged_text(&self, envelope: &ChannelEnvelope) -> String {
        let audience = envelope.reply_target.as_ref().map(|target| {
            let base = self.kinds().iter().find(|kind| kind.tag == target.kind)
                .map_or(target.label.as_str(), |kind| kind.audience);
            if target.kind == QQ_OFFICIAL_KIND_GROUP
                && let Some(name) = self
                    .group_names
                    .get(&target.id)
                    .or_else(|| group_name_from_label(&target.label))
            {
                return format!("{base}「{name}」");
            }
            base.to_owned()
        });
        // The platform's own id is over a hundred characters long; the start
        // of the event id names the same message.
        let id = shenko_types::channel::envelope_event_id(QQ_OFFICIAL_SOURCE, envelope).to_string();
        let audience = audience.map(|audience| format!("message_id={} · {audience}", &id[..crate::ingress::SHORT_ID_LEN]));
        let resolved_quote = envelope
            .content
            .reply_to
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .and_then(|ref_idx| {
                let conversation = envelope
                    .conversation
                    .as_deref()
                    .or_else(|| envelope.reply_target.as_ref().map(|t| t.id.as_str()))?;
                self.ledger.lookup_message_ref(conversation, ref_idx).ok().flatten()
            });
        let quoted_other = resolved_quote.as_ref().and_then(|author| {
            (!author.is_own_account).then(|| {
                format_speaker_label(
                    author.display_name.as_deref(),
                    author.alias.as_deref(),
                    &author.platform_id,
                )
            })
        });
        let quoted_author = match (&resolved_quote, quoted_other.as_deref()) {
            (Some(author), _) if author.is_own_account => Some(QuotedAuthor::OwnAccount),
            (Some(_), Some(label)) if !label.is_empty() => Some(QuotedAuthor::Other(label)),
            _ => None,
        };
        staged_message_with_options(
            envelope,
            &StagedMessageOptions {
                audience: audience.as_deref(),
                verified_identity: None,
                quoted_author,
                bot_mention_identity: Some(BotMentionIdentity::ResolvedId(
                    self.config.app_id.trim(),
                )),
            },
        )
    }

    fn resolve_quoted_author(&self, envelope: &ChannelEnvelope) -> Option<String> {
        let ref_idx = envelope
            .content
            .reply_to
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())?;
        let conversation = envelope
            .conversation
            .as_deref()
            .or_else(|| envelope.reply_target.as_ref().map(|t| t.id.as_str()))?;
        let author = self.ledger.lookup_message_ref(conversation, ref_idx).ok().flatten()?;
        if author.is_own_account {
            return Some("own_account".to_owned());
        }
        let label = format_speaker_label(
            author.display_name.as_deref(),
            author.alias.as_deref(),
            &author.platform_id,
        );
        (!label.is_empty()).then_some(label)
    }

    fn resolve_reply(&self, kind: &str, id: &str) -> Option<PublicationTarget> {
        self.resolve_reply_checked(kind, id).ok()
    }

    fn resolve_reply_checked(&self, kind: &str, id: &str) -> Result<PublicationTarget, String> {
        if let Some(detail) = reject_pseudo_target_id(id) {
            return Err(detail);
        }
        if kind != QQ_OFFICIAL_KIND_RETRACT {
            let route = SEND_ROUTES
                .iter()
                .find(|route| route.kind == kind)
                .ok_or_else(|| format!("不支持的 QQ 受众类型 {kind}"))?;
            route.validate(&self.ledger, id).map_err(|error| match error {
                ChannelError::Rejected { detail, .. } => detail,
                other => other.to_string(),
            })?;
        }
        Ok(PublicationTarget::new(QQ_OFFICIAL_CHANNEL_ID, kind, id, self.account_scope())
            .with_scope(None, Some(id.to_string())))
    }

    /// Resolve one management operation into its sealed target.
    ///
    /// The target id is the operation's `id_param`; an operation that
    /// addresses the bot's own application (the strategy list and the
    /// creation) carries the app id. The id is the platform's own opaque
    /// token: it is stored exactly as reported and only checked for the
    /// characters a URL path would misread.
    fn resolve_operation(
        &self,
        operation: &ChannelOperation,
        params: &Value,
    ) -> Option<PublicationTarget> {
        self.resolve_operation_checked(operation, params).ok()
    }

    fn resolve_operation_checked(
        &self,
        operation: &ChannelOperation,
        params: &Value,
    ) -> Result<PublicationTarget, String> {
        if operation.name == ACTION_RETRACT {
            let resolved = self
                .resolve_retract_params(params)
                .map_err(RetractResolveError::into_message)?;
            let kind = retract_kind_for_scope(&resolved.scope)
                .ok_or_else(|| format!("不支持的撤回 scope：{}", resolved.scope))?;
            let conversation = match resolved.source_operation_id {
                Some(op_id) => {
                    seal_retract_conversation(&resolved.target_id, op_id, &resolved.message_id)
                }
                None => format!("op/{}/{}", operation.name, resolved.target_id),
            };
            return Ok(
                PublicationTarget::new(
                    QQ_OFFICIAL_CHANNEL_ID,
                    kind,
                    resolved.target_id,
                    self.account_scope(),
                )
                .with_scope(None, Some(conversation)),
            );
        }
        let id = if operation.id_param.is_empty() {
            self.config.app_id.trim()
        } else {
            params[operation.id_param]
                .as_str()
                .ok_or_else(|| format!("缺少操作目标参数 {}", operation.id_param))?
        };
        if matches!(id, "" | "." | "..")
            || id.len() > 1024
            || id.chars().any(char::is_whitespace)
            || id.contains(['/', '?', '#', '%', '\\'])
        {
            return Err("操作目标 ID 无效".to_string());
        }
        // 停发约定以真实受众为键。操作名只封入插件的会话命名空间，
        // 派发时再与操作参数交叉核对，普通回复的正文不参与路由判断。
        let (kind, conversation) = match SendRoute::for_operation(operation.name, params) {
            Some(route) => (route.kind, format!("op/{}/{id}", operation.name)),
            None => (operation.audience, id.to_owned()),
        };
        Ok(
            PublicationTarget::new(QQ_OFFICIAL_CHANNEL_ID, kind, id, self.account_scope())
                .with_scope(None, Some(conversation)),
        )
    }

    fn describe(&self, target: &PublicationTarget, content: &str) -> Result<ChannelDispatch, ChannelError> {
        let scope = self.config.account_scope();
        let operation = target
            .conversation
            .as_deref()
            .is_some_and(|key| key != target.id && key.starts_with("op/"));
        if target.channel != QQ_OFFICIAL_CHANNEL_ID
            || target.tenant.is_some()
            || (!target.account.is_empty() && target.account != scope)
            || (!operation
                && target
                    .conversation
                    .as_ref()
                    .is_some_and(|id| id != &target.id))
        {
            return Err(ChannelError::UnsupportedTarget {
                channel: target.channel.clone(),
                kind: target.kind.clone(),
            });
        }
        if target.id.is_empty() {
            return Err(ChannelError::UnresolvedReply {
                channel: target.channel.clone(),
                id: target.id.clone(),
            });
        }
        if operation || QQ_OFFICIAL_ADMIN_KINDS.contains(&target.kind.as_str()) {
            return self.describe_admin(target, content);
        }
        if matches!(target.kind.as_str(), QQ_OFFICIAL_KIND_RETRACT) {
            if target.mention_all {
                return Err(rejected(
                    "撤回消息不能使用 mention_all；仅群聊或频道发送支持 @全体成员。".into(),
                ));
            }
            let conversation = target
                .conversation
                .clone()
                .unwrap_or_else(|| target.id.clone());
            let own = self.own_message(&conversation).ok_or_else(|| {
                // Nothing of the bot's own is addressable there: the
                // platform's window has passed, or the bot never spoke in
                // that conversation. Say so instead of pretending.
                ChannelError::UnresolvedReply {
                    channel: target.channel.clone(),
                    id: target.id.clone(),
                }
            })?;
            // The platform only retracts a message within two minutes of the
            // send, and only the bot's own message. A retract that is older
            // than that is refused here, with the platform's own rule as the
            // reason, instead of a request that could only fail.
            if chrono::Utc::now() - own.at > RETRACT_WINDOW {
                return Err(ChannelError::Rejected {
                    channel: target.channel.clone(),
                    detail: "the platform only retracts a message within 2 minutes of the send"
                        .to_string(),
                });
            }
            let mut params = json!({
                "message_id": own.message_id,
                "scope": own.scope,
            });
            if own.scope == "group" {
                params["group_openid"] = Value::String(own.audience.clone());
            } else {
                params["user_openid"] = Value::String(own.audience.clone());
            }
            let (action, platform_action, contract) = (
                ChannelAction::Retract,
                ACTION_RETRACT,
                QQ_OFFICIAL_RETRACT_CONTRACT,
            );
            return Ok(ChannelDispatch {
                channel: QQ_OFFICIAL_CHANNEL_ID.to_string(),
                action,
                platform_action: platform_action.to_string(),
                params,
                account: scope,
                tenant: None,
                conversation: Some(conversation),
                attachments: vec![],
                contract_digest: Digest::blake3(contract),
                acceptance_predicate: "qq_official_delete_success".to_string(),
                echo: None,
            });
        }
        let route = SEND_ROUTES.iter().find(|route| route.kind == target.kind)
            .ok_or_else(|| ChannelError::UnsupportedTarget {
                channel: target.channel.clone(),
                kind: target.kind.clone(),
            })?;
        route.validate(&self.ledger, &target.id)?;
        if target.mention_all && route.scope == OutboundScope::Private {
            return Err(rejected(PRIVATE_MENTION_ALL_ERROR.into()));
        }
        let mut params = json!({ (route.parameter): target.id });
        if target.mention_all {
            params["mention_all"] = json!(true);
        }
        if let Some(context) = self.replies.get(&target.id) {
            // The platform drops a repeated msg_id and msg_seq pair.
            let msg_seq = self.ledger.next_reply_number(&context.message_id).map_err(|detail| {
                ChannelError::ValidationUnavailable { channel: QQ_OFFICIAL_CHANNEL_ID.into(), detail }
            })?;
            params["msg_id"] = Value::String(context.message_id);
            params["msg_seq"] = json!(msg_seq);
        }
        if let Some(short) = &target.reply_to_message_id {
            params["message_reference"] = json!({"message_id": self.quote_id(route, &target.id, short)?});
        }
        let attachments = target.image.iter().map(|image| self.outbound_image(route, &target.id, image))
            .collect::<Result<_, _>>()?;
        Ok(ChannelDispatch {
            channel: QQ_OFFICIAL_CHANNEL_ID.to_string(),
            action: ChannelAction::Send,
            platform_action: route.action.to_string(),
            params,
            account: scope,
            tenant: None,
            conversation: Some(target.id.clone()),
            attachments,
            contract_digest: Digest::blake3(QQ_OFFICIAL_SEND_CONTRACT),
            acceptance_predicate: "qq_official_message_id_timestamp".to_string(),
            echo: None,
        })
    }

    fn dispatch(
        &self,
        dispatch: &ChannelDispatch,
        content: &str,
    ) -> BoxFuture<'static, Result<ChannelReceipt, ChannelError>> {
        let api = self.api.clone();
        let dispatch = dispatch.clone();
        let content = content.to_string();
        let own = Arc::clone(&self.own);
        let ledger = Arc::clone(&self.ledger);
        let group_names = self.group_names.clone();
        let own_window = chrono::Duration::seconds(self.config.reply_window_seconds.max(1) as i64);
        Box::pin(async move {
            if dispatch.channel != QQ_OFFICIAL_CHANNEL_ID {
                return Err(ChannelError::UnsupportedTarget {
                    channel: dispatch.channel.clone(),
                    kind: dispatch.platform_action.clone(),
                });
            }
            match dispatch.action {
                ChannelAction::Send if dispatch.platform_action != "dms_send" => {
                    let unsupported = || ChannelError::UnsupportedTarget {
                        channel: dispatch.channel.clone(),
                        kind: dispatch.platform_action.clone(),
                    };
                    let name = dispatch.platform_action.as_str();
                    let rich_route = SendRoute::for_operation(name, &dispatch.params);
                    let route = rich_route
                        .or_else(|| SEND_ROUTES.iter().find(|route| route.action == name))
                        .ok_or_else(unsupported)?;
                    if rich_route.is_some() {
                        admin_operations()
                            .iter()
                            .find(|op| op.name == name)
                            .ok_or_else(unsupported)?
                            .validate_params(&dispatch.params)
                            .map_err(rejected)?;
                    }
                    let key = if rich_route.is_some() && dispatch.params.get("target_id").is_some() {
                        "target_id"
                    } else {
                        route.parameter
                    };
                    let id = dispatch.params[key].as_str().ok_or_else(unsupported)?;
                    if name == ACTION_RETRACT
                        || (name == "send_media" && dispatch.attachments.len() != 1)
                    {
                        return Err(unsupported());
                    }
                    if dispatch.account != ledger.account()
                        || dispatch.tenant.is_some()
                        || dispatch.conversation.as_deref() != Some(id)
                    {
                        return Err(unsupported());
                    }
                    // Admission can race a new inbound fact. Check again after T1,
                    // before touching the previous retract target or doing any I/O.
                    route.validate(&ledger, id)?;
                    let mention_all = dispatch.params["mention_all"].as_bool().unwrap_or(false);
                    if mention_all && route.scope == OutboundScope::Private {
                        return Err(rejected(PRIVATE_MENTION_ALL_ERROR.into()));
                    }
                    let reply_to = if rich_route.is_none() {
                        dispatch.params["msg_id"].as_str()
                    } else {
                        None
                    };
                    let msg_seq = dispatch.params["msg_seq"].as_u64().unwrap_or(1) as u32;
                    let preparation_failed = |stage: &str, error: QqApiError| ChannelError::Rejected {
                        channel: dispatch.channel.clone(),
                        detail: format!("message not sent: {stage} failed: {error}"),
                    };
                    // A dispatch that carries attachments sends media, not
                    // text: the platform needs an uploaded `file_info`
                    // before it accepts the message.
                    let mut body = if let Some(attachment) = dispatch.attachments.first() {
                        let scope = match route.scope {
                            OutboundScope::Group => MediaScope::Group(id.to_string()),
                            OutboundScope::Private => MediaScope::User(id.to_string()),
                            OutboundScope::Channel => return Err(unsupported()),
                        };
                        let (file_type, default_name) = match attachment.kind.as_str() {
                            "image" => (1, "image.png"),
                            "video" => (2, "video.mp4"),
                            "voice" => (3, "voice.silk"),
                            "file" => (4, "file.bin"),
                            _ => return Err(unsupported()),
                        };
                        let file_name = attachment.name.as_deref().unwrap_or(default_name);
                        let uploaded = if let Some(url) = attachment.locator.url.as_deref() {
                            api.upload_url(&scope, url, file_type, file_name).await
                        } else {
                            let bytes = super::api::read_media_attachment(attachment)
                                .await
                                .map_err(rejected)?;
                            api.upload_media(&scope, &bytes, file_name, file_type).await
                        }
                        .map_err(|error| preparation_failed("media upload", error))?;
                        let mut body = if rich_route.is_some() {
                            rich::body(name, &dispatch.params)
                        } else {
                            let caption = caption_with_options(&content, route.scope, mention_all);
                            let mut body = json!({"msg_type":7});
                            if !caption.is_empty() {
                                body["content"] = json!(caption);
                            }
                            body
                        };
                        body["media"] = json!({"file_info":uploaded.file_info});
                        body
                    } else if rich_route.is_some() {
                        rich::body(name, &dispatch.params)
                    } else {
                        build_outbound_with_options(&content, route.scope, mention_all).wire_body()
                    };
                    if let Some(reference) = dispatch.params.get("message_reference") {
                        body["message_reference"] = reference.clone();
                    }
                    let message = if name == "send_stream_message" {
                        api.prepare_stream(id, body).await
                    } else {
                        api.prepare_message(route.scope, id, body, reply_to, msg_seq)
                            .await
                    }
                    .map_err(|error| preparation_failed("authorization", error))?;
                    // New ingress may have committed during upload or token renewal.
                    // No asynchronous work remains between this check and the POST.
                    route.validate(&ledger, id)?;
                    if name == "send_input_notify" {
                        return message.post().await.map_err(|error| map_api_error(&dispatch.channel, error));
                    }
                    let previous = if route.scope == OutboundScope::Channel {
                        None
                    } else {
                        own.lock().remove(id)
                    };
                    let receipt = message.post().await
                        .map_err(|error| map_api_error(&dispatch.channel, error))?;
                    // Only a conclusive refusal proves the previous message
                    // is still the last one. Unknown ids are evidence only.
                    if !receipt.accepted && let Some(previous) = previous {
                        own.lock().entry(id.to_string()).or_insert(previous);
                    }
                    if receipt.accepted
                        && let Some(conversation) = dispatch.conversation.as_deref()
                        && let Some(ref_idx) = receipt
                            .raw
                            .pointer("/ext_info/ref_idx")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    {
                        let _ = ledger.record_message_ref(
                            conversation,
                            ref_idx,
                            &crate::ingress::MessageRefAuthor {
                                is_own_account: true,
                                platform_id: String::new(),
                                display_name: None,
                                alias: None,
                                short_message_id: receipt.provider_message_id.clone(),
                            },
                        );
                    }
                    // The bot's own message id is what a later retract
                    // addresses, so it is remembered with the
                    // audience it went to.
                    if let (Some(conversation), Some(message_id)) = (
                        dispatch.conversation.as_deref(),
                        receipt.provider_message_id.as_deref(),
                    ) {
                        let scope = match route.scope {
                            OutboundScope::Group => "group",
                            OutboundScope::Private => "private",
                            OutboundScope::Channel => return Ok(receipt),
                        };
                        Self::remember_own(
                            &own,
                            own_window,
                            conversation,
                            message_id,
                            scope,
                            id,
                        );
                    }
                    Ok(receipt)
                }
                ChannelAction::Retract
                    if dispatch.params.get("target_id").is_none()
                        && dispatch.platform_action == ACTION_RETRACT =>
                {
                    let message_id = dispatch
                        .params
                        .get("message_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !dispatch.conversation.as_ref().is_some_and(|key| {
                        own.lock().get(key).is_some_and(|current| current.message_id == message_id)
                    }) {
                        return Err(ChannelError::UnresolvedReply {
                            channel: dispatch.channel.clone(),
                            id: dispatch.conversation.unwrap_or_default(),
                        });
                    }
                    let scope = dispatch
                        .params
                        .get("scope")
                        .and_then(Value::as_str)
                        .unwrap_or("private");
                    match scope {
                        "group" => {
                            let group = dispatch
                                .params
                                .get("group_openid")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            api.retract_group(group, message_id).await
                        }
                        _ => {
                            let openid = dispatch
                                .params
                                .get("user_openid")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            api.retract_private(openid, message_id).await
                        }
                    }.map_err(|error| map_api_error(&dispatch.channel, error))
                }
                ChannelAction::Edit => {
                    // The official platform has no message-edit endpoint.
                    // A dispatch that asks for one is refused with the
                    // platform's own fact, never faked into a re-send.
                    Err(ChannelError::Rejected {
                        channel: dispatch.channel.clone(),
                        detail: "the official platform has no message-edit endpoint; a sent message can only be retracted"
                            .to_string(),
                    })
                }
                ChannelAction::Typing => {
                    let channel = dispatch
                        .params
                        .get("channel_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    api.typing(channel).await
                        .map_err(|error| map_api_error(&dispatch.channel, error))
                }
                ChannelAction::Admin | ChannelAction::Retract | ChannelAction::Send => {
                    let unsupported = || ChannelError::UnsupportedTarget {
                        channel: dispatch.channel.clone(),
                        kind: dispatch.platform_action.clone(),
                    };
                    if dispatch.account != ledger.account() || dispatch.tenant.is_some() {
                        return Err(unsupported());
                    }
                    // The target id was sealed at admission; the conversation
                    // is exactly what the operation addressed.
                    let conversation = dispatch.conversation.as_deref().ok_or_else(unsupported)?;
                    let params = &dispatch.params;
                    let name = dispatch.platform_action.as_str();
                    let op = admin_operations()
                        .iter()
                        .find(|op| op.name == name)
                        .ok_or_else(unsupported)?;
                    op.validate_params(params).map_err(rejected)?;
                    let expected = if name == ACTION_RETRACT {
                        params["target_id"].as_str().ok_or_else(unsupported)?
                    } else if op.id_param.is_empty() {
                        api.config().app_id.trim()
                    } else {
                        params[op.id_param].as_str().ok_or_else(unsupported)?
                    };
                    if expected != conversation
                        || matches!(expected, "" | "." | "..")
                        || expected.contains(['/', '?', '#', '%', '\\'])
                    {
                        return Err(unsupported());
                    }
                    let string_array = |key: &str| -> Option<Vec<String>> {
                        let items = params[key].as_array()?;
                        let mut out = Vec::with_capacity(items.len());
                        for item in items {
                            out.push(item.as_str()?.to_owned());
                        }
                        Some(out)
                    };
                    let result = match dispatch.platform_action.as_str() {
                        "user_info" => {
                            api.user_info(params["user_openid"].as_str().ok_or_else(unsupported)?)
                                .await
                        }
                        "group_info" => {
                            let res = api.group_info(conversation).await;
                            if let Ok(ref receipt) = res
                                && receipt.accepted
                            {
                                group_names.observe_group_info(conversation, &receipt.raw);
                            }
                            res
                        }
                        "bot_state" => api.group_bot_state(conversation).await,
                        "member_list" => {
                            api.group_members(
                                conversation,
                                params["cursor"].as_str(),
                                params["limit"].as_i64(),
                            )
                            .await
                        }
                        "member_info" => {
                            api.group_member(
                                conversation,
                                params["member_openid"].as_str().ok_or_else(unsupported)?,
                            )
                            .await
                        }
                        "blacklist_list" => {
                            api.group_member_blacklist(
                                conversation,
                                params["cursor"].as_str(),
                                params["limit"].as_i64(),
                            )
                            .await
                        }
                        "join_requests" => {
                            api.group_join_requests(
                                conversation,
                                params["cursor"].as_str(),
                                params["limit"].as_i64(),
                            )
                            .await
                        }
                        "restrict_chat_status" => {
                            api.group_restrict_chat_setting(conversation).await
                        }
                        "announce_list" => {
                            api.group_announces(
                                conversation,
                                params["cursor"].as_str(),
                                params["limit"].as_i64(),
                            )
                            .await
                        }
                        "strategy_list" => {
                            api.join_approval_strategies(
                                params["cursor"].as_str(),
                                params["limit"].as_i64(),
                            )
                            .await
                        }
                        "batch_remove_members" => {
                            api.batch_remove_members(
                                conversation,
                                &string_array("member_openids").ok_or_else(unsupported)?,
                            )
                            .await
                        }
                        "blacklist_operate" => {
                            api.operate_member_blacklist(
                                conversation,
                                params["op"].as_str().ok_or_else(unsupported)?,
                                &string_array("member_openids").ok_or_else(unsupported)?,
                            )
                            .await
                        }
                        "set_member_mute" => {
                            api.set_member_mute(
                                conversation,
                                params.get("members").ok_or_else(unsupported)?,
                            )
                            .await
                        }
                        "approval_join_request" => {
                            let mut body =
                                json!({"op": params["op"].as_str().ok_or_else(unsupported)?});
                            if let Some(id) =
                                params.get("join_request_id").and_then(Value::as_str)
                            {
                                body["join_request_id"] = json!(id);
                            }
                            if let Some(reason) =
                                params.get("reject_reason").and_then(Value::as_str)
                            {
                                body["reject_reason"] = json!(reason);
                            }
                            if let Some(block) = params
                                .get("add_to_member_blacklist")
                                .and_then(Value::as_bool)
                            {
                                body["add_to_member_blacklist"] = json!(block);
                            }
                            api.approval_join_request(
                                conversation,
                                params["member_openid"].as_str().ok_or_else(unsupported)?,
                                &body,
                            )
                            .await
                        }
                        "create_approval_strategy" => {
                            api.create_join_approval_strategy(params).await
                        }
                        "update_approval_strategy" => {
                            api.update_join_approval_strategy(conversation, params).await
                        }
                        "execute_approval_strategy" => {
                            api.execute_join_approval_strategy(conversation).await
                        }
                        "strategy_whitelist" => {
                            api.update_strategy_whitelist(
                                conversation,
                                params["op"].as_str().ok_or_else(unsupported)?,
                                &string_array("whitelist_users").ok_or_else(unsupported)?,
                            )
                            .await
                        }
                        "delete_approval_strategy" => {
                            api.delete_join_approval_strategy(conversation).await
                        }
                        "media_image_upload" => {
                            api.upload_markdown_image(
                                dispatch.attachments.first().ok_or_else(unsupported)?,
                            )
                            .await
                        }
                        ACTION_RETRACT => {
                            let route =
                                SendRoute::for_operation(name, params).ok_or_else(unsupported)?;
                            route.validate(&ledger, conversation)?;
                            let raw = params["message_id"].as_str().ok_or_else(unsupported)?;
                            let mid = super::api::encode_segment(raw);
                            let receipt = match route.scope {
                                OutboundScope::Private => {
                                    api.retract_private(conversation, &mid).await
                                }
                                OutboundScope::Group => api.retract_group(conversation, &mid).await,
                                OutboundScope::Channel => {
                                    api.retract_channel(
                                        conversation,
                                        &mid,
                                        params["hidetip"].as_bool().unwrap_or(false),
                                    )
                                    .await
                                }
                            };
                            if receipt.as_ref().is_ok_and(|r| r.accepted) {
                                let mut own = own.lock();
                                if own.get(conversation).is_some_and(|m| m.message_id == raw) {
                                    own.remove(conversation);
                                }
                            }
                            receipt
                        }
                        _ => {
                            api.operation(
                                operations::endpoint(name).ok_or_else(unsupported)?,
                                params,
                            )
                            .await
                        }
                    };
                    result.map_err(|error| {
                        if operations::effect(name) == operations::Effect::None {
                            rejected(format!("读取 {name} 失败，未执行写入。{error}"))
                        } else {
                            map_admin_api_error(&dispatch.channel, error)
                        }
                    })
                }
            }
        })
    }

    /// Fetch one published media locator from the platform's own CDN.
    ///
    /// The official platform publishes a temporary download URL per
    /// attachment. That URL already carries its own authority, so it is
    /// fetched as published; if the CDN refuses it, the installed account's
    /// access token is tried exactly once, because a bot-attached resource can
    /// need the account's credential. Both answers stay the platform's own:
    /// an aged-out locator is reported as expired, a refused credential as
    /// unauthenticated, and anything else as unavailable.
    fn resolve_attachment(
        &self,
        attachment: &ChannelAttachment,
    ) -> BoxFuture<'static, Result<ResolvedAttachment, AttachmentError>> {
        let attachment = attachment.clone();
        let api = self.api.clone();
        Box::pin(async move {
            let Some(url) = attachment
                .locator
                .url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_owned)
            else {
                return Err(AttachmentError::Refused {
                    attachment_id: attachment.attachment_id.clone(),
                    detail: "the platform published no download URL for this attachment".to_string(),
                });
            };
            let answer =
                crate::common::fetch_media_bounded(api.http(), &url, None, &attachment.attachment_id)
                    .await?;
            let (media_type, bytes) = match answer {
                crate::common::MediaAnswer::Delivered { media_type, bytes } => (media_type, bytes),
                crate::common::MediaAnswer::Refused { status, detail } => {
                    if is_expired_statement(&detail) {
                        return Err(AttachmentError::Expired {
                            attachment_id: attachment.attachment_id.clone(),
                            detail,
                        });
                    }
                    if matches!(status, 401 | 403) {
                        // One authenticated retry with the installed account:
                        // the same locator, the account's own credential, and
                        // the platform's answer to that credential.
                        let token = api.access_token().await.map_err(|error| {
                            AttachmentError::Unauthenticated {
                                channel: QQ_OFFICIAL_CHANNEL_ID.to_string(),
                                attachment_id: attachment.attachment_id.clone(),
                                detail: format!("no usable access token: {error}"),
                            }
                        })?;
                        match crate::common::fetch_media_bounded(
                            api.http(),
                            &url,
                            Some(&token),
                            &attachment.attachment_id,
                        )
                        .await?
                        {
                            crate::common::MediaAnswer::Delivered { media_type, bytes } => {
                                (media_type, bytes)
                            }
                            crate::common::MediaAnswer::Refused { status, detail } => {
                                if is_expired_statement(&detail) {
                                    return Err(AttachmentError::Expired {
                                        attachment_id: attachment.attachment_id.clone(),
                                        detail,
                                    });
                                }
                                return Err(crate::common::refused_attachment(
                                    QQ_OFFICIAL_CHANNEL_ID,
                                    &attachment.attachment_id,
                                    status,
                                    detail,
                                ));
                            }
                        }
                    } else {
                        return Err(crate::common::refused_attachment(
                            QQ_OFFICIAL_CHANNEL_ID,
                            &attachment.attachment_id,
                            status,
                            detail,
                        ));
                    }
                }
            };
            crate::common::resolved_from_media(&attachment, media_type, bytes)
        })
    }
}

/// Whether the platform's own answer says the signed locator aged out.
///
/// This is the provider's protocol vocabulary, not a subject-side judgement:
/// the CDN answers an expired signature with its own statement, and reporting
/// it as anything else would misattribute a locator lifetime to a credential.
fn is_expired_statement(detail: &str) -> bool {
    let lowered = detail.to_ascii_lowercase();
    lowered.contains("expired") || lowered.contains("过期")
}

/// Map an API failure onto the channel error vocabulary.
pub fn map_api_error(channel: &str, error: QqApiError) -> ChannelError {
    match error {
        QqApiError::Rejected { code, message, .. } => ChannelError::Rejected {
            channel: channel.to_string(),
            detail: super::api::attach_error_hint(message, code),
        },
        QqApiError::Unknown(detail) => ChannelError::Unknown {
            channel: channel.to_string(),
            detail,
            response: None,
        },
        QqApiError::UncertainResponse { detail, response } => ChannelError::Unknown {
            channel: channel.to_string(),
            detail,
            response: Some(response),
        },
        QqApiError::Incomplete(detail) => ChannelError::Transport {
            channel: channel.to_string(),
            detail,
        },
    }
}

/// Map a management API failure onto the channel error vocabulary, keeping
/// the platform's own error code in the detail: a permission refusal is
/// only actionable when the subject can read which permission failed
/// (the owner's removal switch, the bot's own switch, the app's interface
/// permission).
pub fn map_admin_api_error(channel: &str, error: QqApiError) -> ChannelError {
    if let QqApiError::Rejected { .. } = &error {
        return ChannelError::Rejected {
            channel: channel.to_string(),
            detail: error.to_string(),
        };
    }
    map_api_error(channel, error)
}

/// Register the official QQ plugin into a registry.
pub fn register(
    registry: &mut ChannelRegistry,
    plugin: Arc<QqOfficialChannel>,
) -> Result<(), ChannelRegistryError> {
    registry.register(plugin)
}

/// The reply kinds of the official QQ plugin, for callers that build their
/// own registry.
pub fn reply_kinds() -> &'static [ReplyKind] {
    QQ_OFFICIAL_REPLY_KINDS
}

#[cfg(test)]
#[path = "capability_tests.rs"]
mod capability_tests;
