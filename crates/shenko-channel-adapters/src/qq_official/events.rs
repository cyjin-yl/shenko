//! Classification of official QQ bot events.
//!
//! The platform pushes one gateway frame per event. The frame is
//! `{"id":…,"op":0,"d":{…},"s":42,"t":"EVENT_NAME"}`. The raw frame is the
//! evidence; the envelope is the classified view the subject works with.
//!
//! Every identity in this module is an OpenID that the platform issued for
//! THIS application. The numeric QQ number is not available to an official
//! bot, and the adapter never pretends otherwise: the model sees the OpenID
//! the platform reported.

use serde_json::{Value, json};

use crate::common::{ADAPTER_ENVELOPE_SCHEMA_VERSION, integer_field, text_field};
use shenko_types::channel::{
    AudienceShape, ChannelActor, ChannelAttachment, ChannelContent, ChannelEnvelope,
    ChannelReplyTarget, ChannelSegment,
};

use super::config::QqOfficialConfig;

/// The channel id of the official QQ bot connector.
pub const QQ_OFFICIAL_CHANNEL_ID: &str = "qq-official";

/// The `InboxEvent.source` label of this connector.
pub const QQ_OFFICIAL_SOURCE: &str = "qqofficial";

/// The transport identity domain of the official QQ gateway.
pub const QQ_OFFICIAL_TRANSPORT_IDENTITY_DOMAIN: &str = "qq_official_gateway_v2";

/// The event names this connector classifies.
pub const QQ_OFFICIAL_EVENTS: &[&str] = &[
    "C2C_MESSAGE_CREATE",
    "GROUP_AT_MESSAGE_CREATE",
    "GROUP_MESSAGE_CREATE",
    "AT_MESSAGE_CREATE",
    "DIRECT_MESSAGE_CREATE",
    "INTERACTION_CREATE",
];

/// The gateway interaction callback event (intent `INTERACTION`, 1<<26).
pub const QQ_OFFICIAL_EVENT_INTERACTION_CREATE: &str = "INTERACTION_CREATE";

/// The synthetic message-id prefix of a decoded interaction event.
///
/// An interaction is not a message, so its id can never be used as a passive
/// `msg_id`; the prefix keeps it from colliding with a platform message id
/// in the ingress ledger and tells the gateway not to record it as a reply
/// context.
pub const QQ_OFFICIAL_INTERACTION_ID_PREFIX: &str = "interaction:";

/// The reply audience kinds this connector serves.
pub const QQ_OFFICIAL_KIND_GROUP: &str = "qqo-group";
/// The reply audience kind of a single chat.
pub const QQ_OFFICIAL_KIND_PRIVATE: &str = "qqo-private";
/// The reply audience kind of a guild channel.
pub const QQ_OFFICIAL_KIND_CHANNEL: &str = "qqo-channel";

/// The reply kind that edits the bot's own last message in one conversation.
///
/// The platform edits a message by its id, and the bot may only edit its own
/// message. The subject therefore names the CONVERSATION, and the plugin
/// addresses the last message it sent there.
/// The label of the edit kind.
///
/// The official platform has NO message-edit endpoint (its API index offers
/// send, retract and media upload), so this kind is never offered: it is
/// named here so the capability table can prove that the kind the platform
/// cannot serve is absent.
pub const QQ_OFFICIAL_KIND_EDIT: &str = "qqo-edit";

/// The reply kind that retracts the bot's own last message in one
/// conversation.
pub const QQ_OFFICIAL_KIND_RETRACT: &str = "qqo-retract";

/// The management audience of a group: the id is the group OpenID.
///
/// These kinds are not replyable — they never appear in the reply kinds
/// and the send tool never offers them. They name the target of a channel
/// management operation, so the sealed intent and the receipt carry the
/// same audience the operation declared.
pub const QQ_OFFICIAL_KIND_GROUP_ADMIN: &str = "qqo-group-admin";

/// The management audience of a user: the id is the user OpenID.
pub const QQ_OFFICIAL_KIND_USER_ADMIN: &str = "qqo-user-admin";

