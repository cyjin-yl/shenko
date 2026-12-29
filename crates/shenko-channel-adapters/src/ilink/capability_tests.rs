//! The WeChat iLink channel's declared capabilities must be reachable, and its
//! classification must not invent what the protocol does not send.
//!
//! These cases exercise the plugin's own dispatch description and the
//! classifier: what this protocol can really produce, what it honestly
//! refuses, and which provider facts survive into the normalized envelope.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use shenko_types::channel::{AudienceShape, ChannelAction, ChannelError, ChannelPlugin};
use shenko_types::output::PublicationTarget;

use crate::common::{HealthState, PlatformHttp, ReplyContext, ReplyContextCache};
use crate::ilink::api::ILinkApi;
use crate::ilink::config::ILinkConfig;
use crate::ilink::events::{ILINK_CHANNEL_ID, ILINK_KIND_DIRECT, classify, context_token};
use crate::ilink::plugin::{ACTION_SEND_DIRECT, ILinkChannel};

fn config() -> Arc<ILinkConfig> {
    let mut config = ILinkConfig::new("bot-token", "bot-1");
    config.admin_user_ids = vec!["wxid_admin".to_string()];
    Arc::new(config)
}

fn plugin() -> ILinkChannel {
    let config = config();
    let api = ILinkApi::new(
        Arc::clone(&config),
        PlatformHttp::new().expect("the platform client builds"),
    );
    ILinkChannel::new(
        config,
        api,
        HealthState::disabled("ilink", "bot-1", "test fixture"),
        ReplyContextCache::new(16, Duration::from_secs(1800)),
    )
}

/// A target that names one direct conversation of this bot.
fn direct_target(plugin: &ILinkChannel, id: &str) -> PublicationTarget {
    PublicationTarget::new(
        ILINK_CHANNEL_ID,
        ILINK_KIND_DIRECT,
        id.to_string(),
        plugin.account_scope(),
    )
    .with_scope(None, Some(id.to_string()))
}

/// One inbound user message in the provider's own shape.
fn user_message() -> Value {
    json!({
        "message_id": "m-1",
        "seq": 7,
        "from_user_id": "wxid_user",
        "to_user_id": "wxid_bot",
        "context_token": "ctx-1",
        "message_type": 1,
        "message_state": 2,
        "create_time_ms": 1_700_000_000_000i64,
        "group_id": "room-1",
        "item_list": [
            {"type": 1, "text_item": {"text": "你好"}},
            {"type": 2, "image_item": {
                "file_name": "a.jpg",
                "len": 12,
                "media": {"encrypt_query_param": "p=1", "full_url": "https://cdn/x"}
            }},
            {"type": 9, "unknown_item": {}}
        ]
    })
}

#[test]
fn the_capability_table_only_lists_reachable_actions() {
    let plugin = plugin();
    let capabilities = plugin.capabilities();
    assert!(capabilities.direct, "a direct conversation is served");
    assert!(
        !capabilities.group && !capabilities.thread && !capabilities.guild_channel,
        "the protocol exposes no group, thread or guild send"
    );
    assert!(
        !capabilities.edit && !capabilities.retract && !capabilities.typing,
        "the protocol has no edit, retract or typing endpoint"
    );
    assert!(
        !capabilities.proactive,
        "every send carries the conversation's own context token from an inbound message"
    );
    assert!(
        capabilities
            .notes
            .iter()
            .any(|note| note.contains("context_token")),
        "the reason is stated, not hidden: {:?}",
        capabilities.notes
    );
    assert!(
        capabilities.attachments,
        "media is served from the provider CDN"
    );
}

#[test]
fn the_plugin_advertises_only_the_direct_reply_audience() {
    let kinds = crate::ilink::plugin::reply_kinds();
    assert_eq!(kinds.len(), 1, "no group audience is advertised");
    assert_eq!(kinds[0].tag, ILINK_KIND_DIRECT);
}

#[test]
fn a_non_direct_reply_kind_never_resolves_to_a_target() {
    let plugin = plugin();
    assert!(
        plugin.resolve_reply("ilink-group", "room-1").is_none(),
        "the protocol has no group send, so no group target exists"
    );
    assert!(
        plugin.resolve_reply(ILINK_KIND_DIRECT, "").is_none(),
        "an empty id names no conversation"
    );
    let resolved = plugin
        .resolve_reply(ILINK_KIND_DIRECT, "wxid_user")
        .expect("a direct conversation resolves");
    assert_eq!(resolved.channel, ILINK_CHANNEL_ID);
    assert_eq!(resolved.kind, ILINK_KIND_DIRECT);
}

