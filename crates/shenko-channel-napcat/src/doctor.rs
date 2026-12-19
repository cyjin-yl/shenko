//! Read-only OneBot v11 WebSocket probe (`shenko channels doctor --napcat`).
//!
//! Connects with the same `Authorization: Bearer` handshake as the live client,
//! issues only the read-only `get_login_info` query, closes cleanly, and never
//! opens a spool database, sends a message, or prints transport tokens.

use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, tungstenite};
use url::Url;

use crate::channel::QQ_CHANNEL_ID;
use crate::client::{build_request, ensure_tls_provider, endpoint_provenance};
use crate::config::NapCatConfig;

/// Read-only diagnostic report for a NapCat OneBot v11 WebSocket endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NapCatDoctorReport {
    /// Channel identifier (`qq`).
    pub channel: String,
    /// Account scope (`qq:<observed_or_expected>` or `qq:unknown`).
    pub account: String,
    /// Always `true`: doctor probes never send messages or touch ingress spools.
    pub read_only: bool,
    /// `ok`, `account_mismatch`, `rejected`, `incomplete`, or `unknown`.
    pub status: String,
    /// Credential-free endpoint provenance (`ws(s)://host[:port]`).
    pub endpoint: String,
    /// Observed bot QQ number from `get_login_info`, when returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_user_id: Option<u64>,
    /// Observed bot nickname from `get_login_info`, when returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_nickname: Option<String>,
    /// Operator-supplied expected bot QQ account, if provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_account: Option<u64>,
    /// Whether `observed_user_id == expected_account` when both are known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_matches: Option<bool>,
    /// Count of passive `meta_event` frames (`lifecycle`/`heartbeat`) seen during the probe.
    pub meta_events_seen: u64,
    /// Credential-free explanation of the probe result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Timestamp when this diagnostic completed.
    pub observed_at: DateTime<Utc>,
}

impl NapCatDoctorReport {
    /// Whether the NapCat read-only probe succeeded cleanly.
    pub fn is_ok(&self) -> bool {
        self.status == "ok"
    }
}

