//! Loopback only. Use the installed adapter and the same receipt inspection as a live run.
use super::*;
use futures::{SinkExt, StreamExt};
use shenko_channel_adapters::qq_official::events::{QQ_OFFICIAL_KIND_CHANNEL, QQ_OFFICIAL_KIND_GROUP};
use shenko_channel_adapters::qq_official::gateway::{cursor_path, load_cursor};
use shenko_channel_adapters::{AdapterDeps, Adapters, open_ledger};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;

async fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

// None drops the connection after reading the complete request.
async fn respond(http: &TcpListener, path: &str, reply: Option<(u16, &str)>) -> Value {
    let mut stream = BufReader::new(http.accept().await.unwrap().0);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert_eq!(line.trim(), format!("{path} HTTP/1.1"));
    let mut length = 0;
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.unwrap();
    if let Some((status, body)) = reply {
        let redirect = if status == 307 {
            "Location: /replay\r\n"
        } else {
            ""
        };
        let response = format!(
            "HTTP/1.1 {status} Mock\r\n{redirect}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }
    if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    }
}

fn cold_start(http: &TcpListener, gateway: &TcpListener) -> Adapters {
    let mut config = QqOfficialConfig::new("fixture", "local-secret");
    config.api_base = format!("http://{}", http.local_addr().unwrap());
    config.token_base = config.api_base.clone();
    config.gateway_url = Some(format!("ws://{}", gateway.local_addr().unwrap()));
    let data_dir =
        std::env::temp_dir().join(format!("shenko-qq-{}", shenko_types::ids::EntityId::new()));
    std::fs::create_dir(&data_dir).unwrap();
    Adapters::build(AdapterDeps {
        data_dir,
        qq: Some(Arc::new(config)),
        ..Default::default()
    })
    .unwrap()
}

async fn installed(http: &TcpListener, gateway: &TcpListener) -> Adapters {
    let adapters = cold_start(http, gateway);
    let api = adapters.qq.as_ref().unwrap().api();
    let (token, _) = tokio::join!(
        api.access_token(),
        respond(
            http,
            "POST /app/getAppAccessToken",
            Some((200, r#"{"access_token":"local-token","expires_in":7200}"#))
        )
    );
    assert_eq!(token.unwrap(), "local-token");
    adapters
}

#[tokio::test]
async fn preparation_cannot_send_on_error_or_after_a_conflicting_ingress() {
    timeout(Duration::from_secs(5), async {
        let http = listener().await;
        let adapters = cold_start(&http, &listener().await);
        let plugin = adapters.qq.as_ref().unwrap();
        let ledger = &adapters.ingress()[0];
        let dir = ledger.path().unwrap().parent().unwrap().to_owned();
        let target = plugin.resolve_reply(QQ_OFFICIAL_KIND_GROUP, "room").unwrap();
        let mut dispatch = plugin.describe(&target, "reply").unwrap();
        let token_path = "POST /app/getAppAccessToken";
        let (failed, _) = tokio::join!(
            plugin.dispatch(&dispatch, "reply"),
            respond(&http, token_path, Some((503, "{}")))
        );
        assert!(matches!(failed, Err(ChannelError::Rejected { .. })));

        let source = json!({"attachments":[{"filename":"picture.png", "content_type":"image/png",
            "url":"https://example.com/picture.png"}]});
        dispatch.attachments = shenko_channel_adapters::qq_official::events::parse_attachments(&source);
        let upload_path = "POST /v2/groups/room/files";
        let (failed, upload) = tokio::join!(plugin.dispatch(&dispatch, "reply"), async {
            respond(&http, token_path, Some((200, r#"{"access_token":"local-token"}"#))).await;
            respond(&http, upload_path, Some((503, "{}"))).await
        });
        assert_eq!((&upload["srv_send_msg"], &upload["url"]), (&json!(false), &json!("https://example.com/picture.png")));
        assert!(matches!(failed, Err(ChannelError::Rejected { .. })));

        let (conflict, _) = tokio::join!(plugin.dispatch(&dispatch, "reply"), async {
            // Dispatch has passed its first check and yielded for the media.
            let raw = json!({"t":"AT_MESSAGE_CREATE", "d":{"id":"in", "channel_id":"room"}});
            let envelope = plugin.classify(QQ_OFFICIAL_SOURCE, &raw).unwrap();
            ledger.record(QQ_OFFICIAL_SOURCE, &envelope, &raw).unwrap();
            respond(&http, upload_path, Some((200, r#"{"file_info":"file"}"#))).await
        });
        assert!(matches!(conflict, Err(ChannelError::Rejected { .. })));
        // Every request above was a prerequisite. A queued /messages would
        // have either failed a path assertion or blocked the joined dispatch.
        assert!(futures::FutureExt::now_or_never(http.accept()).is_none());
        drop(adapters);
        std::fs::remove_dir_all(dir).unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn each_uncertain_dispatch_stops_after_one_request_and_cannot_seed_a_retract() {
    timeout(Duration::from_secs(5), async {
        let http = listener().await;
        let adapters = installed(&http, &listener().await).await;
        let plugin = adapters.qq.as_ref().unwrap();
        let target = plugin.resolve_reply(QQ_OFFICIAL_KIND_PRIVATE, "user").unwrap();
        let retract = plugin.resolve_reply(QQ_OFFICIAL_KIND_RETRACT, "user").unwrap();
        for (content, response) in [
            ("empty", Some((200, ""))),
            ("malformed", Some((200, "{truncated"))),
            ("refused", Some((200, r#"{"code":"40034005","message":"expired"}"#))),
            ("conflicting codes", Some((200, r#"{"err_code":0,"code":40034005}"#))),
            ("conflicting id", Some((200, r#"{"id":"contradiction","timestamp":"2026-07-21T10:00:00+08:00","err_code":40034005}"#))),
            ("audit", Some((202, r#"{"code":304023}"#))),
            ("pending review", Some((400, r#"{"err_code":40034120}"#))),
            ("server error", Some((503, r#"{"code":11263,"err_code":40022001}"#))),
            ("conflicting handle", Some((400, r#"{"err_code":40022001,"id":"possible-send"}"#))),
            ("redirect", Some((307, r#"{"err_code":0}"#))),
            ("lost", None),
        ] {
            let dispatch = plugin.describe(&target, content).unwrap();
            let (result, request) = tokio::join!(plugin.dispatch(&dispatch, content), respond(&http, "POST /v2/users/user/messages", response));
            assert_eq!(request["content"], content);
            let (outcome, raw, verdict) = classify_dispatch(dispatch.action, result);
            if content == "refused" {
                assert!(matches!(outcome, LiveOutcome::Refused { code: Some(40034005), .. }));
                assert_eq!(raw.unwrap()["message"], "expired");
                assert!(!verdict.unwrap().accepted);
            } else {
                assert!(matches!(outcome, LiveOutcome::Unknown { .. }), "{response:?}: {outcome:?}");
                assert!(verdict.is_none());
                if content == "malformed" {
                    assert_eq!(raw.unwrap()["raw_text"], "{truncated");
                }
            }
            assert!(matches!(plugin.describe(&retract, ""), Err(ChannelError::UnresolvedReply { .. })));
        }
        let dir = adapters.ingress()[0].path().unwrap().parent().unwrap().to_owned();
        drop(adapters);
        std::fs::remove_dir_all(dir).unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn guild_refusal_keeps_both_codes_and_never_claims_acceptance() {
    timeout(Duration::from_secs(5), async {
        let http = listener().await;
        let adapters = installed(&http, &listener().await).await;
        let plugin = adapters.qq.as_ref().unwrap();
        let ledger = &adapters.ingress()[0];
        let raw = json!({"t":"AT_MESSAGE_CREATE", "d":{"id":"incoming", "channel_id":"guild-room"}});
        let envelope = plugin.classify(QQ_OFFICIAL_SOURCE, &raw).unwrap();
        ledger.record(QQ_OFFICIAL_SOURCE, &envelope, &raw).unwrap();
        assert!(plugin.resolve_reply(QQ_OFFICIAL_KIND_GROUP, "guild-room").is_none());
        let target = plugin.resolve_reply(QQ_OFFICIAL_KIND_CHANNEL, "guild-room").unwrap();
        let dispatch = plugin.describe(&target, "reply").unwrap();
        let db = rusqlite::Connection::open(ledger.path().unwrap()).unwrap();
        db.execute_batch("ALTER TABLE adapter_ingress RENAME TO offline").unwrap();
        assert!(matches!(plugin.describe(&target, "reply"), Err(ChannelError::ValidationUnavailable { .. })));
        assert!(matches!(plugin.dispatch(&dispatch, "reply").await, Err(ChannelError::ValidationUnavailable { .. })));
        db.execute_batch("ALTER TABLE offline RENAME TO adapter_ingress").unwrap();
        drop(db);
        let dispatch = plugin.describe(&target, "reply").unwrap();
        let body = json!({"code":11263, "err_code":40022001, "message":"频道不存在", "trace_id":"private-trace"});
        let text = body.to_string();
        let (sent, _) = tokio::join!(
            plugin.dispatch(&dispatch, "reply"),
            respond(&http, "POST /channels/guild-room/messages", Some((400, &text)))
        );
        let receipt = sent.unwrap();
        assert!(!receipt.accepted);
        assert_eq!(receipt.status, "400");
        assert_eq!(receipt.retcode, 40022001);
        assert_eq!(receipt.raw, body);
        assert!(receipt.provider_message_id.is_none());
        let dir = ledger.path().unwrap().parent().unwrap().to_owned();
        drop(adapters);
        std::fs::remove_dir_all(dir).unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn other_adapters_return_remote_refusals_as_receipts_with_the_original_body() {
    use shenko_channel_adapters::feishu::{FeishuConfig, events::FEISHU_KIND_CHAT};
    use shenko_channel_adapters::ilink::{ILinkConfig, events::ILINK_KIND_DIRECT};

    timeout(Duration::from_secs(5), async {
        let http = listener().await;
        let mut feishu = FeishuConfig::for_app("fixture", Some("fixture".into()));
        feishu.base_url = format!("http://{}", http.local_addr().unwrap());
        let mut ilink = ILinkConfig::new("fixture", "bot");
        ilink.base_url = feishu.base_url.clone();
        let dir = std::env::temp_dir().join(format!("shenko-refusals-{}", shenko_types::ids::EntityId::new()));
        std::fs::create_dir(&dir).unwrap();
        let adapters = Adapters::build(AdapterDeps {
            data_dir: dir.clone(), feishu: Some(Arc::new(feishu)), ilink: Some(Arc::new(ilink)), qq: None, ..Default::default()
        }).unwrap();
        let feishu = adapters.feishu.as_ref().unwrap();
        let chat = feishu.resolve_reply(FEISHU_KIND_CHAT, "chat").unwrap();
        let dispatch = feishu.describe(&chat, "reply").unwrap();
        let answer = json!({"code":230001, "msg":"invalid chat", "error":{"log_id":"trace"}});
        let (receipt, _) = tokio::join!(feishu.dispatch(&dispatch, "reply"), async {
            respond(&http, "POST /open-apis/auth/v3/tenant_access_token/internal",
                Some((200, r#"{"code":0,"tenant_access_token":"fixture"}"#))).await;
            respond(&http, "POST /open-apis/im/v1/messages?receive_id_type=chat_id",
                Some((400, &answer.to_string()))).await
        });
        let receipt = receipt.unwrap();
        assert!(!receipt.accepted);
        assert_eq!(receipt.retcode, 230001);
        assert_eq!(receipt.raw, answer);

        let ilink = adapters.ilink.as_ref().unwrap();
        ilink.replies().record("reader", ReplyContext {
            message_id: "incoming".into(), context_token: Some("context".into()), thread_id: None,
            at: chrono::Utc::now(),
        });
        let user = ilink.resolve_reply(ILINK_KIND_DIRECT, "reader").unwrap();
        let dispatch = ilink.describe(&user, "reply").unwrap();
        let answer = json!({"ret":-14, "errmsg":"session expired"});
        let body = answer.to_string();
        let (receipt, _) = tokio::join!(ilink.dispatch(&dispatch, "reply"),
            respond(&http, "POST /ilink/bot/sendmessage", Some((200, &body))));
        let receipt = receipt.unwrap();
        assert!(!receipt.accepted);
        assert_eq!(receipt.retcode, -14);
        assert_eq!(receipt.raw, answer);
        drop(adapters);
        std::fs::remove_dir_all(dir).unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn unanswered_send_times_out_with_unknown_effect() {
    timeout(Duration::from_secs(5), async {
        let http = listener().await;
        let mut config = QqOfficialConfig::new("fixture", "local-secret");
        config.api_base = format!("http://{}", http.local_addr().unwrap());
        config.token_base = config.api_base.clone();
        let config = Arc::new(config);
        let api = QqOfficialApi::new(config.clone(), PlatformHttp::single_attempt(Duration::from_millis(500)).unwrap());
        let (token, _) = tokio::join!(api.access_token(), respond(&http, "POST /app/getAppAccessToken",
            Some((200, r#"{"access_token":"local-token","expires_in":7200}"#))));
        token.unwrap();
        let plugin = QqOfficialChannel::new(
            config, api, HealthState::disabled(QQ_OFFICIAL_CHANNEL_ID, "qq:fixture", "timeout"),
            ReplyContextCache::new(1, Duration::from_secs(60)),
            Arc::new(shenko_channel_adapters::AdapterIngress::in_memory(QQ_OFFICIAL_CHANNEL_ID, "qq:fixture").unwrap()),
        );
        let target = plugin.resolve_reply(QQ_OFFICIAL_KIND_PRIVATE, "user").unwrap();
        let dispatch = plugin.describe(&target, "reply").unwrap();
        // Hold the accepted socket open without answering until the client deadline.
        let (result, socket) = tokio::join!(plugin.dispatch(&dispatch, "reply"), http.accept());
        let mut socket = BufReader::new(socket.unwrap().0);
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        assert_eq!(line.trim(), "POST /v2/users/user/messages HTTP/1.1");
        assert!(matches!(result, Err(ChannelError::Unknown { response: None, .. })));
    }).await.unwrap();
}

async fn frame(socket: &mut WebSocketStream<TcpStream>, data: Value) {
    socket
        .send(Message::Text(data.to_string().into()))
        .await
        .unwrap();
}

async fn receive(socket: &mut WebSocketStream<TcpStream>) -> Value {
    let msg = socket.next().await.unwrap().unwrap();
    serde_json::from_str(msg.to_text().unwrap()).unwrap()
}

async fn connect(gateway: &TcpListener) -> WebSocketStream<TcpStream> {
    let mut socket = accept_async(gateway.accept().await.unwrap().0)
        .await
        .unwrap();
    frame(
        &mut socket,
        json!({"op":10,"d":{"heartbeat_interval":1000}}),
    )
    .await;
    socket
}

#[tokio::test]
async fn restart_recovers_the_original_reply_window_across_gateway_identity_versions() {
    timeout(Duration::from_secs(8), async {
        let http = listener().await;
        let gateway = listener().await;
        let initial = installed(&http, &gateway).await;
        let ledger = &initial.ingress()[0];
        let dir = ledger.path().unwrap().parent().unwrap().to_owned();
        let plugin = initial.qq.as_ref().unwrap();
        let config = Arc::new(plugin.config().clone());
        let event = |id: &str, group: &str| {
            json!({"op":0,"t":"GROUP_AT_MESSAGE_CREATE","s":8,
            "d":{"group_openid":group,"id":id,"author":{"member_openid":"sender"}}})
        };
        let original_time = chrono::Utc::now() - chrono::Duration::minutes(10);
        let mut legacy = event("legacy", "target");
        legacy["d"]["msg_seq"] = json!(7);
        let mut old = plugin.classify(QQ_OFFICIAL_SOURCE, &legacy).unwrap();
        old.source_event_revision = Some("8".into());
        old.received_at = original_time;
        let old_id = ledger
            .record(QQ_OFFICIAL_SOURCE, &old, &legacy)
            .unwrap()
            .event_id();
        ledger.ack(old_id, "original-disposition").unwrap();
        let mut expired = event("expired", "expired-group");
        expired["d"]["timestamp"] = json!(chrono::Utc::now() - chrono::Duration::minutes(61));
        let recent = event("current", "recent-group");
        for raw in [&expired, &recent] {
            let mut envelope = plugin.classify(QQ_OFFICIAL_SOURCE, raw).unwrap();
            envelope.received_at = original_time;
            ledger.record(QQ_OFFICIAL_SOURCE, &envelope, raw).unwrap();
        }
        drop(initial);

        let adapters = Adapters::build(AdapterDeps {
            data_dir: dir.clone(),
            qq: Some(config),
            ..Default::default()
        })
        .unwrap();
        let plugin = adapters.qq.as_ref().unwrap();
        // The acknowledged group predates this process and no gateway replay
        // has warmed the passive-reply cache yet.
        assert!(plugin.replies().get("target").is_none());
        assert!(plugin.resolve_reply(QQ_OFFICIAL_KIND_CHANNEL, "target").is_none());
        let cancel = CancellationToken::new();
        let monitor = adapters.run_ingress(cancel.clone()).await.pop().unwrap();
        let (mut socket, _) = tokio::join!(
            connect(&gateway),
            respond(
                &http,
                "POST /app/getAppAccessToken",
                Some((200, r#"{"access_token":"local-token","expires_in":7200}"#))
            )
        );
        assert_eq!(receive(&mut socket).await["op"], 2);
        frame(
            &mut socket,
            json!({"op":0,"t":"READY","s":1,"d":{"session_id":"new"}}),
        )
        .await;
        for (s, mut raw) in [(2, legacy.clone()), (3, expired), (4, recent)] {
            raw["s"] = json!(s);
            raw["d"]["timestamp"] = json!(chrono::Utc::now());
            frame(&mut socket, raw).await;
        }
        while receive(&mut socket).await["d"] != 4 {}
        for (group, id) in [("target", "legacy"), ("recent-group", "current")] {
            let target = plugin.resolve_reply(QQ_OFFICIAL_KIND_GROUP, group).unwrap();
            assert_eq!(
                plugin.describe(&target, "answer").unwrap().params["msg_id"],
                id
            );
            assert_eq!(plugin.replies().get(group).unwrap().at, original_time);
        }
        assert!(plugin.replies().get("expired-group").is_none());
        let ledger = &adapters.ingress()[0];
        assert_eq!(ledger.pending_count().unwrap(), 2);
        let stored = ledger.event(old_id).unwrap().unwrap();
        assert_eq!(stored.raw, legacy);
        assert_eq!(
            stored.disposition_ref.as_deref(),
            Some("original-disposition")
        );

        // A different business revision can equal the legacy gateway sequence.
        legacy["s"] = json!(5);
        legacy["d"]["msg_seq"] = json!(8);
        frame(&mut socket, legacy.clone()).await;
        respond(
            &http,
            "GET /v2/groups/target/info",
            Some((200, r#"{"group_openid":"target","group_name":"历史测试群"}"#)),
        )
        .await;
        while receive(&mut socket).await["d"] != 5 {}
        cancel.cancel();
        monitor.await.unwrap().unwrap();
        let pending = ledger.unacked(0, 10).unwrap();
        assert_eq!(pending.len(), 3);
        assert_eq!(pending[2].raw, legacy);
        drop(adapters);
        std::fs::remove_dir_all(dir).unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn incomplete_send_keeps_the_private_answer_and_handle_without_printing_them() {
    timeout(Duration::from_secs(5), async {
        let http = listener().await;
        let adapters = installed(&http, &listener().await).await;
        let dir = adapters.ingress()[0]
            .path()
            .unwrap()
            .parent()
            .unwrap()
            .to_owned();
        let plugin = adapters.qq.as_ref().unwrap();
        let target = plugin
            .resolve_reply(QQ_OFFICIAL_KIND_PRIVATE, "user")
            .unwrap();
        let dispatch = plugin.describe(&target, "reply").unwrap();
        let retract = plugin
            .resolve_reply(QQ_OFFICIAL_KIND_RETRACT, "user")
            .unwrap();
        let (sent, _) = tokio::join!(
            plugin.dispatch(&dispatch, "first"),
            respond(
                &http,
                "POST /v2/users/user/messages",
                Some((200, r#"{"id":"first","timestamp":"2026-07-21T10:00:00Z"}"#))
            )
        );
        assert!(sent.unwrap().accepted);
        let (refused, _) = tokio::join!(
            plugin.dispatch(&dispatch, "refused"),
            respond(
                &http,
                "POST /v2/users/user/messages",
                Some((200, r#"{"code":40034005}"#))
            )
        );
        assert!(!refused.unwrap().accepted);
        let stale = plugin.describe(&retract, "").unwrap();
        assert_eq!(stale.params["message_id"], "first");
        let body = json!({"id":"private-handle", "trace_id":"private-trace",
            "data":{"message_audit":{"audit_id":"private-audit"}},"echo":"private-field"});
        let text = body.to_string();
        let (result, _) = tokio::join!(
            plugin.dispatch(&dispatch, "reply"),
            respond(&http, "POST /v2/users/user/messages", Some((200, &text)))
        );
        let error = result.as_ref().unwrap_err();
        assert!(matches!(
            plugin.describe(&retract, ""),
            Err(ChannelError::UnresolvedReply { .. })
        ));
        assert!(matches!(
            plugin.dispatch(&stale, "").await,
            Err(ChannelError::UnresolvedReply { .. })
        ));
        assert!(!format!("{error} {error:?}").contains("private-"));
        let ChannelError::Unknown {
            response: Some(response),
            ..
        } = error
        else {
            panic!("no uncertain response")
        };
        assert_eq!(
            response.provider_message_id.as_deref(),
            Some("private-handle")
        );
        assert_eq!(response.http_status, 200);
        let (outcome, answer, verdict) = classify_dispatch(dispatch.action, result);
        assert!(matches!(outcome, LiveOutcome::Unknown { .. }));
        assert!(verdict.is_none());
        assert_eq!(answer.as_ref(), Some(&body));
        let mut document = all_skipped("offline");
        document.receipts[1].outcome = outcome;
        document.receipts[1].answer = answer;
        assert!(
            !shipped_path_failures(&document)
                .join(" ")
                .contains("private-")
        );
        let path = dir.join("evidence.json");
        assert!(write_document(&document, Some(&path), &["private-field"]).is_err());
        assert!(!path.exists());
        write_document(&document, Some(&path), &["local-token"]).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["receipts"][1]["answer"], body);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        drop(adapters);
        std::fs::remove_dir_all(dir).unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn resume_durably_admits_the_first_gap_event_once_and_replies_to_the_right_group() {
    timeout(Duration::from_secs(10), async {
        let http = listener().await;
        let gateway = listener().await;
        let adapters = installed(&http, &gateway).await;
        let dir = adapters.ingress()[0].path().unwrap().parent().unwrap().to_owned();
        let cancel = CancellationToken::new();
        let monitor = adapters.run_ingress(cancel.clone()).await.pop().unwrap();
        let mut socket = connect(&gateway).await;
        let identify = receive(&mut socket).await;
        assert_eq!(identify["op"], 2);
        assert_ne!(identify["d"]["intents"].as_u64().unwrap() & (1 << 25), 0);
        frame(&mut socket, json!({"op":0,"t":"READY","s":1,"d":{"session_id":"session"}})).await;
        // Reject a real insert. Neither the cursor nor the reply cache may move.
        let db = rusqlite::Connection::open(adapters.ingress()[0].path().unwrap()).unwrap();
        db.execute_batch("CREATE TRIGGER fail_ingress BEFORE INSERT ON adapter_ingress
            BEGIN SELECT RAISE(ABORT, 'offline write failure'); END;").unwrap();
        let event = |seq, id, group, kind| json!({"op":0,"s":seq,"t":kind,"d":{
            "id":id,"group_openid":group,"author":{"member_openid":"member"},"content":"question"
        }});
        let first = event(2, "first", "target", "GROUP_AT_MESSAGE_CREATE");
        let plugin = adapters.qq.as_ref().unwrap();
        let stale_target = plugin.resolve_reply(QQ_OFFICIAL_KIND_CHANNEL, "target").unwrap();
        let stale_dispatch = plugin.describe(&stale_target, "reply").unwrap();
        frame(&mut socket, first.clone()).await;
        respond(
            &http,
            "GET /v2/groups/target/info",
            Some((200, r#"{"group_openid":"target","group_name":"目标测试群"}"#)),
        )
        .await;
        let mut socket = connect(&gateway).await;
        let resume = receive(&mut socket).await;
        assert_eq!(resume["op"], 6);
        assert_eq!(resume["d"]["session_id"], "session");
        assert_eq!(resume["d"]["seq"], 1);
        assert_eq!(load_cursor(&cursor_path(&dir, "qq:fixture")).await.seq, Some(1));
        assert!(adapters.qq.as_ref().unwrap().replies().get("target").is_none());
        db.execute_batch("DROP TRIGGER fail_ingress").unwrap();
        frame(&mut socket, first.clone()).await;
        frame(&mut socket, event(3, "latest", "target", "GROUP_MESSAGE_CREATE")).await;
        let malformed = event(4, "", "target", "GROUP_AT_MESSAGE_CREATE");
        frame(&mut socket, malformed.clone()).await;
        frame(&mut socket, malformed.clone()).await;
        frame(&mut socket, event(5, "other", "neighbor", "GROUP_MESSAGE_CREATE")).await;
        respond(
            &http,
            "GET /v2/groups/neighbor/info",
            Some((200, r#"{"group_openid":"neighbor","group_name":"邻居测试群"}"#)),
        )
        .await;
        frame(&mut socket, event(6, "first", "target", "GROUP_AT_MESSAGE_CREATE")).await;
        let mut late = event(7, "late", "target", "GROUP_MESSAGE_CREATE");
        late["d"]["timestamp"] = json!(chrono::Utc::now() - chrono::Duration::minutes(1));
        frame(&mut socket, late.clone()).await;
        frame(&mut socket, json!({"op":0,"s":8,"t":"RESUMED","d":""})).await;
        while receive(&mut socket).await["d"] != 8 {}
        cancel.cancel();
        monitor.await.unwrap().unwrap();
        assert_eq!(load_cursor(&cursor_path(&dir, "qq:fixture")).await.seq, Some(8));
        let (count, body): (i64, String) = db.query_row("SELECT count(*), body FROM adapter_ingress_missing_id", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(count, 1);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), malformed);
        drop(db);
        let envelope = plugin.classify(QQ_OFFICIAL_SOURCE, &first).unwrap();
        let staged = plugin.staged_text(&envelope);
        assert!(
            staged.contains("QQ 群「目标测试群」 · 会话 audience=qqo-group id=target"),
            "{staged}"
        );
        // The speaker's OpenID is visible alongside the group OpenID. Copying
        // it into a room send must not become a proactive publication.
        assert!(plugin.resolve_reply(QQ_OFFICIAL_KIND_GROUP, "member").is_none());
        assert!(plugin.resolve_reply(QQ_OFFICIAL_KIND_CHANNEL, "member").is_none());
        assert!(plugin.resolve_reply(QQ_OFFICIAL_KIND_GROUP, "unseen").is_some());
        assert!(plugin.resolve_reply(QQ_OFFICIAL_KIND_CHANNEL, "target").is_none());
        assert!(matches!(plugin.describe(&stale_target, "reply"), Err(ChannelError::Rejected { .. })));
        assert!(matches!(plugin.dispatch(&stale_dispatch, "reply").await, Err(ChannelError::Rejected { .. })));
        let target = plugin.resolve_reply(QQ_OFFICIAL_KIND_GROUP, "target").unwrap();
        let dispatch = plugin.describe(&target, "reply").unwrap();
        let (send, request) = tokio::join!(plugin.dispatch(&dispatch, "reply"), respond(&http, "POST /v2/groups/target/messages", Some((200, r#"{"id":"out","timestamp":"2026-07-21T10:00:00+08:00"}"#))));
        assert_eq!(request["msg_id"], "latest");
        assert_eq!(request["msg_seq"], dispatch.params["msg_seq"]);
        // A second reply to the same message is not a repeat of the first.
        let second = plugin.describe(&target, "more").unwrap();
        assert_eq!(second.params["msg_id"], "latest");
        assert!(second.params["msg_seq"].as_u64() > dispatch.params["msg_seq"].as_u64());
        let (outcome, raw, verdict) = classify_dispatch(dispatch.action, send);
        assert_eq!(verdict.as_ref().unwrap().provider_message_id.as_deref(), Some("out"));
        assert_eq!(outcome, LiveOutcome::Accepted { code: None, http_status: Some(200) });
        let mut doc = all_skipped("offline");
        doc.receipts[1].outcome = outcome;
        doc.receipts[1].answer = raw;
        doc.receipts[1].plugin_verdict = verdict;
        assert!(bookkeeping_violations(&doc, &[]).is_empty());
        let target = plugin.resolve_reply(QQ_OFFICIAL_KIND_RETRACT, "target").unwrap();
        let retract = plugin.describe(&target, "").unwrap();
        let (deleted, _) = tokio::join!(plugin.dispatch(&retract, ""), respond(&http, "DELETE /v2/groups/target/messages/out", Some((200, ""))));
        assert_eq!(classify_dispatch(retract.action, deleted).0, LiveOutcome::Accepted { code: None, http_status: Some(200) });
        drop(adapters);
        let ledger = open_ledger(&dir, QQ_OFFICIAL_CHANNEL_ID, "qq:fixture").unwrap();
        let pending = ledger.unacked(0, 10).unwrap();
        assert_eq!(pending.len(), 4);
        assert_eq!(pending[2].envelope.message_id, "other");
        assert_eq!(pending[3].raw, late);
        assert_eq!(pending[0].raw, first);
        assert_eq!(pending[0].envelope.actor.platform_id, "member");
        assert_eq!(pending[0].envelope.reply_target.as_ref().unwrap().id, "target");
        drop(ledger);
        std::fs::remove_dir_all(dir).unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn a_close_that_forbids_resume_starts_a_new_session() {
    timeout(Duration::from_secs(20), async {
        let http = listener().await;
        let gateway = listener().await;
        let adapters = installed(&http, &gateway).await;
        let dir = adapters.ingress()[0].path().unwrap().parent().unwrap().to_owned();
        let cancel = CancellationToken::new();
        let monitor = adapters.run_ingress(cancel.clone()).await.pop().unwrap();
        // 4009 keeps the session, 4013 ends it, 4914 forbids a connection.
        for (expected, code) in [(2, 4009_u16), (6, 4013), (2, 4914)] {
            let mut socket = connect(&gateway).await;
            assert_eq!(receive(&mut socket).await["op"], expected);
            frame(&mut socket, json!({"op":0,"t":"READY","s":1,"d":{"session_id":"session"}})).await;
            socket
                .close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                    code: code.into(),
                    reason: "".into(),
                }))
                .await
                .unwrap();
        }
        // The next attempt would come after four seconds.
        assert!(timeout(Duration::from_secs(6), gateway.accept()).await.is_err());
        cancel.cancel();
        monitor.await.unwrap().unwrap();
        // A restart right after a reply does not use its number again.
        let ledger = adapters.ingress()[0].clone();
        assert_eq!((ledger.next_reply_number("m").unwrap(), ledger.next_reply_number("m").unwrap()), (1, 2));
        drop((ledger, adapters));
        let ledger = open_ledger(&dir, QQ_OFFICIAL_CHANNEL_ID, "qq:fixture").unwrap();
        assert_eq!(ledger.next_reply_number("m").unwrap(), 3);
        drop(ledger);
        std::fs::remove_dir_all(dir).unwrap();
    }).await.unwrap();
}

/// The platform says whom a mention means. The subject reads that, not an
/// opaque id it could take for its own.
#[tokio::test]
async fn a_mention_says_whether_it_means_the_bot() {
    let adapters = installed(&listener().await, &listener().await).await;
    let plugin = adapters.qq.as_ref().unwrap();
    let staged = |content: &str, mentions: Value, quoted: Value| {
        let raw = json!({"t":"GROUP_MESSAGE_CREATE", "d":{"id":"in", "group_openid":"room", "content":content,
            "author":{"member_openid":"SPEAKER", "username":"三鲜", "member_nickname":"焖子"},
            "mentions":mentions, "msg_elements":quoted}});
        let envelope = plugin.classify(QQ_OFFICIAL_SOURCE, &raw).unwrap();
        plugin.staged_text(&envelope)
    };
    let person = |id: &str, name: &str, you: bool| json!({"member_openid":id, "username":name, "is_you":you, "scope":"single"});

    let other = staged("<@OTHER>", json!([person("OTHER", "拉康", false)]), json!(null));
    assert!(
        other.contains("三鲜（群名片 焖子，ID SPEAKER） · @ 了拉康（ID OTHER），没有 @ 你")
            && other.ends_with("] @拉康"),
        "{other}"
    );

    let own = staged("<@BOT> 在吗", json!([person("BOT", "助手", true)]), json!([{"content":"原话"}]));
    assert!(
        own.contains(" · @ 了你 ·")
            && !own.contains("BOT")
            && own.ends_with("@助手 在吗（引用的原话，原作者待核对：「原话」）"),
        "{own}"
    );

    let correction = staged("是别人说的", json!(null), json!([{"content":"甲".repeat(300)}]));
    assert!(correction.chars().take(240).collect::<String>().contains("是别人说的"));
    let raw = json!({"t":"GROUP_MESSAGE_CREATE", "d":{"id":"fwd", "group_openid":"room",
        "author":{"member_openid":"SPEAKER"}, "message_type":102, "content":"甲：明天考试"}});
    let envelope = plugin.classify(QQ_OFFICIAL_SOURCE, &raw).unwrap();
    assert_eq!(envelope.content.segments[0].kind, "merged_forward");
    let shown = plugin.staged_text(&envelope);
    assert!(shown.contains("合并转发") && shown.matches("甲：明天考试").count() == 1, "{shown}");

    let all = staged("开会", json!([{"scope":"all", "is_you":true, "username":"全体成员"}]), json!(null));
    assert!(all.contains("@ 了全体成员 ·"), "{all}");

    // Typing a name is not a mention; an unmentioned group message says so explicitly.
    let plain_group = staged("@助手 在吗", json!(null), json!(null));
    assert!(!plain_group.contains("@ 了") && plain_group.contains("群里普通发言，没有 @ 你"), "{plain_group}");

    // Quote author resolution via AdapterIngress msg_idx (other member) and outbound ext_info.ref_idx (own account).
    let ledger = &adapters.ingress()[0];
    let prior_raw = json!({"t":"GROUP_MESSAGE_CREATE", "d":{"id":"prior-1", "group_openid":"room",
        "content":"我在准备论文", "author":{"member_openid":"UID_ZHOUMING", "username":"周明"},
        "message_scene":{"ext":["msg_idx=REFIDX_PEER_1"]}}});
    let prior_env = plugin.classify(QQ_OFFICIAL_SOURCE, &prior_raw).unwrap();
    ledger.record(QQ_OFFICIAL_SOURCE, &prior_env, &prior_raw).unwrap();
    let reply_to_peer = json!({"t":"GROUP_MESSAGE_CREATE", "d":{"id":"reply-peer", "group_openid":"room",
        "content":"那你现在打算怎么走", "author":{"member_openid":"UID_LINQING", "username":"林青"},
        "message_scene":{"ext":["ref_msg_idx=REFIDX_PEER_1"]},
        "msg_elements":[{"content":"我在准备论文"}]}});
    let reply_peer_staged = plugin.staged_text(&plugin.classify(QQ_OFFICIAL_SOURCE, &reply_to_peer).unwrap());
    assert!(
        reply_peer_staged.ends_with("（引用了 周明（ID UID_ZHOUMING） 的原话：「我在准备论文」）"),
        "{reply_peer_staged}"
    );

    ledger
        .record_message_ref(
            "room",
            "REFIDX_OWN_1",
            &shenko_channel_adapters::ingress::MessageRefAuthor {
                is_own_account: true,
                platform_id: String::new(),
                display_name: None,
                alias: None,
                short_message_id: Some("out-1".into()),
            },
        )
        .unwrap();
    let reply_to_own = json!({"t":"GROUP_MESSAGE_CREATE", "d":{"id":"reply-own", "group_openid":"room",
        "content":"你刚才说的方案很清楚", "author":{"member_openid":"UID_LINQING", "username":"林青"},
        "message_scene":{"ext":["ref_msg_idx=REFIDX_OWN_1"]},
        "msg_elements":[{"content":"刚才那个方案分三步"}]}});
    let reply_own_staged = plugin.staged_text(&plugin.classify(QQ_OFFICIAL_SOURCE, &reply_to_own).unwrap());
    assert!(
        reply_own_staged.ends_with("（引用了你之前的原话：「刚才那个方案分三步」）"),
        "{reply_own_staged}"
    );
}

/// One message can quote another and carry a picture; both are optional and
/// name messages of the same conversation only.
#[tokio::test]
async fn a_quote_and_a_picture_reach_the_wire() {
    timeout(Duration::from_secs(5), async {
        let http = listener().await;
        let adapters = installed(&http, &listener().await).await;
        let plugin = adapters.qq.as_ref().unwrap();
        let ledger = &adapters.ingress()[0];
        // A typed line in a forwarded message cannot name another host.
        let forward = "[群聊的聊天记录]\n[附件1] 类型:图片 文件名:a.jpg 大小:1KB URL:https://multimedia.nt.qq.com.cn/a?rkey=1\n[附件1] 类型:图片 文件名:b.jpg URL:https://evil.example/b";
        let raw = json!({"t":"GROUP_MESSAGE_CREATE", "d":{"id":"in", "group_openid":"room", "content":forward, "message_type":102,
            "author":{"member_openid":"SPEAKER"}, "message_scene":{"ext":["msg_idx=REFIDX_1"]},
            "msg_elements":[{"attachments":[{"content_type":"image/png", "filename":"q.png", "url":"https://multimedia.nt.qq.com.cn/q"}]}]}});
        let envelope = plugin.classify(QQ_OFFICIAL_SOURCE, &raw).unwrap();
        let names: Vec<_> = envelope.attachments.iter().map(|item| item.name.clone().unwrap()).collect();
        assert_eq!(names, ["a.jpg", "引用的图片 q.png"]);
        assert!(!envelope.content.text.contains("rkey"), "{}", envelope.content.text);
        ledger.record(QQ_OFFICIAL_SOURCE, &envelope, &raw).unwrap();
        let staged = plugin.staged_text(&envelope);
        let short = staged.split_once("message_id=").unwrap().1[..8].to_owned();

        let room = |quote: Option<&str>, image: Option<&str>| plugin.resolve_reply(QQ_OFFICIAL_KIND_GROUP, "room").unwrap()
            .with_message_reference(quote.map(Into::into)).with_image(image.map(Into::into));
        let forwarded = plugin.describe(&room(None, Some(&short)), "").unwrap();
        assert_eq!(forwarded.attachments[0].locator.params.as_ref().unwrap()["attachment_id"], "forward-qq-0");
        assert!(forwarded.params.get("message_reference").is_none());
        let sample_hex = "a".repeat(64);
        for raw_ref in [format!("blake3:{sample_hex}"), format!("/objects/{sample_hex}")] {
            let cas = plugin.describe(&room(None, Some(&raw_ref)), "").unwrap();
            assert_eq!(cas.attachments[0].locator.kind, shenko_types::channel::STORED_OBJECT_LOCATOR);
            assert_eq!(cas.attachments[0].locator.params.as_ref().unwrap()["digest"], format!("blake3:{sample_hex}"));
        }
        assert!(plugin.describe(&room(None, Some("blake3:short")), "").is_err());
        assert!(plugin.describe(&room(None, Some("/objects/../etc/passwd")), "").is_err());
        assert!(plugin.describe(&room(Some("00000000"), None), "x").is_err());
        let elsewhere = plugin.resolve_reply(QQ_OFFICIAL_KIND_GROUP, "hall").unwrap().with_message_reference(Some(short.clone()));
        let refused = plugin.describe(&elsewhere, "x").unwrap_err().to_string();
        assert!(refused.contains("在另一个会话 id=room，不在 id=hall"), "{refused}");

        let dispatch = plugin.describe(&room(Some(&short), Some("https://example.com/p.png")), "**看**").unwrap();
        let (sent, (upload, message)) = tokio::join!(plugin.dispatch(&dispatch, "**看**"), async {
            let upload = respond(&http, "POST /v2/groups/room/files", Some((200, r#"{"file_info":"file"}"#))).await;
            (upload, respond(&http, "POST /v2/groups/room/messages", Some((200, r#"{"id":"out","timestamp":"2026-07-21T10:00:00+08:00","ext_info":{"ref_idx":"REFIDX_DISPATCHED_1"}}"#))).await)
        });
        assert!(sent.unwrap().accepted);
        assert!(
            ledger
                .lookup_message_ref("room", "REFIDX_DISPATCHED_1")
                .unwrap()
                .is_some_and(|author| author.is_own_account)
        );
        assert_eq!(upload["url"], "https://example.com/p.png");
        assert_eq!((&message["msg_type"], &message["media"]["file_info"], &message["content"], &message["message_reference"]["message_id"]),
            (&json!(7), &json!("file"), &json!("看"), &json!("REFIDX_1")));
        let dir = ledger.path().unwrap().parent().unwrap().to_owned();
        drop(adapters);
        std::fs::remove_dir_all(dir).unwrap();
    }).await.unwrap();
}

fn operation(
    plugin: &QqOfficialChannel,
    name: &str,
    params: Value,
) -> shenko_types::channel::ChannelDispatch {
    let op = plugin
        .operations()
        .iter()
        .find(|op| op.name == name)
        .unwrap();
    op.validate_params(&params)
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    let target = plugin.resolve_operation(op, &params).unwrap();
    plugin
        .describe(
            &target,
            &shenko_types::channel::channel_operation_content(name, &params),
        )
        .unwrap()
}

const SENT: &str = r#"{"id":"sent","timestamp":"2026-07-21T10:00:00+08:00"}"#;

async fn round_trip(
    plugin: &QqOfficialChannel,
    http: &TcpListener,
    name: &str,
    params: Value,
    path: &str,
) -> Value {
    let dispatch = operation(plugin, name, params);
    let reply = if dispatch.action == ChannelAction::Send {
        SENT
    } else {
        "{}"
    };
    let (receipt, body) = timeout(Duration::from_secs(4), async {
        tokio::join!(
            plugin.dispatch(&dispatch, ""),
            respond(http, path, Some((200, reply)))
        )
    })
    .await
    .unwrap_or_else(|_| panic!("{name} 未完成请求"));
    assert!(receipt.unwrap().accepted, "{name}");
    body
}

#[tokio::test]
async fn listen_matches_rich_and_media_publications_without_reinterpreting_plain_replies() {
    use shenko_types::inbox::{InboxEvent, InboxEventKind};
    use shenko_types::output::{ParticipationSpec, ParticipationState};
    let http = listener().await;
    let adapters = cold_start(&http, &listener().await);
    let plugin = adapters.qq.as_ref().unwrap();
    let dir = adapters.ingress()[0]
        .path()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    let raw = json!({"op":0,"s":1,"t":"GROUP_AT_MESSAGE_CREATE","d":{
        "id":"quiet","group_openid":"room","author":{"member_openid":"peer"},"content":"请暂时停发"}});
    let event = InboxEvent {
        event_id: shenko_types::ids::EntityId::new(),
        kind: InboxEventKind::Message,
        payload: json!(plugin.classify(QQ_OFFICIAL_SOURCE, &raw).unwrap()),
        created_at: chrono::Utc::now(),
        source: QQ_OFFICIAL_SOURCE.into(),
    };
    let spec = ParticipationSpec {
        event_id: event.event_id,
        state: ParticipationState::Listen,
        reason: "本会话要求停发".into(),
    };
    let listen = spec.target(&event).unwrap();
    let private = json!({"op":0,"t":"C2C_MESSAGE_CREATE","d":{
        "id":"quiet-private","author":{"user_openid":"peer"},"content":"请暂时停发"}});
    let private_target = spec.target(&InboxEvent {
        payload: json!(plugin.classify(QQ_OFFICIAL_SOURCE, &private).unwrap()),
        ..event
    }).unwrap();
    let stream = plugin.operations().iter().find(|op| op.name == "send_stream_message").unwrap();
    let stream_target = plugin.resolve_operation(stream, &json!({"user_openid":"peer"})).unwrap();
    assert_eq!(stream_target.kind, private_target.kind);
    assert_eq!(stream_target.id, private_target.id);
    for (name, params) in [
        (
            "send_markdown",
            json!({"scope":"group","target_id":"room","markdown":{"content":"**通知**"}}),
        ),
        (
            "send_media",
            json!({"scope":"group","target_id":"room","media_type":"file","source":"/home/notice"}),
        ),
    ] {
        let op = plugin
            .operations()
            .iter()
            .find(|op| op.name == name)
            .unwrap();
        let target = plugin.resolve_operation(op, &params).unwrap();
        // 与 Store::publication_admission 的停发键完全一致。
        assert_eq!(
            (
                &target.channel,
                &target.account,
                &target.tenant,
                &target.kind,
                &target.id
            ),
            (
                &listen.channel,
                &listen.account,
                &listen.tenant,
                &listen.kind,
                &listen.id
            )
        );
        let content = shenko_types::channel::channel_operation_content(name, &params);
        let dispatch = plugin.describe(&target, &content).unwrap();
        assert_eq!(dispatch.platform_action, name);
        assert_eq!(dispatch.conversation.as_deref(), Some("room"));
        let plain = plugin
            .resolve_reply(QQ_OFFICIAL_KIND_GROUP, "room")
            .unwrap();
        let reply = plugin.describe(&plain, &content).unwrap();
        assert_ne!(reply.platform_action, name);
        assert!(reply.attachments.is_empty());
        let mut stale = target;
        stale.kind = "qqo-platform".into();
        assert!(plugin.describe(&stale, &content).is_err());
    }
    drop(adapters);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn interactive_messages_and_stream_keep_the_platform_reply_context() {
    let http = listener().await;
    let adapters = installed(&http, &listener().await).await;
    let plugin = adapters.qq.as_ref().unwrap();
    let dir = adapters.ingress()[0]
        .path()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    let keyboard = json!({"content":{"rows":[{"buttons":[{"id":"go","render_data":{"label":"继续"},"action":{"type":1,"data":"next"}}]}]}});
    let native = json!({"content":"**标题**\n  正文  "});
    let body=round_trip(plugin,&http,"send_markdown",json!({"scope":"group","target_id":"room","markdown":native,"keyboard":keyboard,"msg_id":"prev","msg_seq":2,"message_reference":{"message_id":"quote"}}),"POST /v2/groups/room/messages").await;
    assert_eq!(
        body,
        json!({"msg_type":2,"markdown":native,"keyboard":keyboard,"msg_id":"prev","msg_seq":2,"message_reference":{"message_id":"quote"}})
    );
    let template =
        json!({"custom_template_id":"tpl","params":[{"key":"title","values":["a","b"]}]});
    let body=round_trip(plugin,&http,"send_markdown",json!({"scope":"private","target_id":"peer","markdown":template,"keyboard":{"id":"kb"},"event_id":"ev"}),"POST /v2/users/peer/messages").await;
    assert_eq!(
        body,
        json!({"msg_type":2,"markdown":template,"keyboard":{"id":"kb"},"event_id":"ev"})
    );
    let ark = json!({"template_id":23,"kv":[{"key":"entry","obj":[{"obj_kv":[{"key":"key","value":"v"}]}]}]});
    assert_eq!(
        round_trip(
            plugin,
            &http,
            "send_ark",
            json!({"scope":"group","target_id":"room","ark":ark}),
            "POST /v2/groups/room/messages"
        )
        .await,
        json!({"msg_type":3,"ark":ark})
    );
    let embed = json!({"title":"标题","thumbnail":{"url":"https://example.org/image"},"fields":[{"name":"条目"}]});
    assert_eq!(
        round_trip(
            plugin,
            &http,
            "send_embed",
            json!({"scope":"channel","target_id":"ch","embed":embed}),
            "POST /channels/ch/messages"
        )
        .await,
        json!({"embed":embed})
    );
    let mut part = json!({"user_openid":"peer","content":"甲","msg_type":0,"msg_id":"orig","msg_seq":2,"stream":{"state":1,"index":0}});
    let first = operation(plugin, "send_stream_message", part.clone());
    let (sent, body) = tokio::join!(
        plugin.dispatch(&first, ""),
        respond(
            &http,
            "POST /v2/users/peer/stream_messages",
            Some((200, SENT))
        )
    );
    assert_eq!(
        body,
        json!({"content_raw":"甲","content_type":"text","input_state":1,"index":0,"msg_id":"orig","msg_seq":2})
    );
    part["stream"] = json!({"state":10,"index":1,"id":sent.unwrap().provider_message_id});
    part["msg_type"] = json!(2);
    assert_eq!(
        round_trip(
            plugin,
            &http,
            "send_stream_message",
            part,
            "POST /v2/users/peer/stream_messages"
        )
        .await,
        json!({"content_raw":"甲","content_type":"markdown","input_state":10,"index":1,"stream_msg_id":"sent","msg_id":"orig","msg_seq":2})
    );
    let notify = operation(
        plugin,
        "send_input_notify",
        json!({"user_openid":"peer","input_second":5}),
    );
    let (receipt, body) = tokio::join!(
        plugin.dispatch(&notify, ""),
        respond(
            &http,
            "POST /v2/users/peer/messages",
            Some((
                200,
                r#"{"id":"indicator","timestamp":"2026-07-21T10:00:00+08:00"}"#
            ))
        )
    );
    assert!(receipt.unwrap().accepted);
    assert_eq!(
        body,
        json!({"msg_type":6,"input_notify":{"input_type":1,"input_second":5}})
    );
    let retract = plugin
        .resolve_reply(QQ_OFFICIAL_KIND_RETRACT, "peer")
        .unwrap();
    assert_eq!(
        plugin.describe(&retract, "").unwrap().params["message_id"],
        "sent"
    );
    round_trip(
        plugin,
        &http,
        "retract_message",
        json!({"scope":"private","target_id":"peer","message_id":"sent"}),
        "DELETE /v2/users/peer/messages/sent",
    )
    .await;
    assert!(matches!(
        plugin.describe(&retract, ""),
        Err(ChannelError::UnresolvedReply { .. })
    ));
    drop(adapters);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn interaction_replays_once_without_replacing_msg_id() {
    let scenario = async {
        let http = listener().await;
        let gateway = listener().await;
        let adapters = installed(&http, &gateway).await;
        let ledger = &adapters.ingress()[0];
        let dir = ledger.path().unwrap().parent().unwrap().to_owned();
        let plugin = adapters.qq.as_ref().unwrap();
        let cancel = CancellationToken::new();
        let monitor = adapters.run_ingress(cancel.clone()).await.pop().unwrap();
        let mut socket = connect(&gateway).await;
        assert_ne!(
            receive(&mut socket).await["d"]["intents"].as_u64().unwrap() & (1 << 26),
            0
        );
        frame(
            &mut socket,
            json!({"op":0,"t":"READY","s":1,"d":{"session_id":"session"}}),
        )
        .await;
        frame(&mut socket,json!({"op":0,"t":"C2C_MESSAGE_CREATE","s":2,"d":{"id":"prev","author":{"user_openid":"peer"},"content":"正文"}})).await;
        let resolved =
            json!({"button_id":"button","button_data":"data\nextra","feature_id":"menu"});
        let mut event = json!({"op":0,"t":"INTERACTION_CREATE","s":3,"d":{"id":"button-event","type":11,"chat_type":2,"scene":"c2c","user_openid":"peer","data":{"resolved":resolved}}});
        frame(&mut socket, event.clone()).await;
        event["s"] = json!(4);
        frame(&mut socket, event).await;
        while receive(&mut socket).await["d"] != 4 {}
        let pending = ledger.unacked(0, 10).unwrap();
        assert_eq!(pending.len(), 2);
        let event = &pending[1].envelope;
        assert_eq!(event.message_id, "interaction:button-event");
        assert_eq!(event.conversation, event.reply_target.as_ref().unwrap().conversation);
        assert_eq!(event.actor.platform_id, "peer");
        let segment: Value =
            serde_json::from_str(event.content.segments[0].text.as_deref().unwrap()).unwrap();
        assert_eq!(segment["data"]["resolved"], resolved);
        assert!(plugin.staged_text(event).contains("button-event"));
        assert_eq!(plugin.replies().get("peer").unwrap().message_id, "prev");
        assert_eq!(
            round_trip(
                plugin,
                &http,
                "interaction_ack",
                json!({"interaction_id":segment["interaction_id"],"code":0}),
                "PUT /interactions/button-event"
            )
            .await,
            json!({"code":0})
        );
        cancel.cancel();
        monitor.await.unwrap().unwrap();
        drop(adapters);
        std::fs::remove_dir_all(dir).unwrap();
    };
    timeout(Duration::from_secs(8), scenario).await.unwrap();
}

#[tokio::test]
async fn media_upload_precedes_exactly_one_message_and_stops_on_refusal() {
    use shenko_channel_adapters::qq_official::api::{DIRECT_UPLOAD_LIMIT, MediaScope};
    let scenario = async {
        let http = listener().await;
        let adapters = installed(&http, &listener().await).await;
        let plugin = adapters.qq.as_ref().unwrap();
        let dir = adapters.ingress()[0]
            .path()
            .unwrap()
            .parent()
            .unwrap()
            .to_owned();
        for (kind, file_type, scope, path) in [
            ("image", 1, "private", "users"),
            ("video", 2, "group", "groups"),
            ("voice", 3, "private", "users"),
            ("file", 4, "group", "groups"),
        ] {
            let p = json!({"scope":scope,"target_id":"dest","source":"https://example.org/data","file_name":"doc.bin","media_type":kind,"caption":"说明","reply_to":"prev","msg_seq":file_type});
            let dispatch = operation(plugin, "send_media", p);
            let (receipt, (upload, send)) = tokio::join!(plugin.dispatch(&dispatch, ""), async {
                let upload = respond(
                    &http,
                    &format!("POST /v2/{path}/dest/files"),
                    Some((200, r#"{"file_info":"uploaded"}"#)),
                )
                .await;
                let send = respond(
                    &http,
                    &format!("POST /v2/{path}/dest/messages"),
                    Some((200, SENT)),
                )
                .await;
                (upload, send)
            });
            assert!(receipt.unwrap().accepted);
            assert_eq!(upload["file_type"], file_type);
            assert_eq!(upload["srv_send_msg"], false);
            if kind == "file" {
                assert_eq!(upload["file_name"], "doc.bin");
            }
            assert_eq!(
                send,
                json!({"msg_type":7,"media":{"file_info":"uploaded"},"content":"说明","msg_id":"prev","msg_seq":file_type})
            );
        }
        let scope = MediaScope::Group("dest".into());
        let (result, body) = tokio::join!(
            plugin.api().upload_media(&scope, b"abc", "doc.bin", 4),
            respond(
                &http,
                "POST /v2/groups/dest/files",
                Some((200, r#"{"file_info":"f"}"#))
            )
        );
        assert_eq!(result.unwrap().file_info, "f");
        assert_eq!(body["file_data"], "YWJj");
        let bytes = vec![1; DIRECT_UPLOAD_LIMIT + 1];
        let (result, body) = tokio::join!(
            plugin.api().upload_media(&scope, &bytes, "doc.bin", 4),
            respond(
                &http,
                "POST /v2/groups/dest/upload_prepare",
                Some((200, r#"{"upload_id":"up","block_size":"0","parts":[]}"#))
            )
        );
        assert!(result.is_err());
        assert_eq!(body["file_size"], bytes.len().to_string());
        let abnormal = r#"{"code":0,"err_code":1,"parts":[{"index":0,"presigned_url":"https://example.org/hidden"}],"message":"see https://example.org/?q-signature=hidden","access_token":"hidden"}"#;
        let (result, _) = tokio::join!(
            plugin.api().upload_media(&scope, &bytes, "doc.bin", 4),
            respond(
                &http,
                "POST /v2/groups/dest/upload_prepare",
                Some((202, abnormal))
            )
        );
        let error = result.unwrap_err();
        assert!(!format!("{error:?}").contains("hidden"));
        let QqApiError::UncertainResponse { response, .. } = error else {
            panic!("应保留未知回执")
        };
        assert_eq!(response.http_status, 202);
        assert_eq!(response.raw["parts"][0], json!({"index":0}));
        assert!(futures::FutureExt::now_or_never(http.accept()).is_none());
        drop(adapters);
        std::fs::remove_dir_all(dir).unwrap();
    };
    timeout(Duration::from_secs(12), scenario).await.unwrap();
}

#[tokio::test]
async fn platform_operations_keep_path_query_and_payload_separate() {
    let http = listener().await;
    let adapters = installed(&http, &listener().await).await;
    let plugin = adapters.qq.as_ref().unwrap();
    let dir = adapters.ingress()[0]
        .path()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    let menu = json!({"items":[{"name":"帮助","type":"send_message","send_message":"help"}]});
    let panel = json!({"items":[{"type":"command","name":"搜索"}]});
    let reaction = json!({"channel_id":"ch","message_id":"msg","type":1,"id":"star"});
    for (name, params, path, expected) in [
        ("menu_get", json!({}), "GET /v2/menu", Value::Null),
        (
            "menu_set",
            json!({"menu":menu}),
            "PUT /v2/menu",
            json!({"menu":menu}),
        ),
        (
            "panels_list",
            json!({"scope":"group","cursor":"x+y"}),
            "GET /v2/panels?cursor=x%2By&scope=group",
            Value::Null,
        ),
        (
            "panel_create",
            json!({"scope":"group","panel":panel}),
            "POST /v2/panels",
            json!({"scope":"group","panel":panel}),
        ),
        (
            "panel_get",
            json!({"panel_id":"p"}),
            "GET /v2/panels/p",
            Value::Null,
        ),
        (
            "panel_update",
            json!({"panel_id":"p","panel":panel}),
            "PUT /v2/panels/p",
            json!({"panel":panel}),
        ),
        (
            "panel_delete",
            json!({"panel_id":"p"}),
            "DELETE /v2/panels/p",
            Value::Null,
        ),
        (
            "announce_list",
            json!({"group_openid":"room"}),
            "GET /v2/groups/room/announces",
            Value::Null,
        ),
        (
            "guild_member",
            json!({"guild_id":"g","user_id":"person"}),
            "GET /guilds/g/members/person",
            Value::Null,
        ),
        (
            "guild_mute",
            json!({"guild_id":"g","user_id":"person","mute_seconds":"0"}),
            "PATCH /guilds/g/members/person/mute",
            json!({"mute_seconds":"0"}),
        ),
        (
            "guild_mute",
            json!({"guild_id":"g","mute_seconds":"1"}),
            "PATCH /guilds/g/mute",
            json!({"mute_seconds":"1"}),
        ),
        (
            "reaction_add",
            reaction.clone(),
            "PUT /channels/ch/messages/msg/reactions/1/star",
            json!({}),
        ),
        (
            "reaction_users",
            reaction.clone(),
            "GET /channels/ch/messages/msg/reactions/1/star",
            Value::Null,
        ),
        (
            "reaction_remove",
            reaction,
            "DELETE /channels/ch/messages/msg/reactions/1/star",
            Value::Null,
        ),
        (
            "channel_pin_add",
            json!({"channel_id":"ch","message_id":"msg"}),
            "PUT /channels/ch/pins/msg",
            json!({}),
        ),
        (
            "channel_pins_list",
            json!({"channel_id":"ch"}),
            "GET /channels/ch/pins",
            Value::Null,
        ),
        (
            "channel_schedule_create",
            json!({"channel_id":"ch","schedule":{"name":"日程"}}),
            "POST /channels/ch/schedules",
            json!({"schedule":{"name":"日程"}}),
        ),
        (
            "channel_thread_get",
            json!({"channel_id":"ch","thread_id":"thread"}),
            "GET /channels/ch/threads/thread",
            Value::Null,
        ),
        (
            "dms_create",
            json!({"recipient_id":"person","source_guild_id":"g"}),
            "POST /users/@me/dms",
            json!({"recipient_id":"person","source_guild_id":"g"}),
        ),
        (
            "dms_send",
            json!({"guild_id":"dm","content":"私信"}),
            "POST /dms/dm/messages",
            json!({"content":"私信"}),
        ),
        (
            "retract_message",
            json!({"scope":"group","target_id":"room","message_id":"msg"}),
            "DELETE /v2/groups/room/messages/msg",
            Value::Null,
        ),
        (
            "retract_message",
            json!({"scope":"channel","target_id":"ch","message_id":"msg","hidetip":true}),
            "DELETE /channels/ch/messages/msg?hidetip=true",
            Value::Null,
        ),
    ] {
        assert_eq!(
            round_trip(plugin, &http, name, params, path).await,
            expected,
            "{name}"
        );
    }
    let read = operation(plugin, "menu_get", json!({}));
    let write = operation(plugin, "menu_set", json!({"menu":menu}));
    let (read_failure, _) = tokio::join!(
        plugin.dispatch(&read, ""),
        respond(&http, "GET /v2/menu", None)
    );
    let (write_failure, _) = tokio::join!(
        plugin.dispatch(&write, ""),
        respond(&http, "PUT /v2/menu", None)
    );
    assert!(matches!(read_failure, Err(ChannelError::Rejected { .. })));
    assert!(matches!(write_failure, Err(ChannelError::Unknown { .. })));
    for (status, raw) in [
        (408, r#"{"message":"timeout"}"#),
        (400, r#"{"code":0}"#),
        (503, r#"{"err_code":123}"#),
    ] {
        let (result, _) = tokio::join!(
            plugin.dispatch(&write, ""),
            respond(&http, "PUT /v2/menu", Some((status, raw)))
        );
        let Err(ChannelError::Unknown {
            response: Some(response),
            ..
        }) = result
        else {
            panic!("HTTP {status} 不能确定写入结果")
        };
        assert_eq!(response.http_status, status);
        assert_eq!(response.raw, serde_json::from_str::<Value>(raw).unwrap());
    }
    let (result, _) = tokio::join!(
        plugin.dispatch(&write, ""),
        respond(
            &http,
            "PUT /v2/menu",
            Some((
                400,
                r#"{"err_code":40012010,"message":"denied","token":"hidden"}"#
            ))
        )
    );
    let refusal = result.unwrap();
    assert!(!refusal.accepted);
    assert_eq!(refusal.status, "400");
    assert_eq!(refusal.retcode, 40012010);
    assert_eq!(refusal.raw, json!({"err_code":40012010,"message":"denied"}));

    drop(adapters);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn mention_all_reaches_group_wire_rejects_private_and_enriches_platform_refusals() {
    timeout(Duration::from_secs(5), async {
        let http = listener().await;
        let adapters = installed(&http, &listener().await).await;
        let plugin = adapters.qq.as_ref().unwrap();
        assert!(plugin.capabilities().mention_all);

        // 1. Group send with mention_all=true renders <qqbot-at-everyone /> in wire content (msg_type=0)
        //    and never leaks internal mention_all flag onto the QQ wire JSON.
        let group_target = plugin
            .resolve_reply(QQ_OFFICIAL_KIND_GROUP, "room")
            .unwrap()
            .with_mention_all(true);
        let group_dispatch = plugin.describe(&group_target, "**通知** 明天开会").unwrap();
        let (sent, wire) = tokio::join!(
            plugin.dispatch(&group_dispatch, "**通知** 明天开会"),
            respond(
                &http,
                "POST /v2/groups/room/messages",
                Some((200, r#"{"id":"out-all","timestamp":"2026-07-21T10:00:00+08:00"}"#))
            )
        );
        assert!(sent.unwrap().accepted);
        assert_eq!(wire["msg_type"], 0);
        assert_eq!(wire["content"], "<qqbot-at-everyone /> 通知 明天开会");
        assert!(wire.get("mention_all").is_none());

        // 2. Group image send with mention_all=true preserves <qqbot-at-everyone /> in media caption.
        let media_target = plugin
            .resolve_reply(QQ_OFFICIAL_KIND_GROUP, "room")
            .unwrap()
            .with_image(Some("https://example.com/notice.png".into()))
            .with_mention_all(true);
        let media_dispatch = plugin.describe(&media_target, "请看附件").unwrap();
        let (sent, (_upload, media_wire)) = tokio::join!(
            plugin.dispatch(&media_dispatch, "请看附件"),
            async {
                let upload = respond(&http, "POST /v2/groups/room/files", Some((200, r#"{"file_info":"fi-all"}"#))).await;
                (
                    upload,
                    respond(
                        &http,
                        "POST /v2/groups/room/messages",
                        Some((200, r#"{"id":"out-media-all","timestamp":"2026-07-21T10:00:01+08:00"}"#))
                    ).await,
                )
            }
        );
        assert!(sent.unwrap().accepted);
        assert_eq!(media_wire["msg_type"], 7);
        assert_eq!(media_wire["content"], "<qqbot-at-everyone /> 请看附件");

        // 3. Private chat rejects mention_all=true cleanly without touching HTTP.
        let private_target = plugin
            .resolve_reply(QQ_OFFICIAL_KIND_PRIVATE, "user")
            .unwrap()
            .with_mention_all(true);
        let err = plugin.describe(&private_target, "hello").unwrap_err();
        match err {
            ChannelError::Rejected { detail, .. } => {
                assert!(detail.contains("私聊没有全体成员"), "{detail}");
            }
            other => panic!("expected Rejected for private mention_all, got {other:?}"),
        }
        let mut forged_private = plugin
            .describe(&plugin.resolve_reply(QQ_OFFICIAL_KIND_PRIVATE, "user").unwrap(), "hello")
            .unwrap();
        forged_private.params["mention_all"] = json!(true);
        let dispatch_err = plugin.dispatch(&forged_private, "hello").await.unwrap_err();
        assert!(matches!(dispatch_err, ChannelError::Rejected { ref detail, .. } if detail.contains("私聊没有全体成员")));
        assert!(futures::FutureExt::now_or_never(http.accept()).is_none());

        // 4. Platform refusals 40034142 (daily quota) and 40034143 (missing permission)
        //    keep untouched raw body and attach clear Chinese diagnostic detail.
        for (code, expected_phrase) in [
            (40034142_i64, "配额已用完"),
            (40034143_i64, "没有 @全体成员 权限"),
        ] {
            let body = json!({"err_code": code, "message": "platform refusal"});
            let text = body.to_string();
            let (result, _) = tokio::join!(
                plugin.dispatch(&group_dispatch, "测试通知"),
                respond(&http, "POST /v2/groups/room/messages", Some((400, &text)))
            );
            let receipt = result.unwrap();
            assert!(!receipt.accepted);
            assert_eq!(receipt.retcode, code);
            assert_eq!(receipt.raw, body);
            let detail = receipt.detail.as_deref().expect("enriched refusal hint");
            assert!(detail.contains(expected_phrase), "{code}: {detail}");
        }

        let dir = adapters.ingress()[0].path().unwrap().parent().unwrap().to_owned();
        drop(adapters);
        std::fs::remove_dir_all(dir).unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn web_pseudo_targets_are_rejected_with_webui_guidance_without_http() {
    timeout(Duration::from_secs(5), async {
        let http = listener().await;
        let adapters = installed(&http, &listener().await).await;
        let plugin = adapters.qq.as_ref().unwrap();

        for bad_id in ["web", "WEB", "webui", "owner", "local", "ui"] {
            assert!(
                plugin.resolve_reply(QQ_OFFICIAL_KIND_PRIVATE, bad_id).is_none(),
                "{bad_id} must not resolve"
            );
            let reason = plugin
                .resolve_reply_checked(QQ_OFFICIAL_KIND_PRIVATE, bad_id)
                .unwrap_err();
            assert!(
                reason.contains("不是 QQ 用户的 OpenID") && reason.contains("网页直聊回复不需要调用"),
                "{bad_id}: {reason}"
            );

            let forged = shenko_types::output::PublicationTarget::new(
                QQ_OFFICIAL_CHANNEL_ID,
                QQ_OFFICIAL_KIND_PRIVATE,
                bad_id,
                plugin.account_scope(),
            )
            .with_scope(None, Some(bad_id.to_string()));
            let describe_err = plugin.describe(&forged, "你好").unwrap_err();
            assert!(
                matches!(describe_err, ChannelError::Rejected { ref detail, .. } if detail.contains("网页直聊回复不需要调用")),
                "{bad_id}: {describe_err:?}"
            );
        }

        // Dispatch also blocks forged id="web" before any network call.
        let mut forged_dispatch = plugin
            .describe(&plugin.resolve_reply(QQ_OFFICIAL_KIND_PRIVATE, "user").unwrap(), "你好")
            .unwrap();
        forged_dispatch.params["user_openid"] = json!("web");
        forged_dispatch.conversation = Some("web".into());
        let dispatch_err = plugin.dispatch(&forged_dispatch, "你好").await.unwrap_err();
        assert!(matches!(
            dispatch_err,
            ChannelError::Rejected { ref detail, .. } if detail.contains("不是 QQ 用户的 OpenID")
        ));
        assert!(futures::FutureExt::now_or_never(http.accept()).is_none());

        let dir = adapters.ingress()[0].path().unwrap().parent().unwrap().to_owned();
        drop(adapters);
        std::fs::remove_dir_all(dir).unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn retract_message_resolves_operation_id_and_hash_and_settles_400_refusals() {
    use shenko_types::channel::{
        ConfirmedOutboundLookup, ConfirmedOutboundMessage, OutboundLookupError,
    };
    use shenko_types::ids::EntityId;

    struct MutableLookup {
        records: std::sync::Mutex<Vec<ConfirmedOutboundMessage>>,
        unavailable: std::sync::Mutex<Option<String>>,
    }
    impl ConfirmedOutboundLookup for MutableLookup {
        fn resolve_confirmed_outbound(
            &self,
            channel: &str,
            account: &str,
            operation_id_or_prefix: Option<&str>,
            message_hash: Option<&str>,
            target_kind: Option<&str>,
            target_id: Option<&str>,
        ) -> Result<ConfirmedOutboundMessage, OutboundLookupError> {
            if let Some(reason) = self.unavailable.lock().unwrap().clone() {
                return Err(OutboundLookupError::Unavailable(reason));
            }
            let records = self.records.lock().unwrap();
            let matches: Vec<_> = records
                .iter()
                .filter(|m| m.channel == channel && (account.is_empty() || m.account == account))
                .filter(|m| target_kind.is_none_or(|k| m.target_kind == k))
                .filter(|m| target_id.is_none_or(|id| m.target_id == id))
                .filter(|m| {
                    operation_id_or_prefix.is_none_or(|q| {
                        m.operation_id
                            .to_string()
                            .to_ascii_lowercase()
                            .starts_with(&q.to_ascii_lowercase())
                    })
                })
                .filter(|m| {
                    message_hash.is_none_or(|h| {
                        m.content_hash
                            .to_ascii_lowercase()
                            .starts_with(&h.to_ascii_lowercase())
                    })
                })
                .cloned()
                .collect();
            match matches.len() {
                0 => Err(OutboundLookupError::NotFound("未找到匹配的已确认发送消息".into())),
                1 => Ok(matches.into_iter().next().unwrap()),
                _ => Err(OutboundLookupError::Ambiguous("匹配到多条已确认发送消息".into())),
            }
        }
    }

    timeout(Duration::from_secs(8), async {
        let http = listener().await;
        let mut config = QqOfficialConfig::new("fixture", "local-secret");
        config.api_base = format!("http://{}", http.local_addr().unwrap());
        config.token_base = config.api_base.clone();
        let data_dir =
            std::env::temp_dir().join(format!("shenko-qq-retract-{}", EntityId::new()));
        std::fs::create_dir(&data_dir).unwrap();

        let op_id: EntityId = "6b326343-7bae-914d-77a2-5e871a6f1afc".parse().unwrap();
        let full_mid = "ROBOT1.0_AcC6FK6.ozchTTP.fSNqdMWSEKSV89YeF5QnZNGplKRWtvzCCAfvUywsMA4aISNnvxwhxvG.VwLT68YPL6-wYA!!";
        let dup_a = EntityId::new();
        let dup_b = EntityId::new();
        let lookup = Arc::new(MutableLookup {
            records: std::sync::Mutex::new(vec![
                ConfirmedOutboundMessage {
                    operation_id: op_id,
                    channel: QQ_OFFICIAL_CHANNEL_ID.into(),
                    account: "qq:fixture".into(),
                    target_kind: QQ_OFFICIAL_KIND_GROUP.into(),
                    target_id: "group-1".into(),
                    content_hash: "4ce760c4".into(),
                    provider_message_id: full_mid.into(),
                    timestamp: Some(chrono::Utc::now()),
                },
                ConfirmedOutboundMessage {
                    operation_id: dup_a,
                    channel: QQ_OFFICIAL_CHANNEL_ID.into(),
                    account: "qq:fixture".into(),
                    target_kind: QQ_OFFICIAL_KIND_GROUP.into(),
                    target_id: "group-1".into(),
                    content_hash: "deadbeef".into(),
                    provider_message_id: "mid-dup-a".into(),
                    timestamp: Some(chrono::Utc::now()),
                },
                ConfirmedOutboundMessage {
                    operation_id: dup_b,
                    channel: QQ_OFFICIAL_CHANNEL_ID.into(),
                    account: "qq:fixture".into(),
                    target_kind: QQ_OFFICIAL_KIND_GROUP.into(),
                    target_id: "group-1".into(),
                    content_hash: "deadbeef".into(),
                    provider_message_id: "mid-dup-b".into(),
                    timestamp: Some(chrono::Utc::now()),
                },
            ]),
            unavailable: std::sync::Mutex::new(None),
        });
        let adapters = Adapters::build(
            AdapterDeps {
                data_dir: data_dir.clone(),
                qq: Some(Arc::new(config)),
                ..Default::default()
            }
            .with_outbound_lookup(lookup.clone()),
        )
        .unwrap();
        let plugin = adapters.qq.as_ref().unwrap();
        let (token, _) = tokio::join!(
            plugin.api().access_token(),
            respond(
                &http,
                "POST /app/getAppAccessToken",
                Some((200, r#"{"access_token":"local-token","expires_in":7200}"#))
            )
        );
        assert_eq!(token.unwrap(), "local-token");

        let retract_op = plugin
            .operations()
            .iter()
            .find(|op| op.name == "retract_message")
            .unwrap();
        let expected_path = format!(
            "DELETE /v2/groups/group-1/messages/{}",
            "ROBOT1.0_AcC6FK6.ozchTTP.fSNqdMWSEKSV89YeF5QnZNGplKRWtvzCCAfvUywsMA4aISNnvxwhxvG.VwLT68YPL6-wYA%21%21"
        );

        // Full UUID, prefix, intent_id, and unique hash all resolve to the exact 96-char ID.
        for params in [
            json!({"operation_id": "6b326343-7bae-914d-77a2-5e871a6f1afc"}),
            json!({"operation_id": "6b326343"}),
            json!({"intent_id": "6b326343-7bae-914d-77a2-5e871a6f1afc"}),
            json!({"message_hash": "4ce760c4"}),
        ] {
            let dispatch = operation(plugin, "retract_message", params);
            assert_eq!(dispatch.params["message_id"], full_mid);
            assert_eq!(dispatch.params["target_id"], "group-1");
            assert_eq!(dispatch.params["scope"], "group");
            let (receipt, _) = tokio::join!(
                plugin.dispatch(&dispatch, ""),
                respond(&http, &expected_path, Some((200, "")))
            );
            assert!(receipt.unwrap().accepted);
        }

        // Missing or ambiguous lookup refuses locally without touching QQ.
        let missing_err = plugin
            .resolve_operation_checked(retract_op, &json!({"operation_id": "00000000"}))
            .expect_err("missing operation_id must refuse locally");
        assert!(missing_err.contains("未向 QQ 发起撤回请求"), "{missing_err}");
        let ambig_err = plugin
            .resolve_operation_checked(retract_op, &json!({"message_hash": "deadbeef"}))
            .expect_err("ambiguous message_hash must refuse locally");
        assert!(ambig_err.contains("多条"), "{ambig_err}");

        // Explicit bad message_id returning HTTP 400 + 40061001 settles as deterministic refusal.
        let bad_dispatch = operation(
            plugin,
            "retract_message",
            json!({"scope": "group", "target_id": "group-1", "message_id": "ROBOT1.0_bad"}),
        );
        let err_body = r#"{"code":40061001,"err_code":40061001,"message":"请求参数无效","trace_id":"t-40061001"}"#;
        let (retract_400, _) = tokio::join!(
            plugin.dispatch(&bad_dispatch, ""),
            respond(
                &http,
                "DELETE /v2/groups/group-1/messages/ROBOT1.0_bad",
                Some((400, err_body))
            )
        );
        let receipt = retract_400.expect("retract HTTP 400 40061001 must not be Unknown");
        assert!(!receipt.accepted);
        assert_eq!(receipt.retcode, 40061001);
        assert!(
            receipt
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("40061001") && d.contains("请求参数无效")),
            "{:?}",
            receipt.detail
        );

        // member_list and blacklist_list HTTP 400 with dual code/err_code settle cleanly preserving QQ codes.
        for (op_name, params, path) in [
            (
                "member_list",
                json!({"group_openid": "group-1", "limit": 30}),
                "GET /v2/groups/group-1/members?limit=30",
            ),
            (
                "blacklist_list",
                json!({"group_openid": "group-1", "limit": 100}),
                "GET /v2/groups/group-1/member_blacklist?limit=100",
            ),
        ] {
            let dispatch = operation(plugin, op_name, params);
            let perm_body = r#"{"code":11253,"err_code":40012010,"message":"应用无接口访问权限","trace_id":"t-perm"}"#;
            let (res, _) = tokio::join!(
                plugin.dispatch(&dispatch, ""),
                respond(&http, path, Some((400, perm_body)))
            );
            let receipt = res.expect("management HTTP 400 must return deterministic refusal receipt");
            assert!(!receipt.accepted);
            assert_eq!(receipt.retcode, 40012010);
            assert_eq!(receipt.raw["code"], 11253);
            assert!(
                receipt
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.contains("40012010")
                        && d.contains("11253")
                        && d.contains("应用无接口访问权限")),
                "{op_name} detail: {:?}",
                receipt.detail
            );
        }

        // TOCTOU elimination: seal target at admission by hash -> add same-hash message B ->
        // dispatch MUST stay bound to sealed message A (never B). If A is removed/replaced by B,
        // dispatch MUST refuse instead of retracting B.
        let hash_params = json!({"message_hash": "4ce760c4"});
        let sealed_target = plugin
            .resolve_operation_checked(retract_op, &hash_params)
            .expect("admit unique hash targeting A");
        let envelope = json!({"operation": "retract_message", "params": hash_params}).to_string();
        let later_same_hash = ConfirmedOutboundMessage {
            operation_id: EntityId::new(),
            channel: QQ_OFFICIAL_CHANNEL_ID.into(),
            account: "qq:fixture".into(),
            target_kind: QQ_OFFICIAL_KIND_GROUP.into(),
            target_id: "group-1".into(),
            content_hash: "4ce760c4".into(),
            provider_message_id: "mid-newer-same-hash-B".into(),
            timestamp: Some(chrono::Utc::now()),
        };
        lookup.records.lock().unwrap().push(later_same_hash);
        let toctou_dispatch = plugin
            .describe(&sealed_target, &envelope)
            .expect("sealed target remains bound to A even after same-hash B arrives");
        assert_eq!(toctou_dispatch.params["message_id"], full_mid);

        // Unavailable storage/CAS during dispatch verification preserves ValidationUnavailable (never permanent Rejected).
        *lookup.unavailable.lock().unwrap() = Some("CAS blob unreadable".into());
        assert!(
            matches!(
                plugin.describe(&sealed_target, &envelope),
                Err(ChannelError::ValidationUnavailable { .. })
            ),
            "transient lookup Unavailable must map to ValidationUnavailable"
        );
        *lookup.unavailable.lock().unwrap() = None;

        // If A is removed leaving only B with the same hash, dispatch MUST refuse and never target B.
        lookup.records.lock().unwrap().retain(|m| m.operation_id != op_id);
        assert!(
            matches!(
                plugin.describe(&sealed_target, &envelope),
                Err(ChannelError::Rejected { .. })
            ),
            "missing sealed A must refuse rather than fall back to same-hash B"
        );

        // Unsealed target (no /op/.../msg/...) for hash-based retract must refuse rather than re-query.
        let unsealed_target = shenko_types::output::PublicationTarget::new(
            QQ_OFFICIAL_CHANNEL_ID,
            QQ_OFFICIAL_KIND_GROUP,
            "group-1",
            "qq:fixture",
        )
        .with_scope(None, Some("op/retract_message/group-1".into()));
        assert!(
            matches!(
                plugin.describe(&unsealed_target, &envelope),
                Err(ChannelError::Rejected { .. })
            ),
            "unsealed hash retract target must never re-query at dispatch"
        );

        // 5xx private echo + credential sample must NEVER leak into printable error.
        let echo_dispatch = operation(
            plugin,
            "retract_message",
            json!({"scope": "group", "target_id": "group-1", "message_id": "ROBOT1.0_echo"}),
        );
        let echo_body = r#"{"err_code":50001,"message":"private-dm-echo-text api_key=sk-live9876543210","trace_id":"t-echo"}"#;
        let (retract_503, _) = tokio::join!(
            plugin.dispatch(&echo_dispatch, ""),
            respond(
                &http,
                "DELETE /v2/groups/group-1/messages/ROBOT1.0_echo",
                Some((503, echo_body))
            )
        );
        let err_503 = retract_503.expect_err("503 retract must stay Unknown");
        let printed = format!("{err_503} {err_503:?}");
        assert!(
            !printed.contains("private-dm-echo-text")
                && !printed.contains("sk-live9876543210")
                && !printed.contains("t-echo"),
            "503 printable error leaked echoed text or credential: {printed}"
        );

        assert!(futures::FutureExt::now_or_never(http.accept()).is_none());
        drop(adapters);
        std::fs::remove_dir_all(data_dir).unwrap();
    })
    .await
    .unwrap();
}