/// The management audience of a join-approval strategy: the id is the
/// strategy id. A strategy operation that addresses the bot's own
/// application (the strategy list and the creation) carries the app id.
pub const QQ_OFFICIAL_KIND_STRATEGY_ADMIN: &str = "qqo-strategy-admin";

/// The classified view of one official QQ event.
///
/// `None` means the frame is not a message this connector owns; the frame
/// stays in the ingress ledger as raw bytes.
pub fn classify(config: &QqOfficialConfig, raw: &Value) -> Option<ChannelEnvelope> {
    // An envelope that was already normalized classifies to itself, so the
    // model projection is identical at admission and at replay.
    if raw.get("provider").and_then(Value::as_str) == Some(QQ_OFFICIAL_CHANNEL_ID)
        && raw.get("schema_version").and_then(Value::as_u64)
            == Some(u64::from(ADAPTER_ENVELOPE_SCHEMA_VERSION))
    {
        return serde_json::from_value::<ChannelEnvelope>(raw.clone()).ok();
    }
    let event = raw.get("t").and_then(Value::as_str)?;
    if !QQ_OFFICIAL_EVENTS.contains(&event) {
        return None;
    }
    if event == QQ_OFFICIAL_EVENT_INTERACTION_CREATE {
        return classify_interaction(config, raw);
    }
    let data = raw.get("d").cloned().unwrap_or(Value::Null);
    let author = data.get("author").cloned().unwrap_or(Value::Null);

    let platform_id = text_field(&author, "user_openid")
        .or_else(|| text_field(&author, "member_openid"))
        .or_else(|| text_field(&author, "id"))
        .unwrap_or_default();
    let display_name = text_field(&author, "username");
    let alias = text_field(&author, "member_nickname").filter(|card| Some(card) != display_name.as_ref());
    let group_role = text_field(&author, "member_role");

    let account = config.account_scope();
    let (conversation, reply_target) = match event {
        "C2C_MESSAGE_CREATE" | "DIRECT_MESSAGE_CREATE" => {
            let peer = platform_id.clone();
            (
                Some(peer.clone()),
                Some(ChannelReplyTarget {
                    kind: QQ_OFFICIAL_KIND_PRIVATE.to_string(),
                    id: peer.clone(),
                    label: format!("单聊 {platform_id}"),
                    account: account.clone(),
                    tenant: None,
                    conversation: Some(peer),
                    shape: Some(AudienceShape::OneToOne),
                }),
            )
        }
        "GROUP_AT_MESSAGE_CREATE" | "GROUP_MESSAGE_CREATE" => {
            let group = text_field(&data, "group_openid").unwrap_or_default();
            (
                Some(group.clone()),
                Some(ChannelReplyTarget {
                    kind: QQ_OFFICIAL_KIND_GROUP.to_string(),
                    id: group.clone(),
                    label: format!("群 {group}"),
                    account: account.clone(),
                    tenant: None,
                    conversation: Some(group),
                    shape: Some(AudienceShape::Group),
                }),
            )
        }
        "AT_MESSAGE_CREATE" => {
            let channel = text_field(&data, "channel_id").unwrap_or_default();
            (
                Some(channel.clone()),
                Some(ChannelReplyTarget {
                    kind: QQ_OFFICIAL_KIND_CHANNEL.to_string(),
                    id: channel.clone(),
                    label: format!("频道 {channel}"),
                    account: account.clone(),
                    tenant: None,
                    conversation: Some(channel),
                    shape: Some(AudienceShape::Group),
                }),
            )
        }
        _ => (None, None),
    };

    let mut text = text_field(&data, "content").unwrap_or_default();
    let mut mentions = Vec::new();
    let mut names = Vec::new();
    for mention in data.get("mentions").and_then(Value::as_array).into_iter().flatten() {
        let Some((target, name)) = mentioned(config, mention, &mut text) else { continue };
        if !mentions.contains(&target) {
            mentions.push(target);
            names.push(name);
        }
    }
    let segment = |kind: &str, text: String| ChannelSegment {
        kind: kind.to_string(),
        text: Some(text),
        attachment_id: None,
        url: None,
    };
    let mut segments: Vec<_> = quoted_text(&data).map(|quote| segment("quote", quote)).into_iter().collect();
    segments.extend(names.into_iter().map(|name| segment("mention", name)));
    let mut attachments = parse_attachments(&data);
    // The entire type-102 payload is forwarded, including text-only records.
    let body_kind = if integer_field(&data, "message_type") == Some(102) {
        attachments.extend(forwarded_images(&mut text));
        "merged_forward"
    } else {
        "text"
    };
    segments.push(segment(body_kind, text.clone()));
    if let Some(quoted) = data.get("msg_elements").and_then(|elements| elements.get(0)) {
        attachments.extend(parse_attachments(quoted).into_iter().filter(|item| item.kind == "image").map(|mut item| {
            item.attachment_id = format!("quote-{}", item.attachment_id);
            item.name = Some(format!("引用的图片 {}", item.name.unwrap_or_default()).trim_end().to_owned());
            item
        }));
    }
    for attachment in &attachments {
        segments.push(ChannelSegment {
            kind: attachment.kind.clone(),
            text: attachment.name.clone(),
            attachment_id: Some(attachment.attachment_id.clone()),
            url: attachment.locator.url.clone(),
        });
    }
    let scene = data.get("message_scene").cloned().unwrap_or(Value::Null);
    let reply_to = scene_ext(&scene, "ref_msg_idx");

    Some(ChannelEnvelope {
        schema_version: ADAPTER_ENVELOPE_SCHEMA_VERSION,
        provider: QQ_OFFICIAL_CHANNEL_ID.to_string(),
        account,
        tenant: None,
        transport_identity_domain: QQ_OFFICIAL_TRANSPORT_IDENTITY_DOMAIN.to_string(),
        conversation,
        thread: None,
        message_id: text_field(&data, "id").unwrap_or_default(),
        // Gateway s orders deliveries within a session. A redelivery may
        // change it without changing the platform message.
        // A tagged revision cannot collide with the old numeric gateway s
        // when a different message revision happens to equal that sequence.
        source_event_revision: integer_field(&data, "msg_seq").map(|seq| format!("msg_seq:{seq}")),
        occurred_at: text_field(&data, "timestamp")
            .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(&timestamp).ok())
            .map(|timestamp| timestamp.with_timezone(&chrono::Utc)),
        received_at: chrono::Utc::now(),
        actor: ChannelActor {
            platform_id: platform_id.clone(),
            display_name,
            alias,
            person_ref: None,
            role_grant_ref: config
                .is_admin(&platform_id)
                .then(|| format!("qq-official-admin:{platform_id}")),
            group_role,
            // The platform drops the bot's own messages before they reach here.
            own_account: Some(false),
        },
        content: ChannelContent {
            text,
            segments,
            mentions,
            reply_to,
        },
        reply_target,
        attachments,
        raw_ref: None,
    })
}