/// Probe one NapCat OneBot v11 WebSocket endpoint via read-only `get_login_info`.
pub async fn probe_napcat(
    ws_url: &str,
    access_token: Option<&str>,
    expected_account: Option<u64>,
    timeout: Duration,
) -> NapCatDoctorReport {
    let endpoint = endpoint_provenance(ws_url);
    let mut secrets: Vec<String> = Vec::new();
    if let Some(token) = access_token.filter(|t| !t.is_empty()) {
        secrets.push(token.to_string());
    }
    if let Ok(parsed) = Url::parse(ws_url) {
        for (key, value) in parsed.query_pairs() {
            if key == "access_token" && !value.is_empty() {
                secrets.push(value.into_owned());
            }
        }
    }

    let config = NapCatConfig {
        ws_url: ws_url.to_string(),
        access_token: access_token.map(str::to_owned),
        bot_qq: expected_account.unwrap_or(0),
        ..Default::default()
    };

    let request = match build_request(&config) {
        Ok(request) => request,
        Err(error) => {
            return report_error(
                endpoint,
                expected_account,
                "incomplete",
                scrub(&error.to_string(), &secrets),
                0,
            );
        }
    };

    ensure_tls_provider();

    let probe = tokio::time::timeout(timeout, async move {
        let (mut socket, _) = match connect_async(request).await {
            Ok(connected) => connected,
            Err(tungstenite::Error::Http(response)) => {
                let code = response.status().as_u16();
                let status = if matches!(code, 401 | 403) {
                    "rejected"
                } else {
                    "unknown"
                };
                return Err((status, format!("websocket handshake returned http {code}"), 0));
            }
            Err(error) => {
                return Err(("unknown", format!("websocket connect failed: {error}"), 0));
            }
        };

        let echo = format!("doctor-{}", uuid::Uuid::new_v4());
        let action = json!({
            "action": "get_login_info",
            "params": {},
            "echo": echo,
        });
        if let Err(error) = socket.send(Message::Text(action.to_string().into())).await {
            let _ = socket.close(None).await;
            return Err(("unknown", format!("failed to send get_login_info: {error}"), 0));
        }

        let mut meta_events_seen = 0u64;
        while let Some(frame) = socket.next().await {
            let frame = match frame {
                Ok(frame) => frame,
                Err(error) => {
                    return Err((
                        "unknown",
                        format!("websocket receive failed: {error}"),
                        meta_events_seen,
                    ));
                }
            };
            let Message::Text(text) = frame else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if value.get("post_type").and_then(Value::as_str) == Some("meta_event") {
                meta_events_seen += 1;
                continue;
            }
            if value.get("echo").and_then(Value::as_str) == Some(echo.as_str()) {
                let _ = socket.close(None).await;
                return Ok((value, meta_events_seen));
            }
        }
        Err((
            "incomplete",
            "websocket closed before answering get_login_info".to_string(),
            meta_events_seen,
        ))
    })
    .await;

    let (answer, meta_events_seen) = match probe {
        Ok(Ok(ok)) => ok,
        Ok(Err((status, detail, meta_events_seen))) => {
            return report_error(
                endpoint,
                expected_account,
                status,
                scrub(&detail, &secrets),
                meta_events_seen,
            );
        }
        Err(_) => {
            return report_error(
                endpoint,
                expected_account,
                "unknown",
                "read-only get_login_info probe timed out".to_string(),
                0,
            );
        }
    };

    let retcode = answer.get("retcode").and_then(Value::as_i64).unwrap_or(-1);
    let resp_status = answer
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("failed");
    if retcode != 0 || resp_status == "failed" {
        let msg = answer
            .get("message")
            .or_else(|| answer.get("wording"))
            .and_then(Value::as_str)
            .unwrap_or("get_login_info refused");
        return report_error(
            endpoint,
            expected_account,
            "rejected",
            scrub(
                &format!("onebot status={resp_status} retcode={retcode}: {msg}"),
                &secrets,
            ),
            meta_events_seen,
        );
    }

    let data = answer.get("data");
    let observed_user_id = data
        .and_then(|d| d.get("user_id"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        })
        .filter(|id| *id > 0);
    let observed_nickname = data
        .and_then(|d| d.get("nickname"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let Some(user_id) = observed_user_id else {
        return report_error(
            endpoint,
            expected_account,
            "incomplete",
            "get_login_info returned no logged-in user_id (account may not be logged in yet)"
                .to_string(),
            meta_events_seen,
        );
    };

    let account_matches = expected_account.map(|expected| expected == user_id);
    let (status, detail) = match account_matches {
        Some(false) => (
            "account_mismatch".to_string(),
            format!(
                "observed logged-in QQ {user_id} does not match expected {}",
                expected_account.unwrap_or_default()
            ),
        ),
        _ => (
            "ok".to_string(),
            "read-only get_login_info succeeded".to_string(),
        ),
    };

    NapCatDoctorReport {
        channel: QQ_CHANNEL_ID.to_string(),
        account: format!("qq:{user_id}"),
        read_only: true,
        status,
        endpoint,
        observed_user_id: Some(user_id),
        observed_nickname,
        expected_account,
        account_matches,
        meta_events_seen,
        detail: Some(detail),
        observed_at: Utc::now(),
    }
}

fn report_error(
    endpoint: String,
    expected_account: Option<u64>,
    status: &str,
    detail: String,
    meta_events_seen: u64,
) -> NapCatDoctorReport {
    let account = expected_account
        .filter(|id| *id > 0)
        .map(|id| format!("qq:{id}"))
        .unwrap_or_else(|| "qq:unknown".to_string());
    NapCatDoctorReport {
        channel: QQ_CHANNEL_ID.to_string(),
        account,
        read_only: true,
        status: status.to_string(),
        endpoint,
        observed_user_id: None,
        observed_nickname: None,
        expected_account,
        account_matches: None,
        meta_events_seen,
        detail: Some(detail),
        observed_at: Utc::now(),
    }
}

fn scrub(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret.as_str(), "<redacted>");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::{
        Callback, ErrorResponse, Request, Response,
    };

    type AuthLog = std::sync::Arc<parking_lot::Mutex<Vec<(String, Option<String>)>>>;

    struct RecordAuth(AuthLog);

    impl Callback for RecordAuth {
        fn on_request(self, req: &Request, resp: Response) -> Result<Response, ErrorResponse> {
            let uri = req.uri().to_string();
            let header = req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            self.0.lock().push((uri, header));
            Ok(resp)
        }
    }

    #[tokio::test]
    async fn probe_napcat_uses_bearer_header_and_only_sends_get_login_info() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen_actions = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let seen_auth = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<(String, Option<String>)>::new()));

        let actions_srv = std::sync::Arc::clone(&seen_actions);
        let auth_srv = std::sync::Arc::clone(&seen_auth);
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.expect("accept");
                let auth_inner = std::sync::Arc::clone(&auth_srv);
                let mut ws = accept_hdr_async(stream, RecordAuth(auth_inner))
                    .await
                    .expect("accept ws");

                // Emit one lifecycle frame first to prove doctor ignores passive meta events.
                ws.send(Message::Text(
                    json!({"post_type":"meta_event","meta_event_type":"lifecycle","sub_type":"connect"})
                        .to_string()
                        .into(),
                ))
                .await
                .expect("send lifecycle");

                if let Some(Ok(Message::Text(text))) = ws.next().await {
                    let frame: Value = serde_json::from_str(&text).expect("json");
                    let action = frame["action"].as_str().unwrap_or_default().to_string();
                    let echo = frame["echo"].as_str().unwrap_or_default().to_string();
                    actions_srv.lock().push(action);
                    ws.send(Message::Text(
                        json!({
                            "status": "ok",
                            "retcode": 0,
                            "data": {"user_id": 123456789u64, "nickname": "TrialBot"},
                            "echo": echo,
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .expect("send reply");
                }
            }
        });

        let secret = "NAPCAT-TOP-SECRET-TOKEN";
        let url_with_query = format!("ws://{addr}/?access_token={secret}");
        let ok_report = probe_napcat(
            &url_with_query,
            None,
            Some(123456789),
            Duration::from_secs(5),
        )
        .await;
        assert!(ok_report.is_ok(), "expected ok: {ok_report:?}");
        assert_eq!(ok_report.observed_user_id, Some(123456789));
        assert_eq!(ok_report.account_matches, Some(true));
        assert_eq!(ok_report.meta_events_seen, 1);

        let mismatch_report = probe_napcat(
            &format!("ws://{addr}"),
            Some(secret),
            Some(999999999),
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(mismatch_report.status, "account_mismatch");
        assert_eq!(mismatch_report.account_matches, Some(false));
        server.await.expect("server");

        assert_eq!(
            *seen_actions.lock(),
            vec!["get_login_info".to_string(), "get_login_info".to_string()]
        );
        for (uri, header) in seen_auth.lock().iter() {
            assert!(!uri.contains(secret), "token must not travel in URL: {uri}");
            assert_eq!(header.as_deref(), Some("Bearer NAPCAT-TOP-SECRET-TOKEN"));
        }
        let json_out = serde_json::to_string(&(&ok_report, &mismatch_report)).expect("json");
        assert!(!json_out.contains(secret), "token leaked in doctor report");
    }
}
