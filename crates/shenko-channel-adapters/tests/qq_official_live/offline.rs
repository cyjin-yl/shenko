//! Loopback only. Use the installed adapter and the same receipt inspection as a live run.
use super::*;
use futures::{SinkExt, StreamExt};
use shenko_channel_adapters::qq_official::events::QQ_OFFICIAL_KIND_GROUP;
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

async fn installed(http: &TcpListener, gateway: &TcpListener) -> Adapters {
    let mut config = QqOfficialConfig::new("fixture", "local-secret");
    config.api_base = format!("http://{}", http.local_addr().unwrap());
    config.token_base = config.api_base.clone();
    config.gateway_url = Some(format!("ws://{}", gateway.local_addr().unwrap()));
    let data_dir = std::env::temp_dir()
        .join(format!("shenko-qq-{}", shenko_types::ids::EntityId::new()));
    std::fs::create_dir(&data_dir).unwrap();
    let adapters = Adapters::build(AdapterDeps {
        data_dir,
        qq: Some(Arc::new(config)),
        ..Default::default()
    })
    .unwrap();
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
async fn each_uncertain_dispatch_stops_after_one_request_and_cannot_seed_a_retract() {
    timeout(Duration::from_secs(5), async {
        let http = listener().await;
        let adapters = installed(&http, &listener().await).await;
        let plugin = adapters.qq.as_ref().unwrap();
        let target = plugin.resolve_reply(QQ_OFFICIAL_KIND_PRIVATE, "user").unwrap();
        let retract = plugin.resolve_reply(QQ_OFFICIAL_KIND_RETRACT, "user").unwrap();
        for (content, response) in [
            ("empty", Some((200, ""))),
            ("refused", Some((200, r#"{"code":"40034005","message":"expired"}"#))),
            ("conflicting codes", Some((200, r#"{"err_code":0,"code":40034005}"#))),
            ("conflicting id", Some((200, r#"{"id":"contradiction","timestamp":"2026-07-21T10:00:00+08:00","err_code":40034005}"#))),
            ("audit", Some((202, r#"{"code":304023}"#))),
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
            }
            assert!(matches!(plugin.describe(&retract, ""), Err(ChannelError::UnresolvedReply { .. })));
        }
        let dir = adapters.ingress()[0].path().unwrap().parent().unwrap().to_owned();
        drop(adapters);
        std::fs::remove_dir_all(dir).unwrap();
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
        // No platform identity: ledger refuses this frame. Resume must still start at READY.
        let event = |seq, id, group, kind| json!({"op":0,"s":seq,"t":kind,"d":{
            "id":id,"group_openid":group,"author":{"member_openid":"member"},"content":"question"
        }});
        frame(&mut socket, event(2, "", "target", "GROUP_AT_MESSAGE_CREATE")).await;
        let mut socket = connect(&gateway).await;
        let resume = receive(&mut socket).await;
        assert_eq!(resume["op"], 6);
        assert_eq!(resume["d"]["session_id"], "session");
        assert_eq!(resume["d"]["seq"], 1);
        let first = event(2, "first", "target", "GROUP_AT_MESSAGE_CREATE");
        frame(&mut socket, first.clone()).await;
        frame(&mut socket, event(3, "latest", "target", "GROUP_MESSAGE_CREATE")).await;
        frame(&mut socket, event(4, "other", "neighbor", "GROUP_MESSAGE_CREATE")).await;
        frame(&mut socket, event(5, "first", "target", "GROUP_AT_MESSAGE_CREATE")).await;
        frame(&mut socket, json!({"op":0,"s":6,"t":"RESUMED","d":""})).await;
        while receive(&mut socket).await["d"] != 6 {}
        cancel.cancel();
        monitor.await.unwrap().unwrap();
        assert_eq!(load_cursor(&cursor_path(&dir, "qq:fixture")).await.seq, Some(6));
        let plugin = adapters.qq.as_ref().unwrap();
        let target = plugin.resolve_reply(QQ_OFFICIAL_KIND_GROUP, "target").unwrap();
        let dispatch = plugin.describe(&target, "reply").unwrap();
        let (send, request) = tokio::join!(plugin.dispatch(&dispatch, "reply"), respond(&http, "POST /v2/groups/target/messages", Some((200, r#"{"id":"out","timestamp":"2026-07-21T10:00:00+08:00"}"#))));
        assert_eq!(request["msg_id"], "latest");
        assert_eq!(request["msg_seq"], 1);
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
        assert_eq!(pending.len(), 3);
        assert_eq!(pending[0].raw, first);
        assert_eq!(pending[0].envelope.actor.platform_id, "member");
        assert_eq!(pending[0].envelope.reply_target.as_ref().unwrap().id, "target");
        drop(ledger);
        std::fs::remove_dir_all(dir).unwrap();
    }).await.unwrap();
}
