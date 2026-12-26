//! IM-channel plugin boundary tests: the offered send tools, reply-target
//! admission and ingress staging all resolve through the channel registry.
//! The real QQ plugin comes from `shenko-channel-napcat`; a local stub proves
//! the boundary is open to channels the subject core has never heard of.
use std::sync::Arc;

use shenko_channel_napcat::{QQ_CHANNEL_ID, qq_test_registry};
use shenko_channel_adapters::common::{HealthState, PlatformHttp, ReplyContextCache};
use shenko_channel_adapters::qq_official::events::QQ_OFFICIAL_CHANNEL_ID;
use shenko_channel_adapters::qq_official::{QqOfficialChannel, QqOfficialConfig};
use shenko_channel_adapters::qq_official::api::QqOfficialApi;
use shenko_channel_adapters::AdapterIngress;
use shenko_store::{Store, raw_session::SubjectContextRef};
use shenko_subject::native_output::{DecisionContext, catalog_for, parse as parse_native};
use shenko_subject::{canonical_system_prompt, staged_message_text};
use shenko_types::channel::{
    BoxFuture, ChannelDispatch, ChannelEnvelope, ChannelError, ChannelPlugin,
    ChannelReceipt, ChannelRegistry, ChannelReplyTarget, ReplyKind,
};
use shenko_types::ids::EntityId;
use shenko_types::object::{Digest, ObjectRef};
use shenko_types::output::{OutputAction, ParsedOutput, ProviderToolCall, PublicationTarget};
use shenko_types::subject::SubjectModelOutcome;
use shenko_types::tool::{channel_op_tool_name, provider_tool_name};

fn raw_object(raw: &str) -> ObjectRef {
    ObjectRef {
        digest: Digest::blake3(raw.as_bytes()),
        bytes: raw.len() as u64,
        media_type: "text/plain".into(),
        store_namespace: "channel-boundary".into(),
        locator: "channel-boundary:test".into(),
        codec: shenko_types::object::SchemaRef {
            name: "raw".into(),
            major: 1,
            digest: Digest::blake3(b"raw"),
        },
    }
}

/// The offered send tool of one registered channel, named the way the
/// shipped catalog names it.
fn send_tool(channels: &ChannelRegistry, channel_id: &str) -> String {
    let handle = channels
        .plugins()
        .into_iter()
        .find(|handle| handle.channel_id() == channel_id)
        .unwrap_or_else(|| panic!("{channel_id} is not registered"));
    provider_tool_name("send", &format!("{channel_id}_{}", handle.account_scope()), 1)
}

/// One native turn decoded through the shipped catalog: the visible content
/// is returned verbatim and only the provider's structured calls become
/// controls. Each call is `(tool name, arguments)`.
fn parse(
    content: &str,
    calls: &[(&str, serde_json::Value)],
    channels: &ChannelRegistry,
) -> Result<ParsedOutput, shenko_types::error::ShenkoError> {
    let tools = catalog_for(channels, None, Vec::new()).expect("build the shipped native tool catalog");
    let raw_ref = raw_object(content);
    let outcome = SubjectModelOutcome {
        schema_version: 3,
        request_id: EntityId::new(),
        result_ref: raw_ref.clone(),
        stop_reason: if calls.is_empty() { "stop".into() } else { "tool_use".into() },
        tool_calls: calls
            .iter()
            .enumerate()
            .map(|(index, (name, arguments))| ProviderToolCall {
                id: format!("call_{index}"),
                name: (*name).to_string(),
                arguments: arguments.to_string(),
            })
            .collect(),
        raw_response: "{}".to_string(),
        usage: None,
    };
    let dir = std::env::temp_dir().join(format!("shenko-channel-boundary-{}", EntityId::new()));
    std::fs::create_dir_all(&dir).expect("create the boundary store directory");
    let store = Store::open(dir.join("store.db"), dir.join("cas")).expect("open the boundary store");
    let source = SubjectContextRef {
        scope_id: EntityId::new(),
        source_commit_seq: 0,
        leaf_seq: None,
        input_raw_event_ids: Vec::new(),
        window_id: EntityId::new(),
        window_generation: 0,
        model_generation: 0,
        execution_revision: None,
        execution_bindings: None,
    };
    let parsed = parse_native(
        EntityId::new(),
        raw_ref,
        content,
        &outcome,
        &tools,
        &DecisionContext { channels, child_only: &[], wait: None, events: &[], store: &store, source: &source },
        false,
    );
    let _ = std::fs::remove_dir_all(&dir);
    parsed
}

/// The refusal reason of a single call that was not admitted.
fn tool_error(parsed: &ParsedOutput) -> String {
    match &parsed.controls[0].action {
        OutputAction::ToolError { reason } => reason.clone(),
        other => panic!("expected a tool error, found {other:?}"),
    }
}

/// A minimal second channel the subject core knows nothing about: one "room"
/// audience and its own staged-target projection keyed off `room_id`.
struct StubChannel {
    channel: String,
    source: String,
    kinds: Vec<ReplyKind>,
    prompt_names: &'static str,
}

