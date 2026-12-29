//! QQ channel plugin — inbound classification, envelope projection and
//! outbound description/execution.
//!
//! Everything QQ-specific lives here: the OneBot v11 payload shape, the
//! numeric account ids, the reply audience kinds (`group`/`private`), the
//! attachment segments and the acceptance predicate of a send. The subject
//! core only ever sees the normalized envelope and the opaque target.
//!
//! Ordinary reachability is open: any user who can reach the account may
//! talk. Administration is a separate, owner-set fact (`config.admin_qq`);
//! it is never derived from a group role, the transport token or a
//! voiceprint.
use std::sync::Arc;

use base64::Engine as _;
use serde_json::Value;
use shenko_types::capabilities::ChannelCapabilities;
use shenko_types::channel::{
    AttachmentError, AttachmentLocator, AudienceShape, BoxFuture, ChannelAction, ChannelAttachment,
    ChannelDispatch, ChannelEnvelope, ChannelError, ChannelPlugin, ChannelReceipt,
    ChannelReplyTarget, ChannelRegistry, ReplyKind, ResolvedAttachment, STORED_OBJECT_LOCATOR,
    SUBJECT_FILE_LOCATOR, is_stored_object_prefix, parse_stored_object_digest,
};
use shenko_types::object::Digest;
use shenko_types::output::PublicationTarget;

use crate::attachments::parse_message;
use crate::client::{ContactQuery, NapCatClient, QueryReceipt, SendError};
use crate::config::NapCatConfig;

/// `PublicationTarget.channel` id and registration identity of this plugin.
pub const QQ_CHANNEL_ID: &str = "qq";

/// `InboxEvent.source` values this channel emits (the napcat transport).
pub const QQ_SOURCE: &str = "napcat";

/// The transport identity domain of the OneBot v11 wire protocol.
pub const QQ_TRANSPORT_IDENTITY_DOMAIN: &str = "onebot_v11";

/// The contract digest of the QQ send operation. It states the real
/// boundary: the provider answers, a human does not read, and a missing
/// answer is reconciled instead of repeated.
pub const QQ_SEND_CONTRACT: &[u8] =
    b"shenko.qq/onebot11-send/1;no-blind-replay;provider-accepted-not-read";

/// Reply audience kinds the model may address over this channel.
pub const QQ_REPLY_KINDS: &[ReplyKind] = &[
    ReplyKind {
        tag: "group",
        id_hint: "群号",
        audience: "群号",
    },
    ReplyKind {
        tag: "private",
        id_hint: "QQ号",
        audience: "QQ号",
    },
];

/// The QQ channel plugin.
#[derive(Clone)]
pub struct NapCatChannel {
    config: Arc<NapCatConfig>,
    client: Arc<NapCatClient>,
}

impl NapCatChannel {
    /// Bind the plugin to a live connector.
    pub fn new(config: NapCatConfig, client: Arc<NapCatClient>) -> Self {
        Self {
            config: Arc::new(config),
            client,
        }
    }

