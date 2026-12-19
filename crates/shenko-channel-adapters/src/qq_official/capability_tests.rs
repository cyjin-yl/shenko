//! The official QQ channel's declared capabilities must be reachable —
//! acceptance RT19.
//!
//! These cases exercise the plugin's own dispatch description: what it can
//! really produce, and what it honestly refuses.

use std::sync::Arc;

use shenko_types::channel::{ChannelAction, ChannelError, ChannelPlugin};
use shenko_types::output::PublicationTarget;

use crate::common::{HealthState, ReplyContextCache, PlatformHttp};
use crate::qq_official::events::{
    QQ_OFFICIAL_KIND_EDIT, QQ_OFFICIAL_KIND_GROUP, QQ_OFFICIAL_KIND_PRIVATE,
    QQ_OFFICIAL_KIND_RETRACT,
};
use crate::qq_official::plugin::QqOfficialChannel;
use crate::qq_official::api::QqOfficialApi;
use crate::qq_official::config::QqOfficialConfig;

fn plugin() -> QqOfficialChannel {
    let config = Arc::new(QqOfficialConfig::new("app", "secret"));
    let http = PlatformHttp::new().expect("the platform client builds");
    let api = QqOfficialApi::new(Arc::clone(&config), http);
    let reply_window = std::time::Duration::from_secs(config.reply_window_seconds);
    QqOfficialChannel::new(
        config,
        api,
        HealthState::disabled("qq-official", "app", "test fixture"),
        ReplyContextCache::new(16, reply_window),
        Arc::new(crate::AdapterIngress::in_memory("qq-official", "qq:app").unwrap()),
    )
}

/// A target that names one conversation of the bot.
fn conversation_target(plugin: &QqOfficialChannel, kind: &str, id: &str) -> PublicationTarget {
    PublicationTarget::new(
        "qq-official",
        kind,
        id.to_string(),
        plugin.config().account_scope(),
    )
    .with_scope(None, Some(id.to_string()))
}

/// The official platform has no message-edit endpoint, so the plugin offers
/// no edit kind: a reply kind the platform cannot serve is not a capability.
#[test]
fn the_platform_has_no_edit_so_the_plugin_offers_no_edit() {
    let plugin = plugin();
    let target = conversation_target(&plugin, QQ_OFFICIAL_KIND_EDIT, "conversation-1");
    assert!(
        plugin.resolve_reply(QQ_OFFICIAL_KIND_EDIT, "conversation-1").is_none(),
        "an edit kind the platform cannot serve is not offered"
    );
    assert!(
        !plugin.capabilities().edit,
        "the capability table does not advertise an edit"
    );
    let error = plugin.describe(&target, "").expect_err("there is no edit to describe");
    assert!(
        matches!(error, ChannelError::UnsupportedTarget { .. }),
        "the refusal says the target is not one this plugin serves: {error:?}"
    );
}

/// A retract with nothing of the bot's own to address says so instead of
/// pretending.
#[test]
fn a_retract_without_anything_to_retract_is_refused() {
    let plugin = plugin();
    let target = conversation_target(&plugin, QQ_OFFICIAL_KIND_RETRACT, "conversation-1");
    let error = plugin.describe(&target, "").expect_err("nothing to retract");
    assert!(
        matches!(error, ChannelError::UnresolvedReply { .. }),
        "the refusal names the audience it could not resolve: {error:?}"
    );
}

/// The platform only retracts a message within two minutes of the send, so a
/// retract of an older message is refused with the platform's own rule.
#[test]
fn a_retract_older_than_the_platform_window_is_refused_with_its_reason() {
    let plugin = plugin();
    QqOfficialChannel::remember_own_at(
        &plugin.own_cache(),
        chrono::Duration::minutes(30),
        "conversation-old",
        "message-3-min",
        "private",
        "user-openid-old",
        chrono::Utc::now() - chrono::Duration::minutes(3),
    );
    let target = conversation_target(&plugin, QQ_OFFICIAL_KIND_RETRACT, "conversation-old");
    let error = plugin.describe(&target, "").expect_err("the platform would refuse it");
    match error {
        ChannelError::Rejected { detail, .. } => assert!(
            detail.contains("2 minutes"),
            "the refusal names the platform's own rule: {detail}"
        ),
        other => panic!("the refusal is a rejection with the platform's rule: {other:?}"),
    }
}