#[test]
fn a_group_target_is_refused_because_the_protocol_has_no_group_send() {
    let plugin = plugin();
    let target = PublicationTarget::new(
        ILINK_CHANNEL_ID,
        "ilink-group",
        "room-1".to_string(),
        plugin.account_scope(),
    );
    let error = plugin.describe(&target, "").expect_err("no group send exists");
    assert!(
        matches!(error, ChannelError::UnsupportedTarget { .. }),
        "the refusal names the unsupported target: {error:?}"
    );
}

#[test]
fn a_target_of_another_account_is_refused() {
    let plugin = plugin();
    let target = PublicationTarget::new(
        ILINK_CHANNEL_ID,
        ILINK_KIND_DIRECT,
        "wxid_user".to_string(),
        "ilink:other-bot",
    );
    let error = plugin
        .describe(&target, "")
        .expect_err("another account's conversation is not this connector's");
    assert!(
        matches!(error, ChannelError::UnsupportedTarget { .. }),
        "{error:?}"
    );
}

#[test]
fn a_reply_without_the_conversations_own_context_token_is_refused() {
    let plugin = plugin();
    let error = plugin
        .describe(&direct_target(&plugin, "wxid_user"), "")
        .expect_err("no inbound context was ever seen for this conversation");
    assert!(
        matches!(error, ChannelError::UnresolvedReply { .. }),
        "the refusal is typed instead of arming a request the provider must reject: {error:?}"
    );
}

#[test]
fn a_reply_carries_the_context_token_the_inbound_message_provided() {
    let plugin = plugin();
    plugin.replies().record(
        "wxid_user",
        ReplyContext {
            message_id: "m-1".to_string(),
            context_token: Some("ctx-1".to_string()),
            thread_id: None,
            at: chrono::Utc::now(),
        },
    );
    let dispatch = plugin
        .describe(&direct_target(&plugin, "wxid_user"), "")
        .expect("the remembered context describes the send");
    assert!(matches!(dispatch.action, ChannelAction::Send));
    assert_eq!(dispatch.platform_action, ACTION_SEND_DIRECT);
    assert_eq!(dispatch.params["to_user_id"], json!("wxid_user"));
    assert_eq!(
        dispatch.params["context_token"],
        json!("ctx-1"),
        "the conversation's own token travels with the send"
    );
    assert_eq!(dispatch.conversation.as_deref(), Some("wxid_user"));
}

#[test]
fn a_context_outside_the_reply_window_is_not_described() {
    let plugin = plugin();
    plugin.replies().record(
        "wxid_user",
        ReplyContext {
            message_id: "m-1".to_string(),
            context_token: Some("ctx-1".to_string()),
            thread_id: None,
            at: chrono::Utc::now() - chrono::Duration::seconds(3600),
        },
    );
    let error = plugin
        .describe(&direct_target(&plugin, "wxid_user"), "")
        .expect_err("the reply window closed");
    assert!(
        matches!(error, ChannelError::UnresolvedReply { .. }),
        "{error:?}"
    );
}

#[test]
fn an_inbound_user_message_classifies_with_its_own_identity_and_context() {
    let raw = user_message();
    let envelope = classify(&config(), &raw).expect("a user message is owned by this connector");
    assert_eq!(envelope.provider, ILINK_CHANNEL_ID);
    assert_eq!(envelope.message_id, "m-1");
    assert_eq!(envelope.conversation.as_deref(), Some("wxid_user"));
    assert_eq!(
        envelope.thread.as_deref(),
        Some("room-1"),
        "the provider's group id survives as the thread fact"
    );
    assert_eq!(envelope.source_event_revision.as_deref(), Some("7"));
    let target = envelope.reply_target.expect("a direct reply target");
    assert_eq!(target.kind, ILINK_KIND_DIRECT);
    assert_eq!(target.id, "wxid_user");
    assert!(
        matches!(target.shape, Some(AudienceShape::OneToOne)),
        "no group audience is advertised: {:?}",
        target.shape
    );
    assert_eq!(envelope.content.text, "你好");
    assert_eq!(
        envelope.content.segments.len(),
        2,
        "an unknown item type is not invented as content"
    );
    assert_eq!(envelope.attachments.len(), 1);
    assert_eq!(envelope.attachments[0].kind, "image");
    assert_eq!(envelope.attachments[0].name.as_deref(), Some("a.jpg"));
    assert_eq!(envelope.attachments[0].bytes, Some(12));
    assert_eq!(
        envelope.attachments[0].locator.path.as_deref(),
        Some("p=1"),
        "the provider's own download parameter is captured verbatim"
    );
    assert_eq!(envelope.actor.platform_id, "wxid_user");
    assert_eq!(
        envelope.actor.own_account,
        Some(false),
        "type 1 is a user message, so attribution is established"
    );
    assert_eq!(
        envelope.actor.role_grant_ref, None,
        "an ordinary user is not an administrator"
    );
    assert_eq!(context_token(&raw).as_deref(), Some("ctx-1"));
}