    fn classify_history_envelope(
        &self,
        raw: &Value,
        audience: &str,
        peer: u64,
        observed_at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<ChannelEnvelope> {
        use anyhow::{Context, ensure};
        let mut frame = raw.clone();
        ensure!(frame.is_object(), "history message must be an object");
        let id = |v: &Value| platform_id(v).and_then(|s| Self::qq_number(&s));
        let account = self.config.bot_qq;
        if let Some(value) = raw.get("self_id") { ensure!(id(value) == Some(account), "foreign history account"); }
        let source = raw.pointer("/sender/user_id").or_else(|| raw.get("user_id")).and_then(id).context("history message has no sender")?;
        let post = raw.get("post_type").and_then(Value::as_str);
        ensure!(matches!(post, None | Some("message" | "message_sent")), "invalid history event type");
        ensure!(post != Some("message_sent") || source == account, "outgoing history has foreign sender");
        frame["post_type"] = if source == account { "message_sent" } else { "message" }.into();
        let scope = match audience {
            "group" => raw.get("group_id").and_then(id),
            "private" if source == account => {
                if let Some(target) = raw.get("target_id") { ensure!(id(target) == Some(peer), "foreign private peer"); }
                frame["target_id"] = peer.into();
                Some(peer)
            }
            "private" => {
                if let Some(target) = raw.get("target_id") { ensure!(id(target) == Some(account), "foreign private recipient"); }
                Some(source)
            }
            _ => None,
        };
        ensure!(scope == Some(peer), "foreign history conversation");
        if let Some(time) = raw.get("time").and_then(Value::as_str).and_then(|s| s.parse::<i64>().ok()) { frame["time"] = time.into(); }
        let mut envelope = self.classify(QQ_SOURCE, &frame).context("unrecognized history message")?;
        let target = envelope.reply_target.as_ref().context("missing history conversation")?;
        ensure!(target.kind == audience && target.id == peer.to_string() && !envelope.message_id.is_empty(), "history message target or id mismatch");
        envelope.received_at = observed_at;
        Ok(envelope)
    }

    /// 将查询回来的消息映射成与实时收件一致的信封。请求坐标、平台声明和实际发言人必须一致。
    pub fn history_message(&self, raw: &Value, audience: &str, peer: u64, observed_at: chrono::DateTime<chrono::Utc>) -> anyhow::Result<Value> {
        use anyhow::Context;
        let envelope = self.classify_history_envelope(raw, audience, peer, observed_at)?;
        let target = envelope.reply_target.as_ref().context("missing history conversation")?;
        Ok(serde_json::json!({"account":envelope.account, "conversation":target, "message_id":envelope.message_id,
            "message_seq":raw.get("message_seq"), "actor":envelope.actor, "occurred_at":envelope.occurred_at,
            "observed_at":observed_at, "content":envelope.content}))
    }

    /// `get_msg` 不限定会话，所以必须从原件确认账号、受众类型以及双方身份。
    async fn verify_reference_envelope(&self, kind: &str, peer: u64, message_id: &str) -> anyhow::Result<ChannelEnvelope> {
        use anyhow::{Context, ensure};
        let number = message_id.parse::<serde_json::Number>().context("原消息不是 OneBot 整数 ID")?;
        ensure!((number.is_i64() || number.is_u64()) && number.to_string() == message_id, "原消息 ID 格式无效");
        let response = self.client.query(ContactQuery::Message { message_id: number }).await?;
        let checked = |receipt: &QueryReceipt| -> anyhow::Result<()> {
            ensure!(receipt.raw["status"] == "ok" && receipt.raw["retcode"].as_i64() == Some(0),
                "{} 未返回可核对的原件，retcode={}", receipt.action, receipt.raw["retcode"]);
            if let Some(value) = receipt.raw.get("self_id") {
                ensure!(platform_id(value).as_deref() == Some(&self.config.bot_qq.to_string()), "响应来自其他账号");
            }
            Ok(())
        };
        checked(&response)?;
        let raw = &response.raw["data"];
        ensure!(platform_id(&raw["message_id"]).as_deref() == Some(message_id), "返回的原消息 ID 不匹配");
        ensure!(matches!((kind, raw["message_type"].as_str()), ("group", Some("group")) | ("private", Some("private" | "friend" | "group_temp"))), "原消息属于其他类型的会话");
        if kind == "private" {
            let sender = raw.pointer("/sender/user_id").or_else(|| raw.get("user_id")).and_then(platform_id);
            if sender.as_deref() == Some(&self.config.bot_qq.to_string()) {
                ensure!(platform_id(&raw["target_id"]).as_deref() == Some(&peer.to_string()), "原私聊消息缺少可核对的收件人");
            }
        }
        let envelope = self.classify_history_envelope(raw, kind, peer, response.observed_at)?;
        if response.raw.get("self_id").is_none() && raw.get("self_id").is_none() {
            let login = self.client.query(ContactQuery::LoginInfo).await?;
            checked(&login)?;
            ensure!(platform_id(&login.raw["data"]["user_id"]).as_deref() == Some(&self.config.bot_qq.to_string()), "登录账号与此次发信账号不符");
        }
        Ok(envelope)
    }

    async fn verify_reference(&self, kind: &str, peer: u64, message_id: &str) -> anyhow::Result<()> {
        self.verify_reference_envelope(kind, peer, message_id).await.map(|_| ())
    }

    fn outbound_image(image: &str) -> Result<ChannelAttachment, ChannelError> {
        let reject = |detail: String| ChannelError::Rejected {
            channel: QQ_CHANNEL_ID.to_string(),
            detail,
        };
        let mut attachment = ChannelAttachment {
            attachment_id: "image".into(),
            kind: "image".into(),
            name: None,
            mime: None,
            bytes: None,
            hash: None,
            locator: AttachmentLocator {
                kind: "url".into(),
                host: None,
                path: None,
                url: None,
                params: None,
            },
            object: None,
            expires_at: None,
            perceived: Vec::new(),
        };
        let image = image.trim();
        if image.starts_with("https://") && !image.contains(char::is_whitespace) {
            attachment.locator.url = Some(image.into());
        } else if image.starts_with("/home/") {
            attachment.locator.kind = SUBJECT_FILE_LOCATOR.into();
            attachment.locator.path = Some(image.into());
        } else if let Some(digest) = parse_stored_object_digest(image) {
            attachment.locator.kind = STORED_OBJECT_LOCATOR.into();
            attachment.locator.params = Some(serde_json::json!({"digest": digest.0}));
        } else if is_stored_object_prefix(image) {
            return Err(reject(
                "对象编号无效：需要 blake3:<64位十六进制> 或 /objects/<64位十六进制>，消息未发送".into(),
            ));
        } else if image.parse::<serde_json::Number>().is_ok_and(|n| (n.is_i64() || n.is_u64()) && n.to_string() == image) {
            attachment.locator.kind = "onebot_message_image".into();
            attachment.locator.params = Some(serde_json::json!({"message_id": image}));
        } else {
            return Err(reject(format!(
                "无法识别的图片来源 {image:?}：请使用 https://、/home/...、blake3:<64位十六进制>、/objects/<64位十六进制> 或同会话的整数 message_id，消息未发送"
            )));
        }
        Ok(attachment)
    }

    /// The QQ number of a platform id, when it is one.
    ///
    /// QQ ids are decimal numbers. The conversion stays inside this plugin:
    /// no other layer parses them.
    fn qq_number(id: &str) -> Option<u64> {
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        id.parse::<u64>().ok().filter(|number| *number > 0)
    }

    /// Classify a OneBot notice into the observation it is.
    ///
    /// Only the notices that carry a fact about the conversation are
    /// classified: a recall, a member change, a poke. Everything else stays
    /// unclassified and keeps the plain-header fallback, so an unknown event
    /// never invents a meaning.
    fn classify_notice(&self, raw: &Value) -> Option<ChannelEnvelope> {
        let notice_type = raw.get("notice_type").and_then(Value::as_str)?;
        let account = self.config.account_scope();
        let actor_id = raw
            .get("user_id")
            .and_then(platform_id)
            .or_else(|| raw.get("operator_id").and_then(platform_id));
        let occurred_at = raw
            .get("time")
            .and_then(Value::as_i64)
            .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0));
        let stamp = raw
            .get("time")
            .and_then(Value::as_i64)
            .map(|seconds| seconds.to_string())
            .unwrap_or_default();

        let (text, group_id, peer) = match notice_type {
            "group_recall" => {
                let group = raw.get("group_id").and_then(platform_id)?;
                let recalled = raw.get("message_id").and_then(platform_id)?;
                (format!("撤回了消息 {recalled}"), Some(group.clone()), Some(group))
            }
            "friend_recall" => {
                let recalled = raw.get("message_id").and_then(platform_id)?;
                let peer = raw.get("user_id").and_then(platform_id)?;
                (format!("撤回了消息 {recalled}"), None, Some(peer))
            }
            "group_increase" => {
                let group = raw.get("group_id").and_then(platform_id)?;
                (format!("加入了群 {group}"), Some(group.clone()), Some(group))
            }
            "group_decrease" => {
                let group = raw.get("group_id").and_then(platform_id)?;
                (format!("离开了群 {group}"), Some(group.clone()), Some(group))
            }
            "poke_notice" => {
                let peer = raw.get("user_id").and_then(platform_id)?;
                ("戳了戳这个账号".to_string(), None, Some(peer))
            }
            _ => return None,
        };