/// `INTERACTION_CREATE` 以 `d.id` 去重，平台原始帧仍由网关保存。
/// 保留结构化 resolved 的转义和类型，避免按钮文本换行看起来像另一个事件字段。
fn classify_interaction(config: &QqOfficialConfig, raw: &Value) -> Option<ChannelEnvelope> {
    let data = raw.get("d")?;
    let interaction_id = text_field(data, "id").unwrap_or_default();
    let scene = text_field(data, "scene");
    let chat_type = integer_field(data, "chat_type");
    let account = config.account_scope();
    let route = match (scene.as_deref(), chat_type) {
        (Some("group"), None | Some(1)) | (None, Some(1)) => Some((
            QQ_OFFICIAL_KIND_GROUP,
            "group_openid",
            "群",
            AudienceShape::Group,
        )),
        (Some("c2c"), None | Some(2)) | (None, Some(2)) => Some((
            QQ_OFFICIAL_KIND_PRIVATE,
            "user_openid",
            "单聊",
            AudienceShape::OneToOne,
        )),
        (Some("guild"), None | Some(0)) | (None, Some(0)) => Some((
            QQ_OFFICIAL_KIND_CHANNEL,
            "channel_id",
            "频道",
            AudienceShape::Group,
        )),
        _ => None,
    };
    let reply_target = route.and_then(|(kind, key, label, shape)| {
        let id = text_field(data, key).filter(|s| !s.is_empty())?;
        Some(ChannelReplyTarget {
            kind: kind.into(),
            label: format!("{label} {id}"),
            account: account.clone(),
            tenant: None,
            conversation: Some(id.clone()),
            id,
            shape: Some(shape),
        })
    });
    let conversation = reply_target.as_ref().map(|target| target.id.clone());
    let platform_id = text_field(data, "group_member_openid")
        .or_else(|| text_field(data, "user_openid"))
        .or_else(|| text_field(&data["data"]["resolved"], "user_id"))
        .unwrap_or_default();
    let mut fields = json!({"interaction_id":interaction_id});
    for key in [
        "type",
        "scene",
        "chat_type",
        "guild_id",
        "channel_id",
        "group_openid",
        "user_openid",
        "group_member_openid",
        "data",
        "version",
        "application_id",
    ] {
        if let Some(value) = data.get(key) {
            fields[key] = value.clone();
        }
    }
    let text = format!("INTERACTION_CREATE {fields}");
    let message_id = if interaction_id.is_empty() {
        String::new()
    } else {
        format!("{QQ_OFFICIAL_INTERACTION_ID_PREFIX}{interaction_id}")
    };
    Some(ChannelEnvelope {
        schema_version: ADAPTER_ENVELOPE_SCHEMA_VERSION,
        provider: QQ_OFFICIAL_CHANNEL_ID.to_string(),
        account,
        tenant: None,
        transport_identity_domain: QQ_OFFICIAL_TRANSPORT_IDENTITY_DOMAIN.to_string(),
        conversation,
        thread: None,
        message_id,
        source_event_revision: integer_field(data, "version")
            .map(|version| format!("interaction_version:{version}")),
        occurred_at: text_field(data, "timestamp")
            .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(&timestamp).ok())
            .map(|timestamp| timestamp.with_timezone(&chrono::Utc)),
        received_at: chrono::Utc::now(),
        actor: ChannelActor {
            platform_id: platform_id.clone(),
            display_name: None,
            alias: None,
            person_ref: None,
            role_grant_ref: config
                .is_admin(&platform_id)
                .then(|| format!("qq-official-admin:{platform_id}")),
            group_role: None,
            own_account: Some(false),
        },
        content: ChannelContent {
            text: text.clone(),
            segments: vec![ChannelSegment {
                kind: "interaction".to_string(),
                text: Some(fields.to_string()),
                attachment_id: None,
                url: None,
            }],
            mentions: Vec::new(),
            reply_to: None,
        },
        reply_target,
        attachments: Vec::new(),
        raw_ref: None,
    })
}

