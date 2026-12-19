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
    ChannelError, ChannelPlugin, ChannelReceipt, ChannelRegistry, ChannelRegistryError, ReplyKind,
    ResolvedAttachment,
};
use shenko_types::object::Digest;
use shenko_types::output::PublicationTarget;

use crate::common::{ChannelHealth, HealthState, ReplyContextCache};
use crate::ingress::SharedAdapterIngress;

use super::api::{MediaScope, QqApiError, QqOfficialApi};
use super::config::QqOfficialConfig;
use super::outbound::{OutboundScope, build_outbound};
use super::events::{
    QQ_OFFICIAL_CHANNEL_ID, QQ_OFFICIAL_KIND_CHANNEL, QQ_OFFICIAL_KIND_GROUP,
    QQ_OFFICIAL_KIND_PRIVATE, QQ_OFFICIAL_KIND_RETRACT, QQ_OFFICIAL_SOURCE,
};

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

impl SendRoute {
    fn validate(&self, ledger: &SharedAdapterIngress, id: &str) -> Result<(), ChannelError> {
        let reject = |detail| ChannelError::Rejected {
            channel: QQ_OFFICIAL_CHANNEL_ID.into(),
            detail,
        };
        if matches!(id, "" | "." | "..") || id.chars().any(char::is_whitespace)
            || id.contains(['/', '?', '#', '%', '\\'])
        {
            return Err(reject("invalid QQ audience id".into()));
        }
        if let Some(observed) = ledger.conflicting_reply_kind(id, self.kind).map_err(reject)? {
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
        }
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
}

/// The source labels of the official QQ plugin.
fn owned_sources() -> Vec<String> {
    vec![QQ_OFFICIAL_SOURCE.to_string()]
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
            message_reference: false,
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
            notes: vec![
                "typing is a channel-only endpoint, and one reply is one effect: the indicator would arrive after the answer, so it is not offered as a capability".to_string(),
                "the platform has no message-edit endpoint: a message that was sent cannot be changed, only retracted".to_string(),
                "a retract only works within 2 minutes of the message, and only for the bot's own message".to_string(),
                "the passive reply window belongs to the platform: 60 minutes and 4 replies in a private chat, 60 minutes and 5 replies in a group (50 for a group owner or admin), 5 minutes in a guild channel".to_string(),
                "active messages are the platform's business: a user can switch off the bot's active messages, a group owner has to allow the bot to speak in the group first, and the rate limits are 60 per minute per bot (30 unverified), 20 per minute per conversation, 1000 per day per conversation".to_string(),
                "full group traffic needs a platform-side permission; by default only messages that mention the bot arrive".to_string(),
                "the official platform issues per-application OpenIDs; the numeric QQ number is not available here".to_string(),
            ],
        }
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
        let who = envelope
            .actor
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(envelope.actor.platform_id.as_str());
        let body = envelope.content.text.trim();
        let attachments = if envelope.attachments.is_empty() {
            String::new()
        } else {
            let kinds = envelope
                .attachments
                .iter()
                .map(|attachment| {
                    attachment
                        .name
                        .clone()
                        .unwrap_or_else(|| attachment.kind.clone())
                })
                .collect::<Vec<_>>()
                .join("、");
            format!("（附 {kinds}）")
        };
        let text = if body.is_empty() {
            attachments
        } else {
            format!("{body}{attachments}")
        };
        match &envelope.reply_target {
            Some(target) => format!(
                "[{who} · {} · audience={} id={}] {text}",
                self.kinds().iter().find(|kind| kind.tag == target.kind)
                    .map_or(target.label.as_str(), |kind| kind.audience),
                target.kind, target.id,
            ),
            None => format!("[{who}] {text}"),
        }
    }

    fn resolve_reply(&self, kind: &str, id: &str) -> Option<PublicationTarget> {
        if id.is_empty() {
            return None;
        }
        if kind != QQ_OFFICIAL_KIND_RETRACT {
            let route = SEND_ROUTES.iter().find(|route| route.kind == kind)?;
            route.validate(&self.ledger, id).ok()?;
        }
        Some(PublicationTarget::new(QQ_OFFICIAL_CHANNEL_ID, kind, id, self.account_scope())
            .with_scope(None, Some(id.to_string())))
    }

    fn describe(&self, target: &PublicationTarget, _content: &str) -> Result<ChannelDispatch, ChannelError> {
        let scope = self.config.account_scope();
        if target.channel != QQ_OFFICIAL_CHANNEL_ID || target.tenant.is_some()
            || (!target.account.is_empty() && target.account != scope)
            || target.conversation.as_ref().is_some_and(|id| id != &target.id)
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
        if matches!(target.kind.as_str(), QQ_OFFICIAL_KIND_RETRACT) {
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
        let mut params = json!({ (route.parameter): target.id, "msg_seq": 1 });
        if let Some(context) = self.replies.get(&target.id) {
            params["msg_id"] = Value::String(context.message_id);
        }
        Ok(ChannelDispatch {
            channel: QQ_OFFICIAL_CHANNEL_ID.to_string(),
            action: ChannelAction::Send,
            platform_action: route.action.to_string(),
            params,
            account: scope,
            tenant: None,
            conversation: Some(target.id.clone()),
            attachments: vec![],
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
        let own_window = chrono::Duration::seconds(self.config.reply_window_seconds.max(1) as i64);
        Box::pin(async move {
            if dispatch.channel != QQ_OFFICIAL_CHANNEL_ID {
                return Err(ChannelError::UnsupportedTarget {
                    channel: dispatch.channel.clone(),
                    kind: dispatch.platform_action.clone(),
                });
            }
            match dispatch.action {
                ChannelAction::Send => {
                    let unsupported = || ChannelError::UnsupportedTarget {
                        channel: dispatch.channel.clone(),
                        kind: dispatch.platform_action.clone(),
                    };
                    let route = SEND_ROUTES.iter().find(|route| route.action == dispatch.platform_action)
                        .ok_or_else(unsupported)?;
                    let id = dispatch.params[route.parameter].as_str().ok_or_else(unsupported)?;
                    if dispatch.account != ledger.account() || dispatch.tenant.is_some()
                        || dispatch.conversation.as_deref() != Some(id)
                    {
                        return Err(unsupported());
                    }
                    // Admission can race a new inbound fact. Check again after T1,
                    // before touching the previous retract target or doing any I/O.
                    route.validate(&ledger, id)?;
                    let reply_to = dispatch.params["msg_id"].as_str();
                    let msg_seq = dispatch.params["msg_seq"].as_u64().unwrap_or(1) as u32;
                    // Invalidate the implicit retract target before the message
                    // can leave, even if the caller later cancels this future.
                    let take_previous = || {
                        dispatch.conversation.as_deref().and_then(|key| own.lock().remove(key))
                    };
                    let previous;
                    // A dispatch that carries attachments sends media, not
                    // text: the platform needs an uploaded `file_info`
                    // before it accepts the message.
                    let answer = if let Some(attachment) = dispatch.attachments.first() {
                        let scope = match route.scope {
                            OutboundScope::Group => MediaScope::Group(id.to_string()),
                            OutboundScope::Private => MediaScope::User(id.to_string()),
                            OutboundScope::Channel => return Err(unsupported()),
                        };
                        let bytes = crate::common::read_attachment_bytes(api.http(), attachment)
                            .await
                            .map_err(|detail| ChannelError::Rejected {
                                channel: dispatch.channel.clone(),
                                detail,
                            })?;
                        let file_name = attachment
                            .name
                            .clone()
                            .unwrap_or_else(|| "attachment".to_string());
                        let file_type = match attachment.kind.as_str() {
                            "image" => 1,
                            "video" => 2,
                            "voice" => 3,
                            _ => 4,
                        };
                        let uploaded = api
                            .upload_media(&scope, &bytes, &file_name, file_type)
                            .await
                            .map_err(|error| map_api_error(&dispatch.channel, error))?;
                        previous = take_previous();
                        api.send_media(&scope, &uploaded.file_info, reply_to, msg_seq).await
                    } else {
                        let outbound = build_outbound(&content, route.scope);
                        previous = if route.scope == OutboundScope::Channel { None } else { take_previous() };
                        match route.scope {
                            OutboundScope::Private => api.send_private(id, &outbound, reply_to, msg_seq).await,
                            OutboundScope::Group => api.send_group(id, &outbound, reply_to, msg_seq).await,
                            OutboundScope::Channel => api.send_channel(id, &outbound, reply_to).await,
                        }
                    };
                    // Only a conclusive refusal proves the previous message
                    // is still the last one. Unknown ids are evidence only.
                    if let (Some(key), Some(previous)) = (&dispatch.conversation, previous)
                        && (matches!(&answer, Ok(receipt) if !receipt.accepted)
                            || matches!(&answer, Err(QqApiError::Rejected { .. })))
                    {
                        own.lock().entry(key.clone()).or_insert(previous);
                    }
                    let receipt = answer.map_err(|error| map_api_error(&dispatch.channel, error))?;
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
                ChannelAction::Retract => {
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
        // Token acquisition and media upload precede the message endpoint.
        // Their HTTP helper also calls every non-2xx response "Rejected".
        QqApiError::Rejected { status: status @ (408 | 500..=599), .. } => ChannelError::Unknown {
            channel: channel.to_string(),
            detail: format!("QQ prerequisite HTTP {status}"),
            response: None,
        },
        QqApiError::Rejected { message, .. } => ChannelError::Rejected {
            channel: channel.to_string(),
            detail: message,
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