        let conversation = group_id.clone().or_else(|| peer.clone());
        let reply_target = match (&group_id, &peer) {
            (Some(group), _) => Some(ChannelReplyTarget {
                kind: "group".to_string(),
                id: group.clone(),
                label: format!("群 {group}"),
                account: account.clone(),
                tenant: None,
                conversation: Some(group.clone()),
                shape: Some(AudienceShape::Group),
            }),
            (None, Some(peer)) => Some(ChannelReplyTarget {
                kind: "private".to_string(),
                id: peer.clone(),
                label: format!("私聊 QQ {peer}"),
                account: account.clone(),
                tenant: None,
                conversation: Some(peer.clone()),
                shape: Some(AudienceShape::OneToOne),
            }),
            (None, None) => None,
        };
        let actor = shenko_types::channel::ChannelActor {
            platform_id: actor_id.clone().unwrap_or_default(),
            display_name: None,
            alias: None,
            person_ref: None,
            role_grant_ref: actor_id
                .as_deref()
                .and_then(NapCatChannel::qq_number)
                .filter(|number| self.config.is_admin(*number))
                .map(|number| format!("qq-admin:{number}")),
            group_role: None,
            // A notice reports an action, not the origin of a sent line.
            own_account: None,
        };
        // A recall names the message it removed; the identity keeps it.
        let recalled_message = match notice_type {
            "group_recall" | "friend_recall" => raw.get("message_id").and_then(platform_id),
            _ => None,
        };
        // The event identity must be stable across a redelivery and distinct
        // per event: the same recall seen twice is one observation.
        let actor_key = actor_id.clone().unwrap_or_default();
        let conversation_key = group_id.clone().or_else(|| peer.clone()).unwrap_or_default();
        let message_id = match &recalled_message {
            Some(recalled) => {
                format!("notice:{notice_type}:{actor_key}:{conversation_key}:{recalled}:{stamp}")
            }
            None => format!("notice:{notice_type}:{actor_key}:{conversation_key}:{stamp}"),
        };
        Some(ChannelEnvelope {
            schema_version: 1,
            provider: QQ_CHANNEL_ID.to_string(),
            account,
            tenant: None,
            transport_identity_domain: QQ_TRANSPORT_IDENTITY_DOMAIN.to_string(),
            conversation,
            thread: None,
            message_id,
            source_event_revision: None,
            occurred_at,
            received_at: chrono::Utc::now(),
            actor,
            content: shenko_types::channel::ChannelContent {
                text,
                segments: Vec::new(),
                mentions: Vec::new(),
                reply_to: None,
            },
            reply_target,
            attachments: Vec::new(),
            raw_ref: None,
        })
    }
}

impl ChannelPlugin for NapCatChannel {
    fn channel_id(&self) -> &str {
        QQ_CHANNEL_ID
    }

    fn account_scope(&self) -> String {
        self.config.account_scope()
    }