#[test]
fn an_administrator_is_an_owner_set_fact_not_a_derived_one() {
    let mut raw = user_message();
    raw["from_user_id"] = json!("wxid_admin");
    let envelope = classify(&config(), &raw).expect("classified");
    assert_eq!(
        envelope.actor.role_grant_ref.as_deref(),
        Some("ilink-admin:wxid_admin"),
        "administration comes from the owner-set list, never from familiarity"
    );
    let ordinary = classify(&config(), &user_message()).expect("classified");
    assert_eq!(ordinary.actor.role_grant_ref, None);
}

#[test]
fn a_message_the_bot_itself_produced_is_not_an_inbound_event() {
    let mut raw = user_message();
    raw["message_type"] = json!(2);
    assert!(
        classify(&config(), &raw).is_none(),
        "the bot's own line is not an inbound event"
    );
}

#[test]
fn a_message_without_an_identity_is_not_owned() {
    let mut missing = user_message();
    let _ = missing
        .as_object_mut()
        .expect("object")
        .remove("message_id");
    assert!(classify(&config(), &missing).is_none());
    let mut empty = user_message();
    empty["message_id"] = json!("");
    assert!(classify(&config(), &empty).is_none());
}

#[test]
fn a_normalized_envelope_classifies_to_itself() {
    let envelope = classify(&config(), &user_message()).expect("classified");
    let again = classify(
        &config(),
        &serde_json::to_value(&envelope).expect("an envelope serializes"),
    )
    .expect("an already normalized envelope classifies to itself");
    assert_eq!(again.provider, envelope.provider);
    assert_eq!(again.message_id, envelope.message_id);
    assert_eq!(again.conversation, envelope.conversation);
}

#[test]
fn a_missing_or_empty_context_token_is_never_invented() {
    let mut missing = user_message();
    let _ = missing
        .as_object_mut()
        .expect("object")
        .remove("context_token");
    assert_eq!(context_token(&missing), None);
    let mut empty = user_message();
    empty["context_token"] = json!("");
    assert_eq!(context_token(&empty), None);
}

#[tokio::test]
async fn send_text_posts_one_readable_item_in_the_original_reply_context()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut cfg = ILinkConfig::new("fixture", "bot-1");
    cfg.base_url = format!("http://{}", listener.local_addr()?);
    let api = ILinkApi::new(Arc::new(cfg), PlatformHttp::new()?);
    let receive = async {
        let (stream, _) = listener.accept().await?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        assert!(line.starts_with("POST /ilink/bot/sendmessage "), "{line}");
        let mut length = None;
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 || line == "\r\n" {
                break;
            }
            if let Some((key, value)) = line.split_once(':')
                && key.eq_ignore_ascii_case("content-length")
            {
                length = Some(value.trim().parse::<usize>()?);
            }
        }
        let mut bytes = vec![0; length.ok_or("missing content length")?];
        reader.read_exact(&mut bytes).await?;
        reader
            .get_mut()
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n{\"ret\":0}",
            )
            .await?;
        Ok::<Value, Box<dyn std::error::Error>>(serde_json::from_slice(&bytes)?)
    };
    let send = api.send_text(
        "reader",
        Some("original-context"),
        "original-id",
        "**进度**\n```\n**a_b**\n```\n",
    );
    let (request, answer) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(receive, send)
    })
    .await?;
    answer?;
    let message = &request?["msg"];
    assert_eq!(message["to_user_id"], "reader");
    assert_eq!(message["context_token"], "original-context");
    assert_eq!(message["client_id"], "original-id");
    assert_eq!(
        message["item_list"],
        json!([{"type": 1, "text_item": {"text": "进度\n**a_b**\n"}}])
    );
    assert!(!plugin().capabilities().rich_text);
    Ok(())
}