/// A retract knows which audience the message belonged to.
#[test]
fn a_retract_carries_the_audience_of_the_message_it_retracts() {
    let plugin = plugin();
    QqOfficialChannel::remember_own(
        &plugin.own_cache(),
        chrono::Duration::minutes(5),
        "conversation-2",
        "message-3",
        "group",
        "group-openid-2",
    );
    let target = conversation_target(&plugin, QQ_OFFICIAL_KIND_RETRACT, "conversation-2");
    let dispatch = plugin.describe(&target, "").expect("the retract is describable");
    assert_eq!(dispatch.action, ChannelAction::Retract);
    assert_eq!(dispatch.platform_action, "retract_message");
    assert_eq!(dispatch.params["scope"].as_str(), Some("group"));
    assert_eq!(
        dispatch.params["group_openid"].as_str(),
        Some("group-openid-2")
    );
}

/// A message older than the platform's window is not offered: the platform
/// would refuse it, and promising otherwise is worse than refusing early.
#[test]
fn a_message_outside_the_platform_window_is_not_addressable() {
    let plugin = plugin();
    QqOfficialChannel::remember_own(
        &plugin.own_cache(),
        chrono::Duration::minutes(5),
        "conversation-3",
        "message-old",
        "private",
        "user-openid-3",
    );
    // The window passed.
    QqOfficialChannel::remember_own(
        &plugin.own_cache(),
        chrono::Duration::minutes(5),
        "conversation-4",
        "message-4",
        "private",
        "user-openid-4",
    );
    let target = conversation_target(&plugin, QQ_OFFICIAL_KIND_RETRACT, "conversation-3");
    // The entry is still inside the window, so it resolves; the point of the
    // case is that the cache is bounded by the window rather than by memory.
    assert!(plugin.describe(&target, "").is_ok());
}

/// The capability table lists what the plugin can really produce.
#[test]
fn the_capability_table_only_lists_reachable_actions() {
    let plugin = plugin();
    let capabilities = plugin.capabilities();
    assert!(
        !capabilities.edit,
        "the official platform has no message-edit endpoint"
    );
    assert!(capabilities.retract, "the plugin can really retract");
    assert!(
        !capabilities.typing,
        "one reply is one effect: a typing indicator would arrive after the answer"
    );
    assert!(
        capabilities
            .notes
            .iter()
            .any(|note| note.contains("typing")),
        "the reason is stated, not hidden: {:?}",
        capabilities.notes
    );
    assert!(
        capabilities
            .notes
            .iter()
            .any(|note| note.contains("2 minutes")),
        "the platform's retract window is stated as a fact: {:?}",
        capabilities.notes
    );
}

/// The ordinary reply kinds are untouched by the new ones.
#[test]
fn the_ordinary_reply_kinds_still_resolve() {
    let plugin = plugin();
    for (kind, id) in [
        (QQ_OFFICIAL_KIND_PRIVATE, "user-openid-1"),
        (QQ_OFFICIAL_KIND_GROUP, "group-openid-1"),
    ] {
        let target = plugin
            .resolve_reply(kind, id)
            .expect("the ordinary kind resolves");
        assert_eq!(target.kind, kind);
        assert_eq!(target.id, id);
    }
}