    /// What the NapCat (OneBot v11) platform really does for this bot.
    ///
    /// The table lists what `describe` can really produce, and a field that
    /// is `false` is a promise NOT to attempt the action (RT19).
    ///
    /// This plugin calls exactly two OneBot actions — `send_group_msg` and
    /// `send_private_msg` — so it offers neither editing nor retracting: a
    /// capability the plugin cannot produce must not be advertised.
    ///
    /// The `proactive` flag is a promise this connector has not been able to
    /// check against a live platform: no real NapCat/QQ account has run an
    /// unsolicited send through this plugin, and the passive reply window and
    /// the rate limit of this route have no measured value. The QQ-official
    /// route records its window and its rate limit as variable platform
    /// facts; this route is in the same
    /// "unknown" state and must not be read as an unlimited proactive reach.
    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities {
            direct: true,
            group: true,
            thread: false,
            guild_channel: false,
            // QQ renders no markup: the body is plain text, and this plugin
            // downgrades Markdown markers before sending because the platform
            // would show them literally. A mention and a quote travel as their
            // own segments, which is structure, not styled text.
            rich_text: false,
            message_reference: true,
            send_image: true,
            mention_all: false,
            attachments: true,
            edit: false,
            retract: false,
            typing: false,
            proactive: true,
            administration: false,
            notes: vec![
                "this plugin calls only send_group_msg and send_private_msg: it offers neither editing nor retracting, because it cannot produce either".to_string(),
                "there is no typing action in the OneBot actions this plugin calls, and one reply is one effect".to_string(),
                "QQ renders no markup: the body is plain text and Markdown markers are downgraded before the send; write @<QQ号> for a real mention; to answer an older message, pass its own message_id as reply_to_message_id on the send tool".to_string(),
                "the account scope is this bot's own QQ number: the platform addresses messages by number, and the plugin only ever acts as itself".to_string(),
                "QQ groups and private chats are the two scopes; there are no threads and no guild channels here".to_string(),
                "proactive reachability is declared but unverified against a live platform: no real NapCat/QQ account has run an unsolicited send through this plugin, and the passive reply window and the rate limit of this route are not measured; the QQ-official route records its window and its rate limit as variable platform facts, so this route is in the same unknown state".to_string(),
            ],
        }
    }

    fn sources(&self) -> &[String] {
        // One owned source label; the registry keeps it unique.
        static SOURCES: std::sync::LazyLock<Vec<String>> =
            std::sync::LazyLock::new(|| vec![QQ_SOURCE.to_string()]);
        &SOURCES
    }

    fn kinds(&self) -> &[ReplyKind] {
        QQ_REPLY_KINDS
    }

    fn prompt_names(&self) -> &str {
        "QQ 号或群号"
    }

    fn classify(&self, source: &str, raw: &Value) -> Option<ChannelEnvelope> {
        if source != QQ_SOURCE {
            return None;
        }
        // An already normalized envelope classifies to itself, so the model
        // projection is identical at admission and at replay.
        if raw.get("provider").and_then(Value::as_str) == Some(QQ_CHANNEL_ID)
            && raw.get("schema_version").and_then(Value::as_u64) == Some(1)
        {
            return serde_json::from_value::<ChannelEnvelope>(raw.clone()).ok();
        }
        let post_type = raw.get("post_type").and_then(Value::as_str)?;
        // A platform notice is an event the account observed, not a message
        // somebody wrote. It still belongs to the subject: a recall means a
        // message the subject may have quoted no longer exists, and a member
        // change is exactly the kind of thing a personal agent is supposed to
        // notice.
        if post_type == "notice" {
            return self.classify_notice(raw);
        }
        // `message_sent` is the NapCat/go-cqhttp extension that reports the
        // bot's own message, including one sent from another client of the same
        // account. It is a real conversation fact: the account spoke in that
        // audience. It is staged as the account's own line (see
        // `staged_text`), never as a person's message.
        if !matches!(post_type, "message" | "message_sent") {
            return None;
        }
        let own_message = post_type == "message_sent";
        let message_type = raw
            .get("message_type")
            .and_then(Value::as_str)
            .unwrap_or("private");
        let sender = raw.get("sender");
        let sender_id = sender
            .and_then(|sender| sender.get("user_id"))
            .or_else(|| raw.get("user_id"))
            .and_then(platform_id);
        let display_name = sender
            .and_then(|sender| sender.get("card"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .or_else(|| {
                sender
                    .and_then(|sender| sender.get("nickname"))
                    .and_then(Value::as_str)
            })
            .map(str::to_owned);
        let group_role = sender
            .and_then(|sender| sender.get("role"))
            .and_then(Value::as_str)
            .filter(|role| !role.is_empty())
            .map(str::to_owned);
        let account = self.config.account_scope();
        let (reply_target, conversation) = match message_type {
            "group" => {
                let group_id = raw.get("group_id").and_then(platform_id)?;
                (
                    Some(ChannelReplyTarget {
                        kind: "group".to_string(),
                        id: group_id.clone(),
                        label: format!("群 {group_id}"),
                        account: account.clone(),
                        tenant: None,
                        conversation: Some(group_id.clone()),
                        shape: Some(AudienceShape::Group),
                    }),
                    Some(group_id),
                )
            }
            "private" | "friend" | "group_temp" => {
                // For an own `message_sent` frame the peer is `target_id`; a
                // frame without it cannot name the audience unambiguously, so
                // it is left unclassified rather than inventing a conversation.
                let peer = if own_message {
                    raw.get("target_id").and_then(platform_id)?
                } else {
                    raw.get("user_id")
                        .and_then(platform_id)
                        .or_else(|| sender_id.clone())?
                };
                (
                    Some(ChannelReplyTarget {
                        kind: "private".to_string(),
                        id: peer.clone(),
                        label: format!("私聊 QQ {peer}"),
                        account: account.clone(),
                        tenant: None,
                        conversation: Some(peer.clone()),
                        shape: Some(AudienceShape::OneToOne),
                    }),
                    Some(peer),
                )
            }
            _ => (None, None),
        };
        let message = raw.get("message").filter(|value| !value.is_null())
            .or_else(|| raw.get("raw_message")).unwrap_or(&Value::Null);
        let parsed = parse_message(message, &self.config);
        let text = parsed
            .segments
            .iter()
            .filter_map(|segment| segment.text.clone())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("");
        let text = if text.is_empty() && parsed.reply_to.is_none() {
            raw.get("raw_message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        } else {
            text
        };
        let reply_to = parsed.reply_to.clone().or_else(|| {
                raw.get("source")
                    .and_then(|source| source.get("message_id"))
                    .and_then(platform_id)
            });
        let message_id = raw
            .get("message_id")
            .and_then(platform_id)
            .or_else(|| {
                raw.get("message_id")
                    .and_then(Value::as_u64)
                    .map(|id| id.to_string())
            })
            .unwrap_or_default();
        let actor = shenko_types::channel::ChannelActor {
            platform_id: sender_id.clone().unwrap_or_default(),
            display_name,
            alias: None,
            person_ref: None,
            role_grant_ref: sender_id
                .as_deref()
                .and_then(NapCatChannel::qq_number)
                .filter(|account| self.config.is_admin(*account))
                .map(|account| format!("qq-admin:{account}")),
            group_role,
            own_account: Some(own_message),
        };
        Some(ChannelEnvelope {
            schema_version: 1,
            provider: QQ_CHANNEL_ID.to_string(),
            account,
            tenant: None,
            transport_identity_domain: QQ_TRANSPORT_IDENTITY_DOMAIN.to_string(),
            conversation,
            thread: None,
            message_id,
            source_event_revision: None,
            occurred_at: raw
                .get("time")
                .and_then(Value::as_i64)
                .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0)),
            received_at: chrono::Utc::now(),
            actor,
            content: shenko_types::channel::ChannelContent {
                text,
                segments: parsed.segments,
                mentions: parsed.mentions,
                reply_to,
            },
            reply_target,
            attachments: parsed.attachments,
            raw_ref: None,
        })
    }

    fn staged_text(&self, envelope: &ChannelEnvelope) -> String {
        let who = envelope
            .actor
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(envelope.actor.platform_id.as_str());
        // Classification owns attribution. A historical missing fact stays
        // unknown; the runtime reuses its prior staged projection when one
        // exists, rather than reconstructing it from today's account config.
        // A notice is an event, not a sent line.
        let is_notice = envelope.message_id.starts_with("notice:");
        let mut who = match (is_notice, envelope.actor.own_account) {
            (true, _) => who.to_string(),
            (false, Some(true)) => format!("{who}（本账号发出）"),
            (false, Some(false)) => who.to_string(),
            (false, None) => format!("{who}（是否本账号发出未记录）"),
        };
        if !is_notice {
            let verified_person = envelope
                .actor
                .person_ref
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let is_verified_admin = envelope.actor.role_grant_ref.is_some();
            match (verified_person, is_verified_admin) {
                (Some(person), true) => who.push_str(&format!("【已核实：{person}，管理员】")),
                (None, true) => who.push_str("【已核实：管理员账号】"),
                (Some(person), false) => who.push_str(&format!("【已核实：{person}】")),
                (None, false) => {}
            }
        }
        // 收件账号来自这条消息的原始 envelope。仅平台的 at 段表明提及关系。
        if !is_notice && (envelope.actor.own_account.is_some() || !envelope.content.mentions.is_empty()) {
            let account = envelope.account.strip_prefix("qq:");
            let targets: Vec<_> = envelope.content.mentions.iter().map(|id| match id.as_str() {
                "all" => "群内全体成员（集体提醒）".to_owned(),
                id if Some(id) == account => format!("当前接收账号 QQ {id}（单独提醒）"),
                id => format!("其他成员 QQ {id}（单独提醒）"),
            }).collect();
            let mentions = if targets.is_empty() { "无".to_owned() } else { targets.join("、") };
            if !envelope.actor.platform_id.is_empty() {
                who.push_str(&format!(" · 发言人 QQ {}", envelope.actor.platform_id));
            }
            who.push_str(&format!(" · 本机收件账号 {} · 平台 @ 提醒对象：{mentions}", envelope.account));
        }
        if !is_notice && !envelope.message_id.is_empty() && envelope.reply_target.is_some() {
            who.push_str(&format!(" · message_id={}", envelope.message_id));
        }
        if !is_notice && let Some(id) = envelope.content.reply_to.as_deref().filter(|id| !id.is_empty()) {
            who.push_str(&format!(" · 引用原消息 reply_to_message_id={id}"));
        }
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
            format!("（附 {}）", kinds)
        };
        let text = if body.is_empty() {
            attachments.clone()
        } else {
            format!("{body}{attachments}")
        };
        match &envelope.reply_target {
            Some(target) => format!("[{who} · {}] {text}", target.label),
            None => format!("[{who}] {text}"),
        }
    }

    fn resolve_reply(&self, kind: &str, id: &str) -> Option<PublicationTarget> {
        let number = NapCatChannel::qq_number(id)?;
        let target = match kind {
            "group" => PublicationTarget::new(
                QQ_CHANNEL_ID,
                "group",
                number.to_string(),
                self.config.account_scope(),
            )
            .with_scope(None, Some(number.to_string())),
            "private" => PublicationTarget::new(
                QQ_CHANNEL_ID,
                "private",
                number.to_string(),
                self.config.account_scope(),
            )
            .with_scope(None, Some(number.to_string())),
            _ => return None,
        };
        Some(target)
    }

    fn describe(&self, target: &PublicationTarget, content: &str) -> Result<ChannelDispatch, ChannelError> {
        if target.channel != QQ_CHANNEL_ID {
            return Err(ChannelError::UnsupportedTarget {
                channel: target.channel.clone(),
                kind: target.kind.clone(),
            });
        }
        if target.tenant.is_some() {
            return Err(ChannelError::UnsupportedTarget {
                channel: target.channel.clone(),
                kind: target.kind.clone(),
            });
        }
        let scope = self.config.account_scope();
        if !target.account.is_empty() && target.account != scope {
            return Err(ChannelError::UnsupportedTarget {
                channel: target.channel.clone(),
                kind: target.kind.clone(),
            });
        }
        let number = NapCatChannel::qq_number(&target.id).ok_or_else(|| {
            ChannelError::UnresolvedReply {
                channel: target.channel.clone(),
                id: target.id.clone(),
            }
        })?;
        let structured = target.schema_version == shenko_types::output::STRUCTURED_PUBLICATION_TARGET_VERSION;
        if structured && (target.account != scope || target.conversation.as_deref() != Some(&target.id)) {
            return Err(ChannelError::Rejected { channel: target.channel.clone(), detail: "引用目标与账号或会话不匹配".into() });
        }
        let attachments = target
            .image
            .iter()
            .map(|image| Self::outbound_image(image))
            .collect::<Result<Vec<_>, _>>()?;
        let outbound = crate::outbound::build_outbound(content, target);
        // 新工具总是使用段数组，正文中的 CQ 代码也只能作为 text 传输。
        let message = if structured { Value::Array(outbound.segments) } else { outbound.wire_message() };
        let (platform_action, params) = match target.kind.as_str() {
            "group" => ("send_group_msg", serde_json::json!({"group_id": number.to_string(), "message": message})),
            "private" => ("send_private_msg", serde_json::json!({"user_id": number.to_string(), "message": message})),
            other => return Err(ChannelError::UnsupportedTarget { channel: target.channel.clone(), kind: other.to_owned() }),
        };
        Ok(ChannelDispatch {
            channel: QQ_CHANNEL_ID.to_string(),
            action: ChannelAction::Send,
            platform_action: platform_action.to_string(),
            params,
            account: scope,
            tenant: None,
            conversation: target.conversation.clone(),
            attachments,
            contract_digest: if structured { Digest::blake3(b"shenko.qq/onebot11-send/2;scoped-get-msg;sealed-segments;no-blind-replay") } else { Digest::blake3(QQ_SEND_CONTRACT) },
            acceptance_predicate: "onebot_retcode_zero".to_string(),
            echo: None,
        })
    }

    fn dispatch(
        &self,
        dispatch: &ChannelDispatch,
        _content: &str,
    ) -> BoxFuture<'static, Result<ChannelReceipt, ChannelError>> {
        let channel = self.clone();
        let dispatch = dispatch.clone();
        Box::pin(async move {
            if dispatch.channel != QQ_CHANNEL_ID || dispatch.action != ChannelAction::Send {
                return Err(ChannelError::UnsupportedTarget {
                    channel: dispatch.channel.clone(),
                    kind: dispatch.platform_action.clone(),
                });
            }
            let echo = dispatch
                .echo
                .clone()
                .ok_or_else(|| ChannelError::Transport {
                    channel: dispatch.channel.clone(),
                    detail: "missing durable correlation token".to_string(),
                })?;
            let (kind, peer_key) = match dispatch.platform_action.as_str() {
                "send_group_msg" => ("group", "group_id"),
                "send_private_msg" => ("private", "user_id"),
                other => return Err(ChannelError::UnsupportedTarget { channel: dispatch.channel.clone(), kind: other.to_owned() }),
            };
            let reject = |detail| ChannelError::Rejected { channel: dispatch.channel.clone(), detail };
            let peer = dispatch.params[peer_key].as_str().and_then(NapCatChannel::qq_number)
                .ok_or_else(|| reject("缺少有效的目标会话".to_owned()))?;
            if dispatch.account != channel.config.account_scope() || dispatch.conversation.as_ref().is_some_and(|id| id != &peer.to_string()) {
                return Err(reject("冻结的账号或会话与 OneBot 目标不一致".to_owned()));
            }
            let mut params = dispatch.params;
            if let Some(segments) = params["message"].as_array() {
                for segment in segments.iter().filter(|segment| segment["type"] == "reply") {
                    let id = segment["data"]["id"].as_str().ok_or_else(|| reject("引用段缺少原消息 ID".to_owned()))?;
                    channel.verify_reference(kind, peer, id).await.map_err(|error| reject(format!("发送前无法核对原消息 {id}：{error}")))?;
                }
            }
            if let Some(attachment) = dispatch.attachments.first() {
                let file_value = if let Some(url) = attachment.locator.url.as_deref() {
                    url.to_owned()
                } else if attachment.locator.kind == "onebot_message_image" {
                    let msg_id = attachment
                        .locator
                        .params
                        .as_ref()
                        .and_then(|p| p["message_id"].as_str())
                        .ok_or_else(|| reject("转发图片缺少原消息 ID".to_owned()))?;
                    let envelope = channel
                        .verify_reference_envelope(kind, peer, msg_id)
                        .await
                        .map_err(|error| reject(format!("发送前无法核对带图消息 {msg_id}：{error}")))?;
                    let original = envelope
                        .attachments
                        .iter()
                        .find(|item| item.kind == "image")
                        .ok_or_else(|| reject(format!("message_id={msg_id} 的消息里没有图片，消息未发送")))?;
                    let resolved = crate::attachments::resolve(original, &channel.config, &channel.client)
                        .await
                        .map_err(|error| reject(format!("无法取回原消息图片：{error}")))?;
                    format!(
                        "base64://{}",
                        base64::engine::general_purpose::STANDARD.encode(&resolved.bytes)
                    )
                } else if let Some(path) = attachment.locator.path.as_deref() {
                    let bytes = tokio::fs::read(path)
                        .await
                        .map_err(|error| reject(format!("无法读取准备好的图片副本：{error}")))?;
                    format!(
                        "base64://{}",
                        base64::engine::general_purpose::STANDARD.encode(&bytes)
                    )
                } else {
                    return Err(reject("图片附件缺少可用位置，消息未发送".to_owned()));
                };
                let image_segment = serde_json::json!({"type": "image", "data": {"file": file_value}});
                match params.get_mut("message") {
                    Some(Value::Array(segments)) => segments.push(image_segment),
                    Some(Value::String(text)) => {
                        let mut segments = Vec::new();
                        if !text.is_empty() {
                            segments.push(serde_json::json!({"type": "text", "data": {"text": text.clone()}}));
                        }
                        segments.push(image_segment);
                        params["message"] = Value::Array(segments);
                    }
                    _ => params["message"] = Value::Array(vec![image_segment]),
                }
            }
            let receipt = channel.client.send_action_with_echo(&dispatch.platform_action, params, echo).await;
            match receipt {
                Ok(receipt) => {
                    // The plugin judges acceptance with its own predicate
                    // (`onebot_retcode_zero`); the core records this verdict
                    // and never re-derives it from the status word.
                    let accepted = receipt.is_success();
                    Ok(ChannelReceipt {
                        status: receipt.status.clone(),
                        retcode: receipt.retcode,
                        accepted,
                        provider_message_id: receipt
                            .data
                            .get("message_id")
                            .and_then(platform_id),
                        detail: None,
                        raw: serde_json::to_value(&receipt).unwrap_or(Value::Null),
                        observed_at: chrono::Utc::now(),
                    })
                }
                Err(SendError::Disconnected) => Err(ChannelError::Transport {
                    channel: dispatch.channel.clone(),
                    detail: "connector is not connected".to_string(),
                }),
                Err(SendError::Unknown(detail)) => Err(ChannelError::Unknown {
                    channel: dispatch.channel.clone(),
                    detail,
                    response: None,
                }),
            }
        })
    }

    fn resolve_attachment(
        &self,
        attachment: &ChannelAttachment,
    ) -> BoxFuture<'static, Result<ResolvedAttachment, AttachmentError>> {
        let attachment = attachment.clone();
        let config = Arc::clone(&self.config);
        let client = Arc::clone(&self.client);
        Box::pin(async move {
            // The connector is the installed account: its own media actions and
            // the configured media root are the real mechanisms. Sealing the
            // bytes into the content-addressed store belongs to the caller that
            // owns the Store, so the plugin never needs one.
            crate::attachments::resolve(&attachment, &config, &client).await
        })
    }
}