/// Whom one platform mention addresses, and the name to show. Its markup in
/// the text becomes that name.
///
/// The platform gives the bot another opaque id in every group and says with
/// `is_you` that the bot is meant. Such a mention is recorded under the
/// account the envelope names, so no reader has to guess whose id it is.
fn mentioned(config: &QqOfficialConfig, mention: &Value, text: &mut String) -> Option<(String, String)> {
    if mention.get("scope").and_then(Value::as_str) == Some("all") {
        return Some(("all".to_string(), "全体成员".to_string()));
    }
    let id = text_field(mention, "user_openid")
        .or_else(|| text_field(mention, "member_openid"))
        .or_else(|| text_field(mention, "id"))?;
    let name = text_field(mention, "username")
        .or_else(|| text_field(mention, "member_nickname"))
        .unwrap_or_else(|| id.clone());
    for markup in [format!("<@{id}>"), format!("<@!{id}>")] {
        *text = text.replace(&markup, &format!("@{name}"));
    }
    let own = mention.get("is_you").and_then(Value::as_bool) == Some(true);
    Some((if own { config.app_id.clone() } else { id }, name))
}

/// The platform's CDN for message media.
const MEDIA_CDN: &str = "https://multimedia.nt.qq.com.cn/";

/// The images of a merged forward (`message_type` 102).
///
/// The platform delivers a merged forward as one text in which every file is
/// a line `[附件1] 类型:图片 文件名:x.jpg … URL:https://…`. The signed
/// addresses leave the text, and the images become ordinary attachments.
/// Anybody can type such a line, so only the platform's own CDN counts.
fn forwarded_images(text: &mut String) -> Vec<ChannelAttachment> {
    let mut images = Vec::new();
    let lines: Vec<_> = text.lines().map(|line| {
        let Some((shown, url)) = line.split_once(" URL:").filter(|(shown, url)| {
            shown.trim_start().starts_with("[附件") && url.starts_with(MEDIA_CDN)
        }) else { return line.to_owned() };
        if shown.contains("类型:图片") {
            let name = shown.split_once("文件名:").and_then(|(_, rest)| rest.split_whitespace().next());
            images.push(json!({"content_type": "image", "filename": name, "url": url.trim()}));
        }
        shown.to_owned()
    }).collect();
    *text = lines.join("\n");
    parse_attachments(&json!({"attachments": images})).into_iter().map(|mut item| {
        item.attachment_id = format!("forward-{}", item.attachment_id);
        item.kind = "image".into();
        item.mime = None;
        item
    }).collect()
}

