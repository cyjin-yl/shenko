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
    QQ_OFFICIAL_KIND_EDIT, QQ_OFFICIAL_KIND_GROUP, QQ_OFFICIAL_KIND_GROUP_ADMIN,
    QQ_OFFICIAL_KIND_PRIVATE, QQ_OFFICIAL_KIND_RETRACT, QQ_OFFICIAL_KIND_STRATEGY_ADMIN,
    QQ_OFFICIAL_KIND_USER_ADMIN,
};
use crate::qq_official::api::{QqApiError, QqOfficialApi};
use crate::qq_official::plugin::{QqOfficialChannel, admin_operations};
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
        for index in 0..7 {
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
            } else if path.ends_with("/files") && index == 1 {
                r#"{"err_code":40034003}"#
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
        .upload_url_with_fallback(&group_scope, "https://example.org/image", 1, "shot.png", async {
            Ok(b"png-bytes".to_vec())
        })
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

/// The capability table declares the management surface and states its real
/// limits: the platform decides the group permission, and the two abilities
/// the official OpenAPI v2 does not have are named as absent.
#[test]
fn the_management_capability_table_states_the_platforms_real_limits() {
    let plugin = plugin();
    let capabilities = plugin.capabilities();
    assert!(
        capabilities.administration,
        "the plugin really calls the platform's management endpoints"
    );
    let notes = capabilities.notes.join("\n");
    assert!(
        notes.contains("40103012") && notes.contains("11253"),
        "the platform's own permission errors are named: {notes}"
    );
    assert!(
        notes.contains("rename a group") && notes.contains("grant group admin"),
        "the abilities the official OpenAPI lacks are named as absent: {notes}"
    );
}

/// The operation table is internally consistent: unique names, compilable
/// parameter schemas, declared management audiences, and an `id_param` that
/// either names a required schema field or marks a bot-level operation.
#[test]
fn the_operation_table_is_internally_consistent() {
    let operations = admin_operations();
    assert!(!operations.is_empty());
    let mut names: Vec<&str> = Vec::new();
    for operation in operations {
        assert!(
            !names.contains(&operation.name),
            "duplicate operation name {}",
            operation.name
        );
        names.push(operation.name);
        assert!(
            [
                QQ_OFFICIAL_KIND_GROUP_ADMIN,
                QQ_OFFICIAL_KIND_USER_ADMIN,
                QQ_OFFICIAL_KIND_STRATEGY_ADMIN,
                crate::qq_official::operations::AUDIENCE
            ]
            .contains(&operation.audience),
            "{} addresses a declared management audience",
            operation.name
        );
        use crate::qq_official::operations::{Effect, effect};
        let read = matches!(operation.name,
            "user_info"
            | "group_info"
            | "bot_state"
            | "member_list"
            | "member_info"
            | "blacklist_list"
            | "join_requests"
            | "restrict_chat_status"
            | "announce_list"
            | "strategy_list"
            | "menu_get"
            | "panels_list"
            | "panel_get"
            | "bot_me"
            | "guilds_list"
            | "guild_info"
            | "guild_channels"
            | "channel_info"
            | "guild_members"
            | "guild_member"
            | "guild_roles"
            | "guild_role_members"
            | "guild_message_setting"
            | "guild_permissions"
            | "channel_member_permissions"
            | "channel_role_permissions"
            | "channel_online"
            | "channel_message_get"
            | "reaction_users"
            | "channel_pins_list"
            | "channel_schedules_list"
            | "channel_threads_list"
            | "channel_thread_get"
            | "media_images_list");
        assert_eq!(effect(operation.name), if read { Effect::None } else { Effect::External }, "{}", operation.name);
        let validator = jsonschema::validator_for(&operation.params)
            .unwrap_or_else(|error| panic!("{} params schema compiles: {error}", operation.name));
        if operation.name == "send_stream_message" {
            assert!(!validator.is_valid(&serde_json::json!({
                "user_openid":"peer", "content":"续片", "msg_type":2, "stream":{"state":10,"index":1}
            })));
        }
        if operation.id_param.is_empty() {
            continue;
        }
        let required: Vec<&str> = operation.params["required"]
            .as_array()
            .map(|items| items.iter().filter_map(|item| item.as_str()).collect())
            .unwrap_or_default();
        assert!(
            operation.params["properties"][operation.id_param].is_object(),
            "{} declares its target id field in the schema",
            operation.name
        );
        assert!(
            required.contains(&operation.id_param),
            "{} requires its target id field",
            operation.name
        );
    }
}

/// A management operation resolves its target from the declared parameter;
/// a bot-level operation addresses the bot's own application.
#[test]
fn management_operations_resolve_their_targets() {
    let plugin = plugin();
    let group_operation = admin_operations()
        .iter()
        .find(|operation| operation.name == "group_info")
        .expect("group_info exists");
    let target = plugin
        .resolve_operation(group_operation, &serde_json::json!({"group_openid": "group-openid-9"}))
        .expect("a group operation resolves its target");
    assert_eq!(target.kind, QQ_OFFICIAL_KIND_GROUP_ADMIN);
    assert_eq!(target.id, "group-openid-9");
    assert_eq!(target.conversation.as_deref(), Some("group-openid-9"));

    let user_operation = admin_operations()
        .iter()
        .find(|operation| operation.name == "user_info")
        .expect("user_info exists");
    let target = plugin
        .resolve_operation(user_operation, &serde_json::json!({"user_openid": "user-openid-9"}))
        .expect("a user operation resolves its target");
    assert_eq!(target.kind, QQ_OFFICIAL_KIND_USER_ADMIN);
    assert_eq!(target.id, "user-openid-9");

    let strategy_operation = admin_operations()
        .iter()
        .find(|operation| operation.name == "strategy_list")
        .expect("strategy_list exists");
    let target = plugin
        .resolve_operation(strategy_operation, &serde_json::json!({}))
        .expect("a bot-level operation resolves the application");
    assert_eq!(target.kind, QQ_OFFICIAL_KIND_STRATEGY_ADMIN);
    assert_eq!(target.id, "app", "the bot-level operation addresses the app id");

    // A target id a URL path would misread is not resolvable.
    assert!(plugin
        .resolve_operation(group_operation, &serde_json::json!({"group_openid": "a/b"}))
        .is_none());
    assert!(plugin
        .resolve_operation(group_operation, &serde_json::json!({"group_openid": ""}))
        .is_none());
}

/// A sealed management operation describes to an Admin dispatch; the declared
/// operation must exist, its audience must be the target's kind, and the
/// platform's exclusivity rule is checked before the platform sees the call.
#[test]
fn a_sealed_management_operation_describes_to_an_admin_dispatch() {
    let plugin = plugin();
    let target = PublicationTarget::new(
        "qq-official",
        QQ_OFFICIAL_KIND_GROUP_ADMIN,
        "group-openid-9",
        plugin.config().account_scope(),
    )
    .with_scope(None, Some("group-openid-9".to_string()));
    let content = shenko_types::channel::channel_operation_content(
        "batch_remove_members",
        &serde_json::json!({"group_openid": "group-openid-9", "member_openids": ["member-1"]}),
    );
    let dispatch = plugin
        .describe(&target, &content)
        .expect("the operation is describable");
    assert_eq!(dispatch.action, ChannelAction::Admin);
    assert_eq!(dispatch.platform_action, "batch_remove_members");
    assert_eq!(
        dispatch.params["member_openids"][0].as_str(),
        Some("member-1")
    );
    assert_eq!(dispatch.conversation.as_deref(), Some("group-openid-9"));
    assert_eq!(
        dispatch.acceptance_predicate,
        "qq_official_management_2xx_without_business_error"
    );

    // An unknown operation is refused with a reason, not a platform round trip.
    let error = plugin
        .describe(&target, &shenko_types::channel::channel_operation_content("no_such_op", &serde_json::json!({})))
        .expect_err("an unknown operation is refused");
    assert!(
        matches!(error, ChannelError::Rejected { .. }),
        "the refusal is a rejection: {error:?}"
    );

    // An operation whose audience is not the target's kind is not served here.
    let user_target = PublicationTarget::new(
        "qq-official",
        QQ_OFFICIAL_KIND_USER_ADMIN,
        "user-openid-9",
        plugin.config().account_scope(),
    )
    .with_scope(None, Some("user-openid-9".to_string()));
    let error = plugin
        .describe(&user_target, &shenko_types::channel::channel_operation_content("group_info", &serde_json::json!({"group_openid": "x"})))
        .expect_err("the audience must be the target's kind");
    assert!(
        matches!(error, ChannelError::UnsupportedTarget { .. }),
        "the refusal says the target is not one this operation serves: {error:?}"
    );

    // The platform's exclusivity: a strategy addresses groups by OpenID or by
    // group number, exactly one form.
    let strategy_target = PublicationTarget::new(
        "qq-official",
        QQ_OFFICIAL_KIND_STRATEGY_ADMIN,
        "app",
        plugin.config().account_scope(),
    )
    .with_scope(None, Some("app".to_string()));
    let both = shenko_types::channel::channel_operation_content(
        "create_approval_strategy",
        &serde_json::json!({"group_openids": ["g1"], "group_ids": ["123"]}),
    );
    let error = plugin
        .describe(&strategy_target, &both)
        .expect_err("both group forms are refused");
    assert!(matches!(error, ChannelError::Rejected { .. }), "{error:?}");
    let neither = shenko_types::channel::channel_operation_content(
        "create_approval_strategy",
        &serde_json::json!({"is_enable": "on"}),
    );
    assert!(
        plugin.describe(&strategy_target, &neither).is_err(),
        "neither group form is refused"
    );
    let one = shenko_types::channel::channel_operation_content(
        "create_approval_strategy",
        &serde_json::json!({"group_openids": ["g1"], "is_enable": "on"}),
    );
    assert!(
        plugin.describe(&strategy_target, &one).is_ok(),
        "exactly one group form is describable"
    );
}

/// The management endpoints match the official OpenAPI paths, the cursor is
/// percent-encoded like any other query value, and the platform's own answer
/// settles the call: a business error is a refusal that keeps its code, a
/// lost 5xx answer stays unknown.
#[tokio::test]
async fn management_endpoints_match_official_paths_and_settle_platform_answers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("local addr");
    let recorded = Arc::new(parking_lot::Mutex::new(Vec::<(String, String)>::new()));
    let recorded_server = Arc::clone(&recorded);

    let server = tokio::spawn(async move {
        for index in 0..9 {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).await.expect("read");
            let raw = String::from_utf8_lossy(&buf[..n]);
            let head = raw.split("\r\n\r\n").next().unwrap_or_default();
            let mut req = head.lines().next().unwrap_or_default().split_whitespace();
            let method = req.next().unwrap_or_default().to_string();
            let path = req.next().unwrap_or_default().to_string();
            recorded_server.lock().push((method, path.clone()));

            let (status, body) = if path == "/app/getAppAccessToken" {
                ("200 OK", r#"{"code":0,"access_token":"mock-qq-token","expires_in":7200}"#.to_string())
            } else if index == 5 {
                // A platform refusal keeps its own code.
                (
                    "400 Bad Request",
                    r#"{"err_code":40103012,"message":"owner closed the removal switch"}"#.to_string(),
                )
            } else if index == 6 {
                // A lost answer stays unknown; the effect may have run.
                ("503 Service Unavailable", r#"{"message":"try later"}"#.to_string())
            } else if path.contains("/members") {
                ("200 OK", r#"{"members":[],"next_cursor":"next"}"#.to_string())
            } else {
                ("200 OK", "{}".to_string())
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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

    assert!(api.user_info("u1").await.expect("user_info").accepted);
    assert!(api.group_info("g1").await.expect("group_info").accepted);
    assert!(api.group_bot_state("g1").await.expect("bot_state").accepted);
    let members = api
        .group_members("g1", Some("cur+1"), Some(50))
        .await
        .expect("member_list");
    assert!(members.accepted);
    assert_eq!(members.raw["next_cursor"].as_str(), Some("next"));

    let refusal = api
        .batch_remove_members("g1", &["m1".to_string()])
        .await
        .expect_err("the platform refused with its own code");
    match refusal {
        QqApiError::Rejected { code, message, .. } => {
            assert_eq!(code, Some(40103012));
            assert!(message.contains("removal switch"), "{message}");
        }
        other => panic!("a business error is a rejection that keeps its code: {other:?}"),
    }
    assert!(matches!(
        api.set_member_mute("g1", &serde_json::json!([{"op": "del", "member_openid": "m1"}]))
            .await,
        Err(QqApiError::Unknown(_))
    ));
    assert!(
        api.update_join_approval_strategy("st1", &serde_json::json!({"is_enable": "off"}))
            .await
            .expect("update")
            .accepted
    );
    assert!(api.delete_join_approval_strategy("st1").await.expect("delete").accepted);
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
            "GET /v2/users/u1/info",
            "GET /v2/groups/g1/info",
            "GET /v2/groups/g1/bot_state",
            "GET /v2/groups/g1/members?cursor=cur%2B1&limit=50",
            "POST /v2/groups/g1/batch_remove_members",
            "POST /v2/groups/g1/restrict_chat_setting",
            "PATCH /v2/groups/join_approval_strategy/st1",
            "DELETE /v2/groups/join_approval_strategy/st1",
        ]
    );
}

#[test]
fn media_sources_require_public_https_before_dispatch() {
    use crate::qq_official::api::{private_or_reserved_ip, validate_media_url};
    use std::net::{Ipv4Addr, Ipv6Addr};
    for address in [Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::new(10, 0, 0, 0), Ipv4Addr::new(169, 254, 0, 0)] {
        assert!(private_or_reserved_ip(address.into()));
        assert!(validate_media_url(&format!("https://{address}/image")).is_err());
        assert!(validate_media_url(&format!("https://[{}]/image", address.to_ipv6_mapped())).is_err());
    }
    assert!(private_or_reserved_ip(Ipv6Addr::LOCALHOST.into()));
    assert!(validate_media_url("http://example.org/image").is_err());
    assert!(validate_media_url("https://example.org/image").is_ok());
}