impl ChannelPlugin for StubChannel {
    fn channel_id(&self) -> &str {
        &self.channel
    }

    fn account_scope(&self) -> String {
        "relay:local".to_string()
    }

    fn capabilities(&self) -> shenko_types::capabilities::ChannelCapabilities {
        shenko_types::capabilities::ChannelCapabilities {
            direct: false,
            group: true,
            thread: false,
            guild_channel: false,
            rich_text: false,
            message_reference: false,
            send_image: false,
            mention_all: false,
            attachments: false,
            edit: false,
            retract: false,
            typing: false,
            proactive: false,
            administration: false,
            notes: vec!["a test stub that serves one room audience".to_string()],
        }
    }

    fn sources(&self) -> &[String] {
        std::slice::from_ref(&self.source)
    }

    fn kinds(&self) -> &[ReplyKind] {
        &self.kinds
    }

    fn prompt_names(&self) -> &str {
        self.prompt_names
    }

    fn classify(&self, source: &str, raw: &serde_json::Value) -> Option<ChannelEnvelope> {
        if source != "relay-bridge"
            || raw.get("channel_type").and_then(|value| value.as_str()) != Some("room")
        {
            return None;
        }
        let id = raw
            .get("room_id")
            .and_then(|value| value.as_u64())
            .filter(|id| *id > 0)?
            .to_string();
        let who = raw
            .get("nickname")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string();
        let text = raw
            .get("text")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        Some(ChannelEnvelope {
            schema_version: 1,
            provider: self.channel.clone(),
            account: "relay:local".to_string(),
            tenant: None,
            transport_identity_domain: "relay-bridge".to_string(),
            conversation: Some(id.clone()),
            thread: None,
            message_id: raw
                .get("message_id")
                .and_then(|value| value.as_u64())
                .map(|id| id.to_string())
                .unwrap_or_default(),
            source_event_revision: None,
            occurred_at: None,
            received_at: chrono::Utc::now(),
            actor: shenko_types::channel::ChannelActor {
                platform_id: who.clone(),
                display_name: if who.is_empty() { None } else { Some(who) },
                alias: None,
                person_ref: None,
                role_grant_ref: None,
                group_role: None,
                own_account: None,
            },
            content: shenko_types::channel::ChannelContent {
                text,
                segments: vec![],
                mentions: vec![],
                reply_to: None,
            },
            reply_target: Some(ChannelReplyTarget {
                kind: "room".to_string(),
                id: id.clone(),
                label: format!("room {id}"),
                account: "relay:local".to_string(),
                tenant: None,
                conversation: Some(id),
                shape: None,
            }),
            attachments: vec![],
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
        match &envelope.reply_target {
            Some(target) => format!("[{who} · {}] {}", target.label, envelope.content.text),
            None => format!("[{who}] {}", envelope.content.text),
        }
    }

    fn resolve_reply(&self, kind: &str, id: &str) -> Option<PublicationTarget> {
        if kind != "room" || id.is_empty() {
            return None;
        }
        Some(
            PublicationTarget::new(self.channel.clone(), "room", id, "relay:local")
                .with_scope(None, Some(id.to_string())),
        )
    }

    fn describe(&self, target: &PublicationTarget, _content: &str) -> Result<ChannelDispatch, ChannelError> {
        Err(ChannelError::UnsupportedTarget {
            channel: target.channel.clone(),
            kind: target.kind.clone(),
        })
    }

    fn dispatch(
        &self,
        dispatch: &ChannelDispatch,
        _content: &str,
    ) -> BoxFuture<'static, Result<ChannelReceipt, ChannelError>> {
        let channel = dispatch.channel.clone();
        let kind = dispatch.platform_action.clone();
        Box::pin(async move {
            Err(ChannelError::UnsupportedTarget { channel, kind })
        })
    }
}

fn stub_channel() -> StubChannel {
    StubChannel {
        channel: "relay".to_string(),
        source: "relay-bridge".to_string(),
        kinds: vec![ReplyKind {
            tag: "room",
            id_hint: "房间号",
            audience: "房间号",
        }],
        prompt_names: "房间号",
    }
}

fn stub_registry() -> ChannelRegistry {
    let mut registry = ChannelRegistry::new();
    registry.register(Arc::new(stub_channel())).unwrap();
    registry
}

fn qq_group_target(id: &str) -> PublicationTarget {
    PublicationTarget::new(QQ_CHANNEL_ID, "group", id, "qq:10000")
        .with_scope(None, Some(id.to_string()))
        .with_message_reference(None)
}

/// Registry-driven decode: the send tool of a registered channel offers only
/// that channel's audiences and resolves one to a typed target carrying its
/// channel id and the connector account scope. An audience the channel never
/// registered, or a channel that is not installed, is refused as a tool
/// error: no reply is admitted.
#[test]
fn registered_and_unknown_reply_kinds() {
    let channels = qq_test_registry();
    let qq_send = send_tool(&channels, QQ_CHANNEL_ID);
    let catalog = catalog_for(&channels, None, Vec::new()).expect("build the shipped native tool catalog");
    let offered = catalog
        .iter()
        .find(|tool| tool.name == qq_send)
        .expect("the QQ send tool is offered");
    let mut audiences: Vec<&str> = offered.parameters["properties"]["audience"]["enum"]
        .as_array()
        .expect("the offered schema enumerates the audiences")
        .iter()
        .map(|audience| audience.as_str().expect("audience tags are strings"))
        .collect();
    audiences.sort_unstable();
    assert_eq!(audiences, ["group", "private"]);

    let parsed = parse(
        "",
        &[(&qq_send, serde_json::json!({"audience":"group","id":"7","text":"大家好"}))],
        &channels,
    )
    .unwrap();
    let OutputAction::Reply { target, .. } = &parsed.controls[0].action else {
        panic!("expected reply control")
    };
    assert_eq!(target, &qq_group_target("7"));
    let private = parse(
        "",
        &[(&qq_send, serde_json::json!({"audience":"private","id":"9","text":"你好"}))],
        &channels,
    )
    .unwrap();
    let OutputAction::Reply { target, .. } = &private.controls[0].action else {
        panic!("expected reply control")
    };
    assert_eq!(
        target,
        &PublicationTarget::new(QQ_CHANNEL_ID, "private", "9", "qq:10000")
            .with_scope(None, Some("9".to_string()))
            .with_message_reference(None)
    );

    for audience in ["bogus", "matrix"] {
        let parsed = parse(
            "",
            &[(&qq_send, serde_json::json!({"audience":audience,"id":"5","text":"x"}))],
            &channels,
        )
        .unwrap();
        let reason = tool_error(&parsed);
        assert!(!reason.is_empty(), "{audience}: refused without a reason");
    }
    // Registration is authoritative: a channel that is not installed offers no
    // send tool, so a call to another channel's tool is not admitted just
    // because the model happened to emit it.
    let stub_only = stub_registry();
    let parsed = parse(
        "",
        &[(&qq_send, serde_json::json!({"audience":"group","id":"5","text":"x"}))],
        &stub_only,
    )
    .unwrap();
    assert!(tool_error(&parsed).contains(&qq_send));
}

/// A channel the core never heard of drives its offered send tool, decode and
/// staging on its own descriptor — the boundary, not the platform, is what is
/// registered.
#[test]
fn stub_channel_is_a_first_class_reply_target() {
    let channels = stub_registry();
    let parsed = parse(
        "",
        &[(&send_tool(&channels, "relay"), serde_json::json!({"audience":"room","id":"42","text":"到了"}))],
        &channels,
    )
    .unwrap();
    let OutputAction::Reply { target, text } = &parsed.controls[0].action else {
        panic!("expected reply control")
    };
    assert_eq!(
        target,
        &PublicationTarget::new("relay", "room", "42", "relay:local")
            .with_scope(None, Some("42".to_string()))
    );
    assert_eq!(text, "到了");

    let staged = staged_message_text(
        &serde_json::json!({"channel_type":"room","room_id":42,"nickname":"桥","text":"hi"}),
        "relay-bridge",
        &channels,
    );
    assert_eq!(staged, "[桥 · room 42] hi");

    let prompt = canonical_system_prompt(&channels);
    assert!(prompt.contains("从本次请求的工具表选择工具"), "{prompt}");
    assert!(!prompt.contains("[reply:"), "{prompt}");
}

#[test]
fn inline_html_examples_remain_text() -> Result<(), shenko_types::error::ShenkoError> {
    let literal = concat!(
        "Example <!--\n",
        "[remember] literal memory\n",
        "[reply:room:a+b/c=] literal reply\n",
        "-->\n\n",
    );
    // The visible content is what the web conversation reads, verbatim. Only
    // the provider's structured calls act, so example lines inside the text
    // never become controls.
    let parsed = parse(
        literal,
        &[("remember", serde_json::json!({"text":"actual memory"}))],
        &stub_registry(),
    )?;
    assert_eq!(parsed.text, literal);
    assert_eq!(parsed.controls.len(), 1);
    assert!(matches!(
        &parsed.controls[0].action,
        OutputAction::Remember { text, .. } if text == "actual memory"
    ));
    Ok(())
}

#[test]
fn opaque_reply_ids_reach_the_channel() -> Result<(), shenko_types::error::ShenkoError> {
    let literal = concat!(
        "[reply:room:a+b/c=](/example)\n\n",
        "[reply:room:reference+a/b=] linked example\n\n",
        "[reply:room:reference+a/b=]: /original\n\n",
        "\\[reply:room:a+b/c=] escaped example\n\n",
        "    [reply:room:a+b/c=] indented code\n\n",
        "> [reply:room:a+b/c=] quoted example\n\n",
    );
    // The id is opaque to the subject: the channel resolves it, and the text
    // around the call stays the visible content.
    let channels = stub_registry();
    let parsed = parse(
        literal,
        &[(&send_tool(&channels, "relay"), serde_json::json!({"audience":"room","id":"a+b/c=","text":"message"}))],
        &channels,
    )?;
    assert_eq!(parsed.text, literal);
    assert_eq!(parsed.controls.len(), 1);
    let OutputAction::Reply { target, text } = &parsed.controls[0].action else {
        panic!("expected the channel to resolve the opaque reply identity")
    };
    assert_eq!(
        target,
        &PublicationTarget::new("relay", "room", "a+b/c=", "relay:local")
            .with_scope(None, Some("a+b/c=".to_string()))
    );
    assert_eq!(text, "message");
    Ok(())
}

/// The stable prompt is the native-tool contract. Registered channels add
/// offered tools to the request, never legacy control-line grammar to the
/// prompt, so every registry produces the same stable prefix.
#[test]
fn canonical_prompt_is_the_channel_independent_native_tool_contract() {
    let qq = canonical_system_prompt(&qq_test_registry());
    assert!(qq.contains("网页对话直接读到你的可见正文"), "{qq}");
    assert!(qq.contains("从本次请求的工具表选择工具"), "{qq}");
    assert!(!qq.contains("[reply:"), "{qq}");

    let mut both = ChannelRegistry::new();
    both.register(Arc::new(shenko_channel_napcat::NapCatChannel::new(
        shenko_channel_napcat::config::NapCatConfig {
            bot_qq: 10000,
            ..Default::default()
        },
        {
            let config = shenko_channel_napcat::config::NapCatConfig {
                bot_qq: 10000,
                ..Default::default()
            };
            let (client, _events, _actions) =
                shenko_channel_napcat::NapCatClient::open_isolated(config).unwrap();
            Arc::new(client)
        },
    )))
    .unwrap();
    both.register(Arc::new(stub_channel())).unwrap();
    let multi = canonical_system_prompt(&both);
    assert_eq!(multi, qq);

    let none = canonical_system_prompt(&ChannelRegistry::new());
    assert_eq!(none, qq);

    // A receive-only channel adds no offered send tool and leaves the stable
    // prefix byte-identical, with or without other channels.
    let encounter = || {
        Arc::new(shenko_encounter::EncounterChannel::new(
            shenko_encounter::channel::account_scope("agent-1"),
            shenko_encounter::LanListening::Listening { port: 47077 },
        ))
    };
    let mut qq_and_encounter = qq_test_registry();
    qq_and_encounter.register(encounter()).unwrap();
    assert_eq!(canonical_system_prompt(&qq_and_encounter), qq);
    let mut encounter_only = ChannelRegistry::new();
    encounter_only.register(encounter()).unwrap();
    assert_eq!(canonical_system_prompt(&encounter_only), none);
}

/// Ambiguous descriptors are refused at registration, not at parse time.
#[test]
fn registry_rejects_duplicate_and_invalid_descriptors() {
    use shenko_types::channel::ChannelRegistryError;
    let mut registry = qq_test_registry();
    let conflicting = StubChannel {
        channel: "relay".to_string(),
        source: "relay-bridge".to_string(),
        kinds: vec![ReplyKind {
            tag: "group",
            id_hint: "x",
            audience: "x",
        }],
        prompt_names: "x",
    };
    assert!(matches!(
        registry.register(Arc::new(conflicting)),
        Err(ChannelRegistryError::DuplicateTag)
    ));
    let same_source = StubChannel {
        channel: "relay2".to_string(),
        source: "napcat".to_string(),
        kinds: stub_channel().kinds.clone(),
        prompt_names: "房间号",
    };
    assert!(matches!(
        registry.register(Arc::new(same_source)),
        Err(ChannelRegistryError::DuplicateSource)
    ));
    let bad_tag = StubChannel {
        channel: "relay3".to_string(),
        source: "relay3".to_string(),
        kinds: vec![ReplyKind {
            tag: "bad:tag",
            id_hint: "x",
            audience: "x",
        }],
        prompt_names: "x",
    };
    assert!(matches!(
        registry.register(Arc::new(bad_tag)),
        Err(ChannelRegistryError::InvalidTag)
    ));
}

/// Staged headers use the plugin's own label; events from unregistered
/// sources, or registered-channel payloads the plugin does not classify,
/// keep the plain `[who]` header so no unparseable reply can be invited.
#[test]
fn staging_binds_labels_to_the_owning_channel() {
    let channels = qq_test_registry();
    let group = staged_message_text(
        &serde_json::json!({"post_type":"message","message_type":"group","group_id":7,"sender":{"nickname":"小明"},"raw_message":"在吗"}),
        "napcat",
        &channels,
    );
    assert!(group.starts_with("[小明 · 本机收件账号 ") && group.ends_with(" · 平台 @ 提醒对象：无 · 群 7] 在吗"), "{group}");
    let private = staged_message_text(
        &serde_json::json!({"post_type":"message","message_type":"private","user_id":9,"sender":{"nickname":"小蓝"},"raw_message":"hi"}),
        "napcat",
        &channels,
    );
    assert!(private.starts_with("[小蓝 · 发言人 QQ 9 · 本机收件账号 ") && private.ends_with(" · 平台 @ 提醒对象：无 · 私聊 QQ 9] hi"), "{private}");
    let unknown_source = staged_message_text(
        &serde_json::json!({"message_type":"group","group_id":7,"raw_message":"x"}),
        "nowhere",
        &channels,
    );
    assert_eq!(unknown_source, "[nowhere] x");
    let no_account = staged_message_text(
        &serde_json::json!({"post_type":"notice","raw_message":"系统消息"}),
        "napcat",
        &channels,
    );
    assert_eq!(no_account, "[napcat] 系统消息");
}

/// Records sealed before the channel boundary (`{"kind":"qq_…","id":N}`)
/// still read through the explicit legacy reader used by the Store
/// migration; the versioned deserializer itself accepts only v2. Admission
/// of new targets is the registry's job, so this reader only preserves the
/// old bytes.
#[test]
fn legacy_qq_publication_records_still_read() {
    let group = PublicationTarget::read_legacy(&serde_json::json!({"kind":"qq_group","id":7}))
        .expect("legacy group target reads");
    assert_eq!(group.channel, QQ_CHANNEL_ID);
    assert_eq!(group.kind, "group");
    assert_eq!(group.id, "7");
    assert!(group.account.is_empty());
    let private = PublicationTarget::read_legacy(&serde_json::json!({"kind":"qq_private","id":9}))
        .expect("legacy private target reads");
    assert_eq!(private.kind, "private");
    assert_eq!(private.id, "9");

    // The strict reader refuses the old shape: only the migration may read it.
    #[derive(serde::Deserialize)]
    struct Intent {
        target: PublicationTarget,
    }
    assert!(
        serde_json::from_str::<Intent>(r#"{"target":{"kind":"qq_group","id":7}}"#).is_err()
    );
}

/// A registry with the official QQ connector installed: its capability table
/// declares the management surface, so the channel operation tool is offered.
fn qq_admin_registry() -> ChannelRegistry {
    let config = Arc::new(QqOfficialConfig::new("app-1", "secret-1"));
    let api = QqOfficialApi::new(Arc::clone(&config), PlatformHttp::new().expect("http"));
    let reply_window = std::time::Duration::from_secs(config.reply_window_seconds);
    let mut registry = ChannelRegistry::new();
    registry
        .register(Arc::new(QqOfficialChannel::new(
            config,
            api,
            HealthState::disabled("qq-official", "app-1", "test fixture"),
            ReplyContextCache::new(16, reply_window),
            Arc::new(AdapterIngress::in_memory("qq-official", "qq:app-1").expect("ingress")),
        )))
        .expect("register the official QQ connector");
    registry
}

/// The channel operation tool is offered only by a channel that declares the
/// management surface, and its call decodes to the typed channel operation
/// the subject dispatches through the registry — never to a reply. An unknown
/// operation is a tool error with a reason.
#[test]
fn a_channel_op_tool_call_decodes_to_a_channel_operation() {
    let channels = qq_admin_registry();
    let op_tool = channel_op_tool_name(QQ_OFFICIAL_CHANNEL_ID, "qq:app-1");
    let catalog = catalog_for(&channels, None, Vec::new()).expect("build the catalog");
    assert!(
        catalog.iter().any(|tool| tool.name == op_tool),
        "the operation tool is offered by the management-capable connector"
    );

    let parsed = parse(
        "",
        &[(
            &op_tool,
            serde_json::json!({"operation": "batch_remove_members", "params": {"group_openid": "g1", "member_openids": ["m1"]}}),
        )],
        &channels,
    )
    .expect("decode");
    match &parsed.controls[0].action {
        OutputAction::ChannelOp { operation, params, .. } => {
            assert_eq!(operation, "batch_remove_members");
            assert_eq!(params["member_openids"][0].as_str(), Some("m1"));
        }
        other => panic!("expected a channel operation control: {other:?}"),
    }

    // An unknown operation is a tool error with a reason, never a silent reply.
    let parsed = parse(
        "",
        &[(&op_tool, serde_json::json!({"operation": "no_such_op", "params": {}}))],
        &channels,
    )
    .expect("decode");
    assert!(
        !tool_error(&parsed).is_empty(),
        "an unknown operation is refused with a reason"
    );

    // A channel without the management surface offers no operation tool.
    let stub_only = stub_registry();
    let parsed = parse(
        "",
        &[(&op_tool, serde_json::json!({"operation": "group_info", "params": {"group_openid": "g1"}}))],
        &stub_only,
    )
    .expect("decode");
    assert!(tool_error(&parsed).contains(&op_tool));
}

/// `mention_all` is capability-gated in offered schemas, decodes into
/// `PublicationTarget`, rejects `id="web"` with WebUI guidance at decode time,
/// and round-trips through S0/S1 `Store::commit_step_and_advance_head`.
#[test]
fn mention_all_is_capability_gated_in_catalog_decode_and_s1_roundtrip() {
    use shenko_types::ids::RecordRevision;
    use shenko_types::subject::{
        PublicationIntent, StepDecision, SubjectStepState,
    };

    // 1. Schema gating: qq-official exposes mention_all; stub & napcat omit it.
    let qqo_channels = qq_admin_registry();
    let qqo_send = send_tool(&qqo_channels, QQ_OFFICIAL_CHANNEL_ID);
    let qqo_catalog = catalog_for(&qqo_channels, None, Vec::new()).expect("qq-official catalog");
    let qqo_tool = qqo_catalog.iter().find(|t| t.name == qqo_send).expect("qq-official send tool");
    assert!(
        qqo_tool.parameters["properties"].get("mention_all").is_some(),
        "capabilities.mention_all=true exposes mention_all"
    );
    assert!(
        qqo_tool.description.contains("mention_all=true")
            && qqo_tool.description.contains("网页直聊"),
        "description documents mention_all and WebUI boundary: {}",
        qqo_tool.description
    );

    for (channels, chan_id) in [(stub_registry(), "relay"), (qq_test_registry(), QQ_CHANNEL_ID)] {
        let name = send_tool(&channels, chan_id);
        let cat = catalog_for(&channels, None, Vec::new()).expect("catalog");
        let tool = cat.iter().find(|t| t.name == name).expect("send tool");
        assert!(
            tool.parameters["properties"].get("mention_all").is_none(),
            "{chan_id} has mention_all=false so mention_all is absent from schema"
        );
    }

    // Passing mention_all to a channel with capabilities.mention_all=false is rejected.
    let stub = stub_registry();
    let refused = parse(
        "",
        &[(&send_tool(&stub, "relay"), serde_json::json!({"audience":"room","id":"42","text":"hi","mention_all":true}))],
        &stub,
    )
    .expect("decode");
    assert!(!tool_error(&refused).is_empty());

    // 2. id="web" is refused at decode time with clear WebUI guidance.
    let web_misroute = parse(
        "",
        &[(&qqo_send, serde_json::json!({"audience":"qqo-private","id":"web","text":"你好"}))],
        &qqo_channels,
    )
    .expect("decode");
    let web_reason = tool_error(&web_misroute);
    assert!(
        web_reason.contains("不是 QQ 用户的 OpenID") && web_reason.contains("网页直聊回复不需要调用"),
        "{web_reason}"
    );

    // 3. PublicationTarget JSON round-trip and backward compatibility.
    let parsed = parse(
        "",
        &[(&qqo_send, serde_json::json!({"audience":"qqo-group","id":"group-1","text":"开会了","mention_all":true}))],
        &qqo_channels,
    )
    .expect("decode");
    let OutputAction::Reply { target, text } = &parsed.controls[0].action else {
        panic!("expected Reply, got {:?}", parsed.controls[0].action);
    };
    assert!(target.mention_all);
    assert_eq!(target.schema_version, shenko_types::output::STRUCTURED_PUBLICATION_TARGET_VERSION);
    assert_eq!(text, "开会了");
    let json_bytes = serde_json::to_string(target).expect("serialize");
    assert_eq!(serde_json::from_str::<PublicationTarget>(&json_bytes).expect("deserialize"), *target);
    // Old serialized target without mention_all deserializes cleanly as mention_all=false.
    let legacy_v3 = serde_json::json!({
        "schema_version": 3,
        "channel": "qq-official",
        "kind": "qqo-group",
        "id": "group-1",
        "account": "qq:app-1",
        "tenant": null,
        "conversation": "group-1"
    });
    let deserialized: PublicationTarget = serde_json::from_value(legacy_v3).expect("old v3 target");
    assert!(!deserialized.mention_all);

    // 4. Full S0/S1 Store::commit_step_and_advance_head round-trip validates mention_all.
    let dir = std::env::temp_dir().join(format!("shenko-mention-all-s1-{}", EntityId::new()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).expect("open store"));
    let agent = EntityId::new();
    let branch_id = shenko_types::ids::BranchId::new();
    let genesis_id = EntityId::new();
    let first_step_id = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let dummy_ref = store
        .cas
        .seal_object(b"seed", "application/json", "test", "raw", 1)
        .expect("seed")
        .object;
    let genesis_commit = shenko_types::commit::CommitRef::new(ledger_id, shenko_types::ids::LedgerSeq(0));
    let genesis = shenko_types::subject::SubjectGenesis {
        genesis_id,
        subject_id: agent,
        bootstrap_id: EntityId::new(),
        launch_id: EntityId::new(),
        seed_manifest_ref: dummy_ref.clone(),
        initial_profile_ref: dummy_ref.clone(),
        home_manifest_ref: dummy_ref.clone(),
        bootstrap_event_ref: dummy_ref.clone(),
        created_commit: genesis_commit,
    };
    let head = shenko_types::subject::SubjectBranchHead {
        branch_origin: None,
        agent_id: agent,
        branch_id: branch_id.clone(),
        subject_root_task_id: EntityId::new(),
        controller_epoch: shenko_types::ids::ControllerEpoch(1),
        software_generation: shenko_types::ids::RuntimeGeneration::default(),
        genesis_ref: shenko_types::subject::GenesisRef { ledger_id, genesis_id },
        committed_step_no: 0,
        committed_step_id: None,
        committed_at: genesis_commit,
        next_step_id: first_step_id,
        mode: shenko_types::subject::SubjectMode::Active,
        mode_reason_ref: None,
        record_revision: RecordRevision(0),
    };
    let first_step = shenko_types::subject::SubjectStep {
        step_id: first_step_id,
        branch_id,
        step_no: 1,
        expected_parent_commit: genesis_commit,
        controller_epoch: shenko_types::ids::ControllerEpoch(1),
        software_generation: shenko_types::ids::RuntimeGeneration::default(),
        state: SubjectStepState::Planned,
        input_plan_ref: None,
        context_revision: None,
        active_request_id: None,
        active_attempt_id: None,
        model_result_ref: None,
        model_outcome_ref: None,
        decision_ref: None,
        commit_ref: None,
        retry_reason_ref: None,
        record_revision: RecordRevision(0),
        created_by_step_id: None,
    };
    let root_task = shenko_types::task::TaskRecord::subject_root(
        head.subject_root_task_id,
        agent,
        dummy_ref,
        genesis_commit,
    );
    store
        .initialize_genesis_with(&genesis, &head, &first_step, &root_task, None)
        .expect("init genesis");
    let (head, mut step) = store.load_subject(agent).expect("load");
    let ledger = shenko_context_policy::WindowLedger::new(Arc::new(
        shenko_context_policy::StoreWindowLog::new(Arc::clone(&store), EntityId(head.branch_id.0)),
    ));
    let profile = Digest::blake3(b"channel-boundary-profile");
    ledger.rebind_model(1, &profile.0).expect("rebind model");
    let window = ledger.current().expect("window");
    let request_id = EntityId::new();
    let call = ProviderToolCall {
        id: "call_mention_all".into(),
        name: qqo_send.clone(),
        arguments: serde_json::json!({
            "audience": "qqo-group",
            "id": "group-1",
            "text": "全体通知",
            "mention_all": true
        })
        .to_string(),
    };
    let wire_tools: Vec<_> = qqo_catalog.iter().map(|t| t.declaration()).collect();
    let source = SubjectContextRef {
        scope_id: EntityId(head.branch_id.0),
        source_commit_seq: store.current_commit_seq().expect("commit seq"),
        leaf_seq: store.session_leaf_seq(EntityId(head.branch_id.0)).expect("leaf seq").map(|n| n as u64),
        input_raw_event_ids: Vec::new(),
        window_id: window.id,
        window_generation: window.generation,
        model_generation: 1,
        execution_revision: None,
        execution_bindings: None,
    };
    let plan_bytes = serde_json::to_vec(&serde_json::json!({
        "schema_version": 17,
        "reconciliation_docket": [],
        "step_id": step.step_id,
        "step_no": step.step_no,
        "events": [],
        "direct_input_ids": [],
        "provider_selection": {
            "schema_version": 1, "binding": null, "model": null, "profile_id": null,
            "profile_revision": null, "credential_fingerprint": null,
            "resource_domain_id": null, "serializer_revision": null
        },
        "request_id": request_id,
        "provider_binding": null,
        "semantic_wait": null,
        "identity": null,
        "identity_provider_revision": "shenko.identity/default@1",
        "offered_tools": qqo_catalog,
        "context": {
            "source": source,
            "profile_digest": profile,
            "estimated_input_tokens": null,
            "budget_input_tokens": null,
            "trigger_budget_input_tokens": null,
            "budget_provenance": "channel boundary fixture",
            "reserved_output_tokens": 4096,
            "unfinished_call_ids": [],
            "capabilities": null,
            "observed_input_tokens": null,
            "token_counter": "heuristic:cjk-1-other-4@1; not a provider tokenizer",
            "policy_contract": shenko_context_policy::CONTRACT_VERSION,
            "selection": {"outcome": "unavailable", "reason": "channel_boundary_fixture"},
        },
        "payload": {
            "system_prompt": "channel boundary fixture",
            "messages": [],
            "max_tokens": 4096,
            "tools": wire_tools,
        },
    }))
    .expect("plan json");
    let input_plan_ref = store
        .cas
        .seal_object(&plan_bytes, "application/json", "input_plans", "subject_step_input", 17)
        .expect("seal plan")
        .object;
    let raw_ref = store
        .cas
        .seal_object(b"", "text/plain", "model_results", "text", 1)
        .expect("seal raw")
        .object;
    let outcome = SubjectModelOutcome {
        schema_version: 3,
        request_id,
        result_ref: raw_ref.clone(),
        stop_reason: "tool_use".into(),
        tool_calls: vec![call],
        raw_response: "{}".into(),
        usage: None,
    };
    let outcome_ref = store
        .cas
        .seal_object(
            &serde_json::to_vec(&outcome).expect("outcome json"),
            "application/json",
            "model_outcomes",
            "SubjectModelOutcome",
            3,
        )
        .expect("seal outcome")
        .object;
    let rev = step.record_revision;
    step.state = SubjectStepState::Preparing;
    step.input_plan_ref = Some(input_plan_ref.clone());
    step.record_revision = RecordRevision(rev.0 + 1);
    store.upsert_step(&step, &head, rev).expect("upsert Preparing");

    let rev = step.record_revision;
    step.state = SubjectStepState::AwaitingModel;
    step.active_request_id = Some(request_id);
    step.record_revision = RecordRevision(rev.0 + 1);
    store.upsert_step(&step, &head, rev).expect("upsert AwaitingModel");

    let rev = step.record_revision;
    step.state = SubjectStepState::ResultRecorded;
    step.model_result_ref = Some(raw_ref.clone());
    step.model_outcome_ref = Some(outcome_ref);
    step.record_revision = RecordRevision(rev.0 + 1);
    store.upsert_step(&step, &head, rev).expect("upsert ResultRecorded");

    let decoded = parse_native(
        step.step_id,
        raw_ref.clone(),
        "",
        &outcome,
        &qqo_catalog,
        &DecisionContext {
            child_only: &[],
            channels: &qqo_channels,
            wait: None,
            events: &[],
            store: &store,
            source: &source,
        },
        false,
    )
    .expect("parse native S1");
    let action_id = decoded.controls[0].action_id;
    let OutputAction::Reply { target: decoded_target, text: decoded_text } = &decoded.controls[0].action else {
        panic!("expected Reply");
    };
    assert!(decoded_target.mention_all);
    let next_step_id = EntityId::new();
    let make_decision = |target: PublicationTarget| StepDecision {
        schema_version: 9,
        step_id: step.step_id,
        input_plan_ref: input_plan_ref.clone(),
        identity_intent: None,
        model_result_ref: Some(raw_ref.clone()),
        applied_steering_refs: Vec::new(),
        event_dispositions: Vec::new(),
        output: ParsedOutput {
            controls: vec![shenko_types::output::OutputControl {
                action: OutputAction::Reply {
                    target: target.clone(),
                    text: decoded_text.clone(),
                },
                ..decoded.controls[0].clone()
            }],
            ..decoded.clone()
        },
        publication_intents: vec![PublicationIntent {
            intent_id: action_id,
            target,
            content: decoded_text.clone(),
            reply_grant_id: None,
        }],
        delegated_task_intents: Vec::new(),
        memory_intents: Vec::new(),
        policy_intents: Vec::new(),
        child_dialogue_intents: Vec::new(),
        pending_obligations: Vec::new(),
        unknown_acknowledgements: Vec::new(),
        attention_policy: None,
        evidence_refs: Vec::new(),
        successor_step_id: next_step_id,
    };

    // Tampering with mention_all (dropping true -> false) MUST fail S1 validation.
    let mut tampered_target = decoded_target.clone();
    tampered_target.mention_all = false;
    let tampered_ref = store
        .cas
        .seal_object(
            &serde_json::to_vec(&make_decision(tampered_target)).expect("tampered json"),
            "application/json",
            "step_decisions",
            "StepDecision",
            9,
        )
        .expect("seal tampered")
        .object;
    let mut tampered_step = step.clone();
    tampered_step.state = SubjectStepState::Committed;
    tampered_step.decision_ref = Some(tampered_ref);
    tampered_step.record_revision = RecordRevision(step.record_revision.0 + 1);
    let tampered_err = store
        .commit_step_and_advance_head(&tampered_step, &head, next_step_id)
        .expect_err("S1 must reject a decision whose target.mention_all contradicts the sealed tool call");
    assert!(
        tampered_err.to_string().contains("native decision differs"),
        "expected native decision mismatch error, got {tampered_err}"
    );

    // Matching mention_all=true commits cleanly through S1.
    let valid_ref = store
        .cas
        .seal_object(
            &serde_json::to_vec(&make_decision(decoded_target.clone())).expect("valid json"),
            "application/json",
            "step_decisions",
            "StepDecision",
            9,
        )
        .expect("seal valid")
        .object;
    let mut valid_step = step.clone();
    valid_step.state = SubjectStepState::Committed;
    valid_step.decision_ref = Some(valid_ref);
    valid_step.record_revision = RecordRevision(step.record_revision.0 + 1);
    store
        .commit_step_and_advance_head(&valid_step, &head, next_step_id)
        .expect("S1 commit with mention_all=true succeeds");

    let _ = std::fs::remove_dir_all(&dir);
}