/// The longest quoted text shown with a message, in characters.
const QUOTE_CHARS: usize = 300;

/// What the message quotes, as the platform delivered it with the message.
fn quoted_text(data: &Value) -> Option<String> {
    let quoted = data.get("msg_elements")?.get(0)?;
    let text = text_field(quoted, "content").or_else(|| {
        let names: Vec<_> = parse_attachments(quoted).into_iter()
            .map(|attachment| attachment.name.unwrap_or(attachment.kind)).collect();
        (!names.is_empty()).then(|| format!("附 {}", names.join("、")))
    })?;
    let mut shown: String = text.chars().take(QUOTE_CHARS).collect();
    if shown.len() < text.len() {
        shown.push_str("…（后文省略）");
    }
    Some(shown)
}

/// Read one `key=value` entry of the platform's message scene extensions.
pub fn scene_ext(scene: &Value, key: &str) -> Option<String> {
    let entries = scene.get("ext")?.as_array()?;
    entries.iter().find_map(|entry| {
        let entry = entry.as_str()?;
        let (name, value) = entry.split_once('=')?;
        (name == key && !value.is_empty()).then(|| value.to_string())
    })
}

/// The attachments of one official QQ event.
///
/// The platform publishes a temporary download URL per attachment. The bytes
/// do not travel with the message: the locator names the platform host, so a
/// media worker can fetch them through the controlled attachment handle.
pub fn parse_attachments(data: &Value) -> Vec<ChannelAttachment> {
    let Some(entries) = data.get("attachments").and_then(Value::as_array) else {
        return vec![];
    };
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let content_type = text_field(entry, "content_type").unwrap_or_default();
            let kind = attachment_kind(&content_type);
            ChannelAttachment {
                attachment_id: format!("qq-{index}"),
                kind,
                name: text_field(entry, "filename"),
                mime: (!content_type.is_empty()).then_some(content_type),
                bytes: integer_field(entry, "size").and_then(|size| u64::try_from(size).ok()),
                hash: None,
                locator: shenko_types::channel::AttachmentLocator {
                    kind: "url".to_string(),
                    host: Some("qq-platform".to_string()),
                    path: None,
                    url: text_field(entry, "url"),
                    // The platform's own temporary URL is the whole fetch
                    // descriptor: the CDN needs no second fact from the
                    // message, so nothing is captured here.
                    params: None,
                },
                object: None,
                perceived: Vec::new(),
                expires_at: None,
            }
        })
        .collect()
}

/// The attachment kind of a platform content type.
fn attachment_kind(content_type: &str) -> String {
    if content_type.starts_with("image/") {
        "image".to_string()
    } else if content_type.starts_with("video/") {
        "video".to_string()
    } else if content_type.starts_with("audio/") || content_type == "voice" {
        "voice".to_string()
    } else {
        "file".to_string()
    }
}
