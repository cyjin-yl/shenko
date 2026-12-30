//! The WeChat iLink channel plugin.
//!
//! The plugin owns everything iLink-specific: the long-poll ingress, the CDN
//! media flow, the per-conversation context tokens and the acceptance verdict
//! of a send. The core only ever sees the normalized envelope and the opaque
//! target.
//!
//! The protocol's real boundary is narrower than a general chat platform and
//! this plugin does not pretend otherwise:
//!
//! * there is no edit endpoint and no retract endpoint;
//! * there is no typing indicator;
//! * a group send does not exist, so only a direct conversation is served;
//! * a reply must carry the conversation's own `context_token`, which the
//!   connector remembers per conversation instead of inventing, so there is
//!   no unsolicited delivery.
//!
//! Ordinary reachability is open; administration is a separate owner-set fact
//! (`config.admin_user_ids`), never derived from familiarity.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use shenko_types::channel::{
    AttachmentError, BoxFuture, ChannelAction, ChannelAttachment, ChannelDispatch, ChannelEnvelope,
    ChannelError, ChannelPlugin, ChannelReceipt, ChannelRegistry, ChannelRegistryError, ReplyKind,
    ResolvedAttachment,
};
use shenko_types::capabilities::ChannelCapabilities;
use shenko_types::object::Digest;
use shenko_types::output::PublicationTarget;

use crate::common::{ChannelHealth, HealthState, ReplyContextCache, staged_message, text_field};

use super::api::{ILinkApi, ILinkError, MediaKind};
use super::config::ILinkConfig;
use super::events::{ILINK_CHANNEL_ID, ILINK_KIND_DIRECT, ILINK_SOURCE, classify};
use super::media;

/// The platform action of a direct send.
pub const ACTION_SEND_DIRECT: &str = "ilink_send_message";

/// The contract digest of one iLink send.
///
/// It states the real boundary: the platform answers with `ret`, a human does
/// not read, and a lost answer is reconciled instead of repeated.
pub const ILINK_SEND_CONTRACT: &[u8] =
    b"shenko.ilink/ilink-bot-send/1;no-blind-replay;provider-ret-zero-not-read";

/// The reply audience kinds this plugin serves.
pub const ILINK_REPLY_KINDS: &[ReplyKind] = &[ReplyKind {
    tag: "ilink-direct",
    id_hint: "微信用户ID",
    audience: "微信用户ID",
}];

/// The WeChat iLink channel plugin.
pub struct ILinkChannel {
    config: Arc<ILinkConfig>,
    api: ILinkApi,
    health: HealthState,
    replies: ReplyContextCache,
}

impl ILinkChannel {
    /// Bind the plugin to one iLink account.
    pub fn new(
        config: Arc<ILinkConfig>,
        api: ILinkApi,
        health: HealthState,
        replies: ReplyContextCache,
    ) -> Self {
        Self {
            config,
            api,
            health,
            replies,
        }
    }

    /// The configuration this plugin serves.
    pub fn config(&self) -> &ILinkConfig {
        &self.config
    }