/// The platform id of a JSON value, as an opaque string.
///
/// OneBot ids may exceed the signed 64-bit range; the exact decimal text is
/// kept and never converted to a signed number.
pub(crate) fn platform_id(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// A registry containing exactly the QQ channel.
pub fn qq_registry(config: NapCatConfig, client: Arc<NapCatClient>) -> ChannelRegistry {
    let mut registry = ChannelRegistry::new();
    registry
        .register(Arc::new(NapCatChannel::new(config, client)))
        .expect("qq channel descriptor validates");
    registry
}

/// A registry with the QQ channel bound to an isolated on-disk connector.
///
/// Tests and non-canonical embedders use this; the subject runtime uses
/// `qq_registry` with its configured endpoint and the canonical ingress spool
/// in its data directory. The isolated spool is still a real file — reception
/// never degrades to memory.
pub fn qq_test_registry() -> ChannelRegistry {
    let config = NapCatConfig {
        bot_qq: 10000,
        ..Default::default()
    };
    let (client, _events, _actions) = NapCatClient::open_isolated(config.clone())
        .expect("isolated napcat connector opens");
    qq_registry(config, Arc::new(client))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use serde_json::json;

    fn channel(config: NapCatConfig) -> NapCatChannel {
        let (client, _events, _actions) =
            NapCatClient::open_isolated(config.clone()).expect("isolated connector opens");
        NapCatChannel::new(config, Arc::new(client))
    }

    fn group_config() -> NapCatConfig {
        NapCatConfig {
            bot_qq: 10000,
            // The owner names the administrator explicitly; group roles and
            // familiarity never grant administration.
            admin_qq: vec![20002],
            ..Default::default()
        }
    }

    /// A message the account itself sent (from another client) is attributed to
    /// the account, keeps the same conversation identity as the peer's side,
    /// and never becomes a person's line in the staged text.
    #[test]
    fn own_sent_messages_are_the_accounts_own_line() -> anyhow::Result<()> {
        let plugin = channel(group_config());
        let group = json!({
            "post_type": "message_sent",
            "message_type": "group",
            "group_id": 7,
            "user_id": 10000,
            "self_id": 10000,
            "message_id": 900,
            "sender": {"user_id": 10000, "nickname": "深刻", "card": ""},
            "message": [{"type": "text", "data": {"text": "我先看一下"}}]
        });
        let envelope = plugin.classify(QQ_SOURCE, &group).expect("own group message classifies");
        assert_eq!(envelope.provider, QQ_CHANNEL_ID);
        assert_eq!(envelope.account, "qq:10000");
        assert_eq!(envelope.conversation.as_deref(), Some("7"));
        assert_eq!(envelope.message_id, "900");
        assert_eq!(envelope.actor.platform_id, "10000");
        assert_eq!(envelope.actor.own_account, Some(true));
        assert_eq!(
            plugin.staged_text(&envelope),
            "[深刻（本账号发出） · 发言人 QQ 10000 · 本机收件账号 qq:10000 · 平台 @ 提醒对象：无 · message_id=900 · 群 7] 我先看一下"
        );
        // The recorded fact, not a current account-number comparison, owns
        // the projection even when no numeric sender id was available.
        let mut without_sender_id = envelope.clone();
        without_sender_id.actor.platform_id.clear();
        assert_eq!(plugin.staged_text(&without_sender_id), "[深刻（本账号发出） · 本机收件账号 qq:10000 · 平台 @ 提醒对象：无 · message_id=900 · 群 7] 我先看一下");
        let canonical = serde_json::to_value(&envelope)?;
        let replayed = plugin
            .classify(QQ_SOURCE, &canonical)
            .context("the canonical own-message envelope classifies")?;
        assert_eq!(replayed, envelope);
        // It is not administration: the account is not an owner-set admin.
        assert_eq!(envelope.actor.role_grant_ref, None);
        // The peer's own messages keep the original wording.
        let incoming = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 7,
            "user_id": 20001,
            "self_id": 10000,
            "message_id": 901,
            "sender": {"user_id": 20001, "nickname": "甲", "role": "owner"},
            "message": [{"type": "text", "data": {"text": "在吗"}}]
        });
        let envelope = plugin.classify(QQ_SOURCE, &incoming).unwrap();
        assert_eq!(envelope.actor.own_account, Some(false));
        assert_eq!(serde_json::to_value(&envelope)?["actor"]["own_account"], false);
        assert_eq!(plugin.staged_text(&envelope), "[甲 · 发言人 QQ 20001 · 本机收件账号 qq:10000 · 平台 @ 提醒对象：无 · message_id=901 · 群 7] 在吗");
        let mut misleading_sender_id = envelope.clone();
        misleading_sender_id.actor.platform_id = "10000".into();
        assert_eq!(plugin.staged_text(&misleading_sender_id), "[甲 · 发言人 QQ 10000 · 本机收件账号 qq:10000 · 平台 @ 提醒对象：无 · message_id=901 · 群 7] 在吗");
        // A platform group role is not an administrative grant either; only
        // the owner-configured admin list is.
        assert_eq!(envelope.actor.role_grant_ref, None);
        assert_eq!(envelope.actor.group_role.as_deref(), Some("owner"));
        let admin = json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": 20002,
            "self_id": 10000,
            "message_id": 902,
            "sender": {"user_id": 20002, "nickname": "管理员"},
            "message": [{"type": "text", "data": {"text": "改一下"}}]
        });
        let envelope = plugin.classify(QQ_SOURCE, &admin).unwrap();
        assert_eq!(
            envelope.actor.role_grant_ref.as_deref(),
            Some("qq-admin:20002")
        );
        Ok(())
    }

    /// Rich OneBot content keeps a readable rendering: a shared card, a
    /// mention, a face and a merged forward are not silently dropped from the
    /// message the model reads, and the structured segments survive.
    #[test]
    fn rich_segments_keep_readable_content() {
        let plugin = channel(group_config());
        let event = json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 7,
            "user_id": 20001,
            "self_id": 10000,
            "message_id": 910,
            "sender": {"user_id": 20001, "nickname": "甲"},
            "message": [
                {"type": "at", "data": {"qq": "10000"}},
                {"type": "text", "data": {"text": " 看这个 "}},
                {"type": "json", "data": {"data": "{\"prompt\":\"[分享]标题\",\"meta\":{\"title\":\"标题\"}}"}},
                {"type": "forward", "data": {"id": "fwd-1"}},
                {"type": "face", "data": {"id": "14"}},
                {"type": "share", "data": {"title": "一篇好文章", "url": "https://example.invalid/a"}}
            ]
        });
        let envelope = plugin.classify(QQ_SOURCE, &event).unwrap();
        assert_eq!(envelope.content.mentions, vec!["10000".to_string()]);
        let kinds: Vec<&str> = envelope
            .content
            .segments
            .iter()
            .map(|segment| segment.kind.as_str())
            .collect();
        assert_eq!(kinds, ["at", "text", "json", "forward", "face", "share"]);
        let text = plugin.staged_text(&envelope);
        assert!(text.contains("本机收件账号 qq:10000 · 平台 @ 提醒对象：当前接收账号 QQ 10000（单独提醒）"), "{text}");
        assert!(text.contains("@10000"), "{text}");
        for message in [json!("[CQ:at,qq=20002][CQ:at,qq=all] @10000"), json!([
            {"type":"at","data":{"qq":20002}}, {"type":"at","data":{"qq":"all"}},
            {"type":"text","data":{"text":" @10000"}}
        ])] {
            let mut mixed = event.clone();
            mixed["message"] = message;
            let envelope = plugin.classify(QQ_SOURCE, &mixed).unwrap();
            assert_eq!(envelope.content.mentions, ["20002", "all"]);
            assert_eq!(envelope.content.text, "@20002@all @10000");
            assert!(plugin.staged_text(&envelope).contains("本机收件账号 qq:10000 · 平台 @ 提醒对象：其他成员 QQ 20002（单独提醒）、群内全体成员（集体提醒）"));
            assert_eq!(envelope.actor.own_account, Some(false));
            if let Some(raw) = mixed["message"].as_str().map(str::to_owned) {
                mixed.as_object_mut().unwrap().remove("message");
                mixed["raw_message"] = json!(raw);
                let raw_only = plugin.classify(QQ_SOURCE, &mixed).unwrap();
                assert_eq!(raw_only.content, envelope.content);
            }
        }
        assert!(text.contains("[分享]标题"), "{text}");
        assert!(text.contains("[合并转发 fwd-1，未展开]"), "{text}");
        assert!(text.contains("[表情 14]"), "{text}");
        assert!(text.contains("一篇好文章"), "{text}");
        // The raw CQ-string form keeps media as attachments, as before.
        let cq = json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": 9,
            "self_id": 10000,
            "message_id": 911,
            "sender": {"user_id": 9, "nickname": "乙"},
            "message": "[CQ:image,file=cat.png]在吗"
        });
        let envelope = plugin.classify(QQ_SOURCE, &cq).unwrap();
        assert_eq!(envelope.attachments.len(), 1);
        assert_eq!(envelope.attachments[0].kind, "image");
        assert!(plugin.staged_text(&envelope).contains("在吗"));
    }

    #[test]
    fn reply_reference_keeps_sender_mention_and_message_ids_distinct() {
        let plugin = channel(group_config());
        let mut raw = json!({
            "post_type": "message", "message_type": "group", "group_id": 7,
            "user_id": 20001, "self_id": 10000, "message_id": 910,
            "sender": {"user_id": 20001, "nickname": "甲"},
            "raw_message": "[CQ:reply,id=-901][CQ:at,qq=20002] 看这个"
        });
        let cq = plugin.classify(QQ_SOURCE, &raw).unwrap();
        assert_eq!(cq.content.reply_to.as_deref(), Some("-901"));
        assert_eq!(cq.content.mentions, ["20002"]);
        assert_eq!(cq.content.text, "@20002 看这个");
        let staged = plugin.staged_text(&cq);
        assert!(staged.contains("发言人 QQ 20001"), "{staged}");
        assert!(staged.contains("平台 @ 提醒对象：其他成员 QQ 20002"), "{staged}");
        assert!(staged.contains("message_id=910 · 引用原消息 reply_to_message_id=-901"), "{staged}");
        for id in [json!(-901), json!("-901")] {
            raw["message"] = json!([
                {"type":"reply","data":{"id":id}}, {"type":"at","data":{"qq":20002}},
                {"type":"text","data":{"text":" 看这个"}}
            ]);
            assert_eq!(plugin.classify(QQ_SOURCE, &raw).unwrap().content, cq.content);
        }
        raw["message"] = json!([{"type":"reply","data":{"id":-901}}]);
        raw["raw_message"] = json!("[CQ:reply,id=-901]");
        let quote = plugin.classify(QQ_SOURCE, &raw).unwrap();
        assert!(quote.content.text.is_empty());
        assert!(quote.content.mentions.is_empty());
        assert_eq!(plugin.staged_text(&quote).matches("-901").count(), 1);
    }

    /// A reply is sent only after the connector has read the exact original
    /// message and confirmed that it belongs to the frozen account and audience.
    #[tokio::test]
    async fn reply_reference_is_checked_against_the_original_before_send() -> anyhow::Result<()> {
        use futures::{SinkExt as _, StreamExt as _};
        use std::time::Duration;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let config = NapCatConfig {
            ws_url: format!("ws://{}", listener.local_addr()?),
            bot_qq: 10000,
            reconnect_interval_ms: 50,
            ..Default::default()
        };
        let (client, _events, actions) = NapCatClient::new(config.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        let connector = tokio::spawn(NapCatClient::run_connection_loop(
            config.clone(),
            client.event_sender(),
            actions,
            client.pending_actions.clone(),
            client.spool.clone(),
            cancel.clone(),
        ));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let mut ws = tokio_tungstenite::accept_async(stream).await?;
            let mut observed = Vec::new();
            for expected in ["get_msg", "send_group_msg", "get_msg"] {
                let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) =
                    tokio::time::timeout(Duration::from_secs(5), ws.next()).await?
                else {
                    anyhow::bail!("missing OneBot action {expected}");
                };
                let request: Value = serde_json::from_str(&text)?;
                anyhow::ensure!(request["action"] == expected, "unexpected action: {request}");
                observed.push(request["action"].as_str().unwrap_or_default().to_owned());
                let echo = request["echo"].clone();
                let data = if expected == "get_msg" {
                    json!({
                        "self_id": 10000,
                        "message_type": "group",
                        "group_id": if observed.len() == 1 { 7 } else { 8 },
                        "user_id": 20001,
                        "message_id": 42,
                        "sender": {"user_id": 20001, "nickname": "甲"},
                        "message": "原件"
                    })
                } else {
                    json!({"message_id": 43})
                };
                ws.send(tokio_tungstenite::tungstenite::Message::Text(json!({
                    "status": "ok", "retcode": 0, "echo": echo, "data": data
                }).to_string().into())).await?;
            }
            anyhow::ensure!(
                tokio::time::timeout(Duration::from_millis(200), ws.next()).await.is_err(),
                "a rejected foreign original must not be followed by a send"
            );
            Ok::<_, anyhow::Error>(observed)
        });

        let plugin = NapCatChannel::new(config, Arc::new(client));
        let target = PublicationTarget::new(QQ_CHANNEL_ID, "group", "7", "qq:10000")
            .with_scope(None, Some("7".into()))
            .with_message_reference(Some("42".into()));
        let mut dispatch = plugin.describe(&target, "回应")?;
        dispatch.echo = Some("valid-reference".into());
        let receipt = plugin.dispatch(&dispatch, "回应").await?;
        anyhow::ensure!(receipt.accepted && receipt.provider_message_id.as_deref() == Some("43"));

        dispatch.echo = Some("foreign-reference".into());
        let error = plugin.dispatch(&dispatch, "回应").await.expect_err("foreign original is rejected");
        anyhow::ensure!(matches!(error, ChannelError::Rejected { .. }), "{error}");
        anyhow::ensure!(error.to_string().contains("发送前无法核对原消息 42"), "{error}");
        anyhow::ensure!(server.await?? == ["get_msg", "send_group_msg", "get_msg"]);
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), connector).await???;
        Ok(())
    }

    /// A private own message names its peer by `target_id`; without that field
    /// it is left unclassified instead of inventing a conversation.
    #[test]
    fn private_own_messages_need_an_explicit_peer() {
        let plugin = channel(group_config());
        let with_target = json!({
            "post_type": "message_sent",
            "message_type": "private",
            "user_id": 10000,
            "target_id": 20001,
            "self_id": 10000,
            "message_id": 903,
            "sender": {"user_id": 10000, "nickname": "深刻"},
            "message": "收到"
        });
        let envelope = plugin.classify(QQ_SOURCE, &with_target).unwrap();
        assert_eq!(envelope.conversation.as_deref(), Some("20001"));
        assert_eq!(
            plugin.resolve_reply("private", "20001").unwrap().id,
            "20001"
        );
        assert_eq!(
            plugin.staged_text(&envelope),
            "[深刻（本账号发出） · 发言人 QQ 10000 · 本机收件账号 qq:10000 · 平台 @ 提醒对象：无 · message_id=903 · 私聊 QQ 20001] 收到"
        );
        let mut missing = with_target.clone();
        missing.as_object_mut().unwrap().remove("target_id");
        assert!(plugin.classify(QQ_SOURCE, &missing).is_none());
    }
}