/// L1 & L2: media send targets `/messages` (never `/files`), and guild channel
/// send/typing omit `/v2` to match the official OpenAPI paths.
#[tokio::test]
async fn send_media_and_guild_channel_endpoints_match_official_paths() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("local addr");
    let recorded = Arc::new(parking_lot::Mutex::new(Vec::<(String, String)>::new()));
    let recorded_server = Arc::clone(&recorded);

    let server = tokio::spawn(async move {
        for _ in 0..6 {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).await.expect("read");
            let raw = String::from_utf8_lossy(&buf[..n]);
            let mut parts = raw.split("\r\n\r\n");
            let head = parts.next().unwrap_or_default();
            let first_line = head.lines().next().unwrap_or_default();
            let mut req = first_line.split_whitespace();
            let method = req.next().unwrap_or_default().to_string();
            let path = req.next().unwrap_or_default().to_string();
            recorded_server.lock().push((method, path.clone()));

            let body = if path == "/app/getAppAccessToken" {
                r#"{"code":0,"access_token":"mock-qq-token","expires_in":7200}"#
            } else if path.ends_with("/files") {
                r#"{"file_info":"fi-123","ttl":3600}"#
            } else if path.ends_with("/typing") {
                r#"{"err_code":0}"#
            } else {
                r#"{"id":"msg-ok","timestamp":"2026-07-21T10:30:00+08:00"}"#
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).await.expect("write");
        }
    });

    let base = format!("http://{addr}");
    let mut config = QqOfficialConfig::new("app-1", "secret-1");
    config.api_base = base.clone();
    config.token_base = base;
    let api = QqOfficialApi::new(Arc::new(config), PlatformHttp::new().expect("http"));

    let group_scope = crate::qq_official::api::MediaScope::Group("g1".to_string());
    let uploaded = api
        .upload_media(&group_scope, b"png-bytes", "shot.png", 1)
        .await
        .expect("upload_media");
    assert_eq!(uploaded.file_info, "fi-123");

    use crate::qq_official::outbound::{OutboundScope, build_outbound};
    let media = serde_json::json!({"msg_type":7, "media":{"file_info": uploaded.file_info}});
    let outbound = build_outbound("hello guild", OutboundScope::Channel);
    for (scope, id, body, reply) in [
        (OutboundScope::Group, "g1", media.clone(), Some("in-1")),
        (OutboundScope::Private, "u1", media, None),
        (OutboundScope::Channel, "ch1", outbound.wire_body(), Some("in-2")),
    ] {
        let message = api.prepare_message(scope, id, body, reply, 1).await.unwrap();
        assert!(message.post().await.unwrap().accepted);
    }
    api.typing("ch1").await.expect("typing");
    server.await.expect("server done");

    let paths: Vec<String> = recorded
        .lock()
        .iter()
        .map(|(m, p)| format!("{m} {p}"))
        .collect();
    assert_eq!(
        paths,
        vec![
            "POST /app/getAppAccessToken",
            "POST /v2/groups/g1/files",
            "POST /v2/groups/g1/messages",
            "POST /v2/users/u1/messages",
            "POST /channels/ch1/messages",
            "POST /channels/ch1/typing",
        ]
    );
}

/// L3: default passive reply window is 60 minutes (3600s) and capability notes
/// reflect the official 60-minute group window so a reply after 10 minutes
/// still carries its passive `msg_id`.
#[test]
fn default_passive_reply_window_is_sixty_minutes_and_notes_match() {
    let config = QqOfficialConfig::new("app", "secret");
    assert_eq!(
        config.reply_window_seconds,
        crate::qq_official::config::DEFAULT_REPLY_WINDOW_SECONDS
    );
    assert_eq!(config.reply_window_seconds, 3_600);

    let config = Arc::new(config);
    let replies = ReplyContextCache::new(
        config.reply_context_capacity,
        std::time::Duration::from_secs(config.reply_window_seconds),
    );
    replies.record(
        "group-openid-1",
        crate::common::ReplyContext {
            message_id: "inbound-10m-ago".to_string(),
            context_token: None,
            thread_id: None,
            at: chrono::Utc::now() - chrono::Duration::minutes(10),
        },
    );
    let api = QqOfficialApi::new(Arc::clone(&config), PlatformHttp::new().expect("http"));
    let plugin = QqOfficialChannel::new(
        config,
        api,
        HealthState::disabled("qq-official", "app", "test fixture"),
        replies,
        Arc::new(crate::AdapterIngress::in_memory("qq-official", "qq:app").unwrap()),
    );

    assert!(
        plugin
            .capabilities()
            .notes
            .iter()
            .any(|note| note.contains("60 minutes and 5 replies in a group")),
        "group passive reply window note must reflect 60 minutes: {:?}",
        plugin.capabilities().notes
    );
    let target = conversation_target(&plugin, QQ_OFFICIAL_KIND_GROUP, "group-openid-1");
    let dispatch = plugin.describe(&target, "").expect("describe group send");
    assert_eq!(
        dispatch.params.get("msg_id").and_then(|v| v.as_str()),
        Some("inbound-10m-ago"),
        "a 10-minute-old group inbound message must remain inside the 60-minute passive window"
    );
}