    /// The API client this plugin dispatches through.
    pub fn api(&self) -> &ILinkApi {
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

/// The source labels of the iLink plugin.
fn owned_sources() -> Vec<String> {
    vec![ILINK_SOURCE.to_string()]
}

impl ChannelPlugin for ILinkChannel {
    fn channel_id(&self) -> &str {
        ILINK_CHANNEL_ID
    }

    fn account_scope(&self) -> String {
        self.config.account_scope()
    }

    /// What the iLink protocol can really do for this bot.
    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities {
            direct: true,
            group: false,
            thread: false,
            guild_channel: false,
            rich_text: false,
            message_reference: false,
            send_image: false,
            mention_all: false,
            attachments: true,
            edit: false,
            retract: false,
            typing: false,
            // A send must carry the conversation's own `context_token`, and
            // that token only ever comes from an inbound message inside the
            // reply window: `describe` refuses a target whose inbound
            // context was never seen, so this connector produces no
            // unsolicited delivery at all. The capability table lists what
            // `describe` can really produce, so proactive is not
            // advertised (RT19).
            proactive: false,
            administration: false,
            notes: vec![
                "text items carry plain text, with Markdown formatting converted for display".to_string(),
                "the protocol has no edit endpoint and no retract endpoint".to_string(),
                "the protocol has no typing indicator".to_string(),
                "a group send does not exist; only a direct conversation is served".to_string(),
                "a reply must carry the conversation's own context_token".to_string(),
                "a send needs the conversation's own context_token from an inbound message inside the reply window, so this connector delivers nothing unsolicited: a target whose inbound context was never seen is refused instead of armed".to_string(),
                "media is stored on the provider CDN encrypted with AES-128-ECB".to_string(),
            ],
        }
    }

    fn sources(&self) -> &[String] {
        static SOURCES: std::sync::LazyLock<Vec<String>> =
            std::sync::LazyLock::new(owned_sources);
        &SOURCES
    }

    fn kinds(&self) -> &[ReplyKind] {
        ILINK_REPLY_KINDS
    }

    fn prompt_names(&self) -> &str {
        "微信用户ID"
    }

    fn classify(&self, source: &str, raw: &Value) -> Option<ChannelEnvelope> {
        if source != ILINK_SOURCE {
            return None;
        }
        classify(&self.config, raw)
    }

    fn staged_text(&self, envelope: &ChannelEnvelope) -> String {
        staged_message(envelope, None)
    }

    fn resolve_reply(&self, kind: &str, id: &str) -> Option<PublicationTarget> {
        if id.is_empty() {
            return None;
        }
        let scope = self.config.account_scope();
        if kind != ILINK_KIND_DIRECT {
            return None;
        }
        Some(
            PublicationTarget::new(ILINK_CHANNEL_ID, ILINK_KIND_DIRECT, id, scope)
                .with_scope(None, Some(id.to_string())),
        )
    }

    fn describe(&self, target: &PublicationTarget, _content: &str) -> Result<ChannelDispatch, ChannelError> {
        if target.channel != ILINK_CHANNEL_ID {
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
        if target.id.is_empty() {
            return Err(ChannelError::UnresolvedReply {
                channel: target.channel.clone(),
                id: target.id.clone(),
            });
        }
        if target.kind != ILINK_KIND_DIRECT {
            return Err(ChannelError::UnsupportedTarget {
                channel: target.channel.clone(),
                kind: target.kind.clone(),
            });
        }
        // A reply must carry the conversation's own context token; the
        // connector remembers it from the inbound message instead of
        // inventing one.
        let conversation = target
            .conversation
            .clone()
            .unwrap_or_else(|| target.id.clone());
        // The protocol requires the conversation's own context token, so a
        // target whose inbound context was never seen — or has already left
        // the reply window — cannot be described at all. The plugin refuses
        // here instead of arming an operation and asking the provider for a
        // request it must reject; the refusal is typed and durable.
        // No send exists without an inbound message, so the capability
        // table declares no unsolicited delivery.
        let Some(context_token) = self
            .replies
            .get(&conversation)
            .and_then(|context| context.context_token)
        else {
            return Err(ChannelError::UnresolvedReply {
                channel: target.channel.clone(),
                id: target.id.clone(),
            });
        };
        let mut params = json!({ "to_user_id": target.id.clone() });
        params["context_token"] = Value::String(context_token);
        // A client id the provider can use to deduplicate one send.
        params["client_id"] = Value::String(new_client_id());
        Ok(ChannelDispatch {
            channel: ILINK_CHANNEL_ID.to_string(),
            action: ChannelAction::Send,
            platform_action: ACTION_SEND_DIRECT.to_string(),
            params,
            account: scope,
            tenant: None,
            conversation: Some(conversation),
            attachments: vec![],
            contract_digest: Digest::blake3(ILINK_SEND_CONTRACT),
            acceptance_predicate: "ilink_ret_zero".to_string(),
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
        Box::pin(async move {
            if dispatch.channel != ILINK_CHANNEL_ID {
                return Err(ChannelError::UnsupportedTarget {
                    channel: dispatch.channel.clone(),
                    kind: dispatch.platform_action.clone(),
                });
            }
            match dispatch.action {
                ChannelAction::Send => {
                    let to_user_id = dispatch
                        .params
                        .get("to_user_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let context_token = dispatch
                        .params
                        .get("context_token")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let client_id = dispatch
                        .params
                        .get("client_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(new_client_id);
                    let answer = if let Some(attachment) = dispatch.attachments.first() {
                        let kind = match attachment.kind.as_str() {
                            "image" => MediaKind::Image,
                            "video" => MediaKind::Video,
                            "voice" => MediaKind::Voice,
                            _ => MediaKind::File,
                        };
                        let bytes = crate::common::read_attachment_bytes(api.http(), attachment)
                            .await
                            .map_err(|detail| ChannelError::Rejected {
                                channel: dispatch.channel.clone(),
                                detail,
                            })?;
                        let uploaded = media::upload(&api, &to_user_id, kind, &bytes)
                            .await
                            .map_err(|error| map_api_error(&dispatch.channel, error))?;
                        let item = media_item(&attachment.kind, &uploaded, attachment);
                        api.send_item(&to_user_id, context_token.as_deref(), &client_id, &item).await
                    } else {
                        api.send_text(
                            &to_user_id,
                            context_token.as_deref(),
                            &client_id,
                            &content,
                        ).await
                    }.map_err(|error| map_api_error(&dispatch.channel, error))?;
                    answer.action_receipt(ILINK_CHANNEL_ID, "ret", |body| text_field(body, "message_id"))
                }
                other => Err(ChannelError::UnsupportedTarget {
                    channel: dispatch.channel.clone(),
                    kind: format!("{other:?}"),
                }),
            }
        })
    }

    /// Download and decrypt one CDN object with the message's own descriptor.
    ///
    /// The CDN keeps media encrypted, so the locator alone is not enough: the
    /// download parameter and the symmetric key were captured from the message
    /// the provider sent. Both are the provider's facts, never a location the
    /// model chose, and the resolved bytes are the provider's plaintext under
    /// the channel byte bound.
    fn resolve_attachment(
        &self,
        attachment: &ChannelAttachment,
    ) -> BoxFuture<'static, Result<ResolvedAttachment, AttachmentError>> {
        let attachment = attachment.clone();
        let api = self.api.clone();
        Box::pin(async move {
            let descriptor = attachment
                .locator
                .params
                .as_ref()
                .and_then(media::EncryptedMedia::from_value);
            let Some(descriptor) = descriptor else {
                return Err(AttachmentError::Refused {
                    attachment_id: attachment.attachment_id.clone(),
                    detail:
                        "the message carried no CDN download parameter with its symmetric key"
                            .to_string(),
                });
            };
            let bytes = media::download(&api, &descriptor, &attachment.attachment_id).await?;
            crate::common::resolved_from_media(&attachment, None, bytes)
        })
    }
}

/// The media item of one uploaded attachment, in the provider's own shape.
fn media_item(
    kind: &str,
    uploaded: &media::UploadedFile,
    attachment: &shenko_types::channel::ChannelAttachment,
) -> Value {
    let reference = uploaded.media.as_reference();
    match kind {
        "image" => json!({ "type": 2, "image_item": { "media": reference } }),
        "video" => json!({
            "type": 5,
            "video_item": { "media": reference, "video_size": uploaded.cipher_size as i64 },
        }),
        "voice" => json!({ "type": 3, "voice_item": { "media": reference } }),
        _ => json!({
            "type": 4,
            "file_item": {
                "media": reference,
                "file_name": attachment.name.clone().unwrap_or_else(|| "file".to_string()),
                "len": uploaded.raw_size.to_string(),
            },
        }),
    }
}

/// Map an API failure onto the channel error vocabulary.
pub fn map_api_error(channel: &str, error: ILinkError) -> ChannelError {
    match error {
        ILinkError::Rejected { message, .. } => ChannelError::Rejected {
            channel: channel.to_string(),
            detail: message,
        },
        ILinkError::Unknown(detail) => ChannelError::Unknown {
            channel: channel.to_string(),
            detail,
            response: None,
        },
        ILinkError::Incomplete(detail) => ChannelError::Transport {
            channel: channel.to_string(),
            detail,
        },
    }
}

/// Register the iLink plugin into a registry.
pub fn register(
    registry: &mut ChannelRegistry,
    plugin: Arc<ILinkChannel>,
) -> Result<(), ChannelRegistryError> {
    registry.register(plugin)
}

/// The reply kinds of the iLink plugin, for callers that build their own
/// registry.
pub fn reply_kinds() -> &'static [ReplyKind] {
    ILINK_REPLY_KINDS
}

/// A fresh client-generated request id.
fn new_client_id() -> String {
    media::random_bytes(8)
        .map(|bytes| hex::encode(bytes))
        .unwrap_or_else(|_| format!("{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)))
}

#[cfg(test)]
#[path = "capability_tests.rs"]
mod capability_tests;

#[cfg(test)]
#[path = "contract_tests.rs"]
mod contract_tests;
