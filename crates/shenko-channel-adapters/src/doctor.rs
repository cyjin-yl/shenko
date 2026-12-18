//! Read-only diagnostics (`shenko channels doctor`) for configured IM adapters.
//!
//! Every probe in this module is strictly read-only:
//! * It NEVER sends, edits, retracts, or uploads any message.
//! * It NEVER opens or mutates an ingress SQLite database or cursor file.
//! * It NEVER includes any secret (`app_secret`, `bot_token`, `access_token`)
//!   in its returned JSON report, provenance strings, or error details.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::common::{
    PlatformHttp, endpoint_provenance, ensure_tls_provider, redact_transport_error,
};
use crate::feishu::auth::{AuthError, TenantAuth};
use crate::feishu::events::FEISHU_CHANNEL_ID;
use crate::ilink::api::{ILinkApi, ILinkError};
use crate::ilink::events::ILINK_CHANNEL_ID;
use crate::qq_official::api::{QqApiError, QqOfficialApi};
use crate::qq_official::events::QQ_OFFICIAL_CHANNEL_ID;
use crate::runtime::AdapterConfigFile;

/// Classification of one read-only doctor probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorStatus {
    /// The platform answered positively and returned the expected read-only metadata.
    Ok,
    /// The platform answered and explicitly refused the credentials or request.
    Rejected,
    /// Transport failed or timed out; platform reachability is uncertain.
    Unknown,
    /// The platform answered (or config lacked a field) without the promised payload.
    Incomplete,
}

/// One individual read-only check within a channel report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    /// Short check name (`access_token`, `gateway_url`, `gateway_ws_hello`, `tenant_token`, `app_token`, `get_updates`).
    pub name: String,
    /// Classified probe outcome.
    pub status: DoctorStatus,
    /// Credential-free endpoint provenance (`scheme://host[:port]/path`).
    pub endpoint: String,
    /// Short credential-free explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Optional non-secret structured observations (counts, expiry, flags).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<Value>,
}

/// Read-only diagnostic report for one configured channel connector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelDoctorReport {
    /// Channel identifier (`qq-official`, `feishu`, `ilink`).
    pub channel: String,
    /// Account namespace (`qq:<app_id>`, `feishu:<app_id>`, `ilink:<bot_id>`).
    pub account: String,
    /// Always `true`: doctor probes never send messages or mutate durable state.
    pub read_only: bool,
    /// Aggregate outcome (`ok` only when every check in `checks` is `ok`).
    pub status: DoctorStatus,
    /// Ordered list of read-only checks executed for this channel.
    pub checks: Vec<DoctorCheck>,
    /// Timestamp when this diagnostic completed.
    pub observed_at: DateTime<Utc>,
}

impl ChannelDoctorReport {
    /// Whether every check in this channel report passed.
    pub fn is_ok(&self) -> bool {
        self.status == DoctorStatus::Ok
    }
}

/// Options controlling read-only adapter probes.
#[derive(Debug, Clone, Copy)]
pub struct DoctorOptions {
    /// Bounded timeout applied to each network call.
    pub timeout: Duration,
    /// When true, also open a read-only WebSocket connection to the QQ Official
    /// gateway and verify the server sends a Hello (`op: 10`) frame without
    /// identifying or sending any message.
    pub probe_gateway_ws: bool,
}

impl Default for DoctorOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(15),
            probe_gateway_ws: false,
        }
    }
}

/// Run strictly read-only probes for every channel present in `config`.
pub async fn diagnose_adapters(
    config: &AdapterConfigFile,
    options: DoctorOptions,
) -> Result<Vec<ChannelDoctorReport>, String> {
    let http = PlatformHttp::with_timeout(options.timeout)?;
    let mut reports = Vec::new();
    if let Some(qq) = &config.qq_official {
        reports.push(diagnose_qq_official(qq, http.clone(), options).await);
    }
    if let Some(feishu) = &config.feishu {
        reports.push(diagnose_feishu(feishu, http.clone()).await);
    }
    if let Some(ilink) = &config.ilink {
        reports.push(diagnose_ilink(ilink, http, options.timeout).await);
    }
    Ok(reports)
}

async fn diagnose_qq_official(
    config: &crate::qq_official::QqOfficialConfig,
    http: PlatformHttp,
    options: DoctorOptions,
) -> ChannelDoctorReport {
    let cfg = Arc::new(config.clone());
    let api = QqOfficialApi::new(Arc::clone(&cfg), http);
    let mut secrets: Vec<String> = Vec::new();
    if let Some(secret) = cfg.app_secret.as_deref().filter(|s| !s.is_empty()) {
        secrets.push(secret.to_string());
    }

    let mut checks = Vec::new();
    let token_endpoint = endpoint_provenance(&format!("{}/app/getAppAccessToken", cfg.token_base()));
    let token_ok = match api.access_token().await {
        Ok(token) => {
            if !token.is_empty() {
                secrets.push(token);
            }
            let expires_at = api
                .cached_token()
                .await
                .map(|cached| cached.expires_at.to_rfc3339());
            checks.push(DoctorCheck {
                name: "access_token".to_string(),
                status: DoctorStatus::Ok,
                endpoint: token_endpoint,
                detail: Some("access_token issued (redacted)".to_string()),
                observed: Some(json!({
                    "token_present": true,
                    "expires_at": expires_at,
                })),
            });
            true
        }
        Err(error) => {
            let (status, detail) = classify_qq_error(error, &secrets);
            checks.push(DoctorCheck {
                name: "access_token".to_string(),
                status,
                endpoint: token_endpoint,
                detail: Some(detail),
                observed: Some(json!({ "token_present": false })),
            });
            false
        }
    };

    let mut discovered_gateway: Option<String> = None;
    let gateway_endpoint = cfg
        .gateway_url
        .as_deref()
        .map(endpoint_provenance)
        .unwrap_or_else(|| endpoint_provenance(&format!("{}/gateway", cfg.api_base())));
    if token_ok || cfg.gateway_url.is_some() {
        match api.gateway_url().await {
            Ok(url) => {
                let provenance = endpoint_provenance(&url);
                checks.push(DoctorCheck {
                    name: "gateway_url".to_string(),
                    status: DoctorStatus::Ok,
                    endpoint: provenance.clone(),
                    detail: Some("gateway URL resolved".to_string()),
                    observed: Some(json!({
                        "gateway": provenance,
                        "configured_override": cfg.gateway_url.is_some(),
                    })),
                });
                discovered_gateway = Some(url);
            }
            Err(error) => {
                let (status, detail) = classify_qq_error(error, &secrets);
                checks.push(DoctorCheck {
                    name: "gateway_url".to_string(),
                    status,
                    endpoint: gateway_endpoint,
                    detail: Some(detail),
                    observed: None,
                });
            }
        }
    }

    if options.probe_gateway_ws
        && let Some(gateway_url) = discovered_gateway.as_deref()
    {
        checks.push(probe_qq_gateway_hello(gateway_url, options.timeout, &secrets).await);
    }

    let status = aggregate_status(&checks);
    ChannelDoctorReport {
        channel: QQ_OFFICIAL_CHANNEL_ID.to_string(),
        account: cfg.account_scope(),
        read_only: true,
        status,
        checks,
        observed_at: Utc::now(),
    }
}

async fn probe_qq_gateway_hello(
    gateway_url: &str,
    timeout: Duration,
    secrets: &[String],
) -> DoctorCheck {
    let endpoint = endpoint_provenance(gateway_url);
    let outcome = tokio::time::timeout(timeout, async {
        ensure_tls_provider();
        let (mut socket, _) = tokio_tungstenite::connect_async(gateway_url)
            .await
            .map_err(|error| (DoctorStatus::Unknown, redact_transport_error(&error.to_string())))?;
        let first = socket.next().await;
        let _ = socket.close(None).await;
        let Some(frame) = first else {
            return Err((
                DoctorStatus::Incomplete,
                "gateway closed before Hello frame".to_string(),
            ));
        };
        let frame = frame
            .map_err(|error| (DoctorStatus::Unknown, redact_transport_error(&error.to_string())))?;
        let Message::Text(text) = frame else {
            return Err((
                DoctorStatus::Incomplete,
                "gateway did not send a text Hello frame".to_string(),
            ));
        };
        let parsed: Value = serde_json::from_str(&text).map_err(|error| {
            (
                DoctorStatus::Incomplete,
                format!("gateway Hello frame was not JSON: {error}"),
            )
        })?;
        let op = parsed.get("op").and_then(Value::as_i64);
        if op != Some(10) {
            return Err((
                DoctorStatus::Incomplete,
                format!("unexpected gateway opening op {op:?}"),
            ));
        }
        let heartbeat_interval_ms = parsed
            .get("d")
            .and_then(|d| d.get("heartbeat_interval"))
            .and_then(Value::as_u64);
        Ok(heartbeat_interval_ms)
    })
    .await;

    match outcome {
        Ok(Ok(heartbeat_interval_ms)) => DoctorCheck {
            name: "gateway_ws_hello".to_string(),
            status: DoctorStatus::Ok,
            endpoint,
            detail: Some("received gateway Hello (op 10) without sending Identify".to_string()),
            observed: Some(json!({ "heartbeat_interval_ms": heartbeat_interval_ms })),
        },
        Ok(Err((status, detail))) => DoctorCheck {
            name: "gateway_ws_hello".to_string(),
            status,
            endpoint,
            detail: Some(scrub_secrets(&detail, secrets)),
            observed: None,
        },
        Err(_) => DoctorCheck {
            name: "gateway_ws_hello".to_string(),
            status: DoctorStatus::Unknown,
            endpoint,
            detail: Some("gateway WebSocket Hello timed out".to_string()),
            observed: None,
        },
    }
}

async fn diagnose_feishu(
    config: &crate::feishu::FeishuConfig,
    http: PlatformHttp,
) -> ChannelDoctorReport {
    let cfg = Arc::new(config.clone());
    let auth = TenantAuth::new(Arc::clone(&cfg), http);
    let mut secrets: Vec<String> = Vec::new();
    if let Some(secret) = cfg.app_secret.as_deref().filter(|s| !s.is_empty()) {
        secrets.push(secret.to_string());
    }
    let endpoint = auth.endpoint();
    let mut checks = Vec::new();

    match auth.token().await {
        Ok(token) => {
            if !token.is_empty() {
                secrets.push(token);
            }
            checks.push(DoctorCheck {
                name: "tenant_token".to_string(),
                status: DoctorStatus::Ok,
                endpoint: endpoint.clone(),
                detail: Some("tenant_access_token issued (redacted)".to_string()),
                observed: Some(json!({ "token_present": true })),
            });
        }
        Err(error) => {
            let (status, detail) = classify_feishu_error(error, &secrets);
            checks.push(DoctorCheck {
                name: "tenant_token".to_string(),
                status,
                endpoint: endpoint.clone(),
                detail: Some(detail),
                observed: Some(json!({ "token_present": false })),
            });
        }
    }

    match auth.app_token().await {
        Ok(token) => {
            if !token.is_empty() {
                secrets.push(token);
            }
            checks.push(DoctorCheck {
                name: "app_token".to_string(),
                status: DoctorStatus::Ok,
                endpoint,
                detail: Some("app_access_token issued (redacted)".to_string()),
                observed: Some(json!({ "token_present": true })),
            });
        }
        Err(error) => {
            let (status, detail) = classify_feishu_error(error, &secrets);
            checks.push(DoctorCheck {
                name: "app_token".to_string(),
                status,
                endpoint,
                detail: Some(detail),
                observed: Some(json!({ "token_present": false })),
            });
        }
    }

    let status = aggregate_status(&checks);
    ChannelDoctorReport {
        channel: FEISHU_CHANNEL_ID.to_string(),
        account: cfg.account_scope(),
        read_only: true,
        status,
        checks,
        observed_at: Utc::now(),
    }
}

async fn diagnose_ilink(
    config: &crate::ilink::ILinkConfig,
    http: PlatformHttp,
    timeout: Duration,
) -> ChannelDoctorReport {
    let cfg = Arc::new(config.clone());
    let api = ILinkApi::new(Arc::clone(&cfg), http);
    let mut secrets: Vec<String> = Vec::new();
    if let Some(token) = cfg.bot_token.as_deref().filter(|s| !s.is_empty()) {
        secrets.push(token.to_string());
    }
    let endpoint = endpoint_provenance(&format!("{}/ilink/bot/getupdates", cfg.base_url()));
    let check = match tokio::time::timeout(timeout, api.get_updates("")).await {
        Ok(Ok(updates)) => DoctorCheck {
            name: "get_updates".to_string(),
            status: DoctorStatus::Ok,
            endpoint,
            detail: Some("read-only getupdates succeeded without advancing cursor".to_string()),
            observed: Some(json!({
                "messages_observed": updates.messages.len(),
                "has_next_cursor": updates.next_cursor.is_some(),
                "long_poll_timeout_ms": updates.long_poll_timeout_ms,
            })),
        },
        Ok(Err(error)) => {
            let (status, detail) = classify_ilink_error(error, &secrets);
            DoctorCheck {
                name: "get_updates".to_string(),
                status,
                endpoint,
                detail: Some(detail),
                observed: None,
            }
        }
        Err(_) => DoctorCheck {
            name: "get_updates".to_string(),
            status: DoctorStatus::Unknown,
            endpoint,
            detail: Some("read-only getupdates timed out without platform answer".to_string()),
            observed: None,
        },
    };
    let checks = vec![check];
    let status = aggregate_status(&checks);
    ChannelDoctorReport {
        channel: ILINK_CHANNEL_ID.to_string(),
        account: cfg.account_scope(),
        read_only: true,
        status,
        checks,
        observed_at: Utc::now(),
    }
}

fn classify_qq_error(error: QqApiError, secrets: &[String]) -> (DoctorStatus, String) {
    match error {
        QqApiError::Rejected { status, code, message } => (
            DoctorStatus::Rejected,
            scrub_secrets(
                &format!("http {status} err_code {code:?}: {message}"),
                secrets,
            ),
        ),
        QqApiError::Unknown(detail) | QqApiError::UncertainResponse { detail, .. } => {
            (DoctorStatus::Unknown, scrub_secrets(&detail, secrets))
        }
        QqApiError::Incomplete(detail) => {
            (DoctorStatus::Incomplete, scrub_secrets(&detail, secrets))
        }
    }
}

fn classify_feishu_error(error: AuthError, secrets: &[String]) -> (DoctorStatus, String) {
    match error {
        AuthError::Rejected(detail) => (DoctorStatus::Rejected, scrub_secrets(&detail, secrets)),
        AuthError::Unknown(detail) => (DoctorStatus::Unknown, scrub_secrets(&detail, secrets)),
        AuthError::Incomplete(detail) => {
            (DoctorStatus::Incomplete, scrub_secrets(&detail, secrets))
        }
    }
}

fn classify_ilink_error(error: ILinkError, secrets: &[String]) -> (DoctorStatus, String) {
    match error {
        ILinkError::Rejected { ret, message } => (
            DoctorStatus::Rejected,
            scrub_secrets(&format!("ret {ret:?}: {message}"), secrets),
        ),
        ILinkError::Unknown(detail) => (DoctorStatus::Unknown, scrub_secrets(&detail, secrets)),
        ILinkError::Incomplete(detail) => {
            (DoctorStatus::Incomplete, scrub_secrets(&detail, secrets))
        }
    }
}

fn aggregate_status(checks: &[DoctorCheck]) -> DoctorStatus {
    for check in checks {
        if check.status != DoctorStatus::Ok {
            return check.status;
        }
    }
    DoctorStatus::Ok
}

/// Remove any configured secret or issued token value from a diagnostic string.
pub fn scrub_secrets(text: &str, secrets: &[String]) -> String {
    let mut cleaned = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            cleaned = cleaned.replace(secret.as_str(), "<redacted>");
        }
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feishu::FeishuConfig;
    use crate::ilink::ILinkConfig;
    use crate::qq_official::QqOfficialConfig;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_mock_http(
        responses: Vec<(&'static str, u16, &'static str)>,
    ) -> (
        String,
        Arc<parking_lot::Mutex<Vec<(String, String)>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let seen_server = Arc::clone(&seen);
        let handle = tokio::spawn(async move {
            let count = responses.len();
            for _ in 0..count {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.expect("read");
                let raw = String::from_utf8_lossy(&buf[..n]);
                let first = raw.lines().next().unwrap_or_default();
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                seen_server.lock().push((method, path.clone()));

                let (status, body) = responses
                    .iter()
                    .find(|(expected, _, _)| *expected == path)
                    .map(|(_, status, body)| (*status, *body))
                    .unwrap_or((404, r#"{"error":"unexpected"}"#));
                let reason = if status == 200 { "OK" } else { "ERROR" };
                let reply = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(reply.as_bytes()).await.expect("write");
            }
        });
        (format!("http://{addr}"), seen, handle)
    }

    #[tokio::test]
    async fn doctor_probes_only_read_only_endpoints_and_never_leaks_secrets() {
        let (base, seen, server) = spawn_mock_http(vec![
            (
                "/app/getAppAccessToken",
                200,
                r#"{"code":0,"access_token":"qq-secret-issued-tok","expires_in":7200}"#,
            ),
            ("/gateway", 200, r#"{"url":"wss://gateway.example.invalid/ws?secret=dropme"}"#),
            (
                "/open-apis/auth/v3/tenant_access_token/internal",
                200,
                r#"{"code":0,"tenant_access_token":"fs-tenant-tok","app_access_token":"fs-app-tok","expire":7200}"#,
            ),
            (
                "/open-apis/auth/v3/tenant_access_token/internal",
                200,
                r#"{"code":0,"tenant_access_token":"fs-tenant-tok","app_access_token":"fs-app-tok","expire":7200}"#,
            ),
            (
                "/ilink/bot/getupdates",
                200,
                r#"{"ret":0,"msgs":[],"get_updates_buf":"cur-1","longpolling_timeout_ms":5000}"#,
            ),
        ])
        .await;

        let mut qq = QqOfficialConfig::new("qq-app-1", "SUPER-SECRET-QQ");
        qq.api_base = base.clone();
        qq.token_base = base.clone();

        let mut feishu = FeishuConfig::for_app("cli_app_1", Some("SUPER-SECRET-FS".to_string()));
        feishu.base_url = base.clone();

        let mut ilink = ILinkConfig::new("SUPER-SECRET-ILINK", "bot-42");
        ilink.base_url = base;

        let file = AdapterConfigFile {
            qq_official: Some(qq),
            feishu: Some(feishu),
            ilink: Some(ilink),
        };
        let reports = diagnose_adapters(&file, DoctorOptions::default())
            .await
            .expect("diagnose");
        server.await.expect("server");

        assert_eq!(reports.len(), 3);
        assert!(reports.iter().all(|r| r.read_only && r.is_ok()));

        let serialized = serde_json::to_string(&reports).expect("json");
        for forbidden in [
            "SUPER-SECRET-QQ",
            "SUPER-SECRET-FS",
            "SUPER-SECRET-ILINK",
            "qq-secret-issued-tok",
            "fs-tenant-tok",
            "fs-app-tok",
            "dropme",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "secret leaked in doctor report: {forbidden}"
            );
        }

        let paths: Vec<String> = seen.lock().iter().map(|(_, p)| p.clone()).collect();
        assert!(
            paths.iter().all(|p| !p.contains("messages") && !p.contains("sendmessage")),
            "doctor must never call outbound send endpoints: {paths:?}"
        );
    }

    #[tokio::test]
    async fn doctor_classifies_failures_and_scrubs_echoed_secrets() {
        let (base, _seen, server) = spawn_mock_http(vec![
            (
                "/app/getAppAccessToken",
                401,
                r#"{"code":10001,"message":"bad secret ECHO-QQ-SECRET"}"#,
            ),
            (
                "/open-apis/auth/v3/tenant_access_token/internal",
                200,
                r#"{"code":0,"tenant_access_token":"fs-tenant-only","expire":7200}"#,
            ),
            (
                "/open-apis/auth/v3/tenant_access_token/internal",
                200,
                r#"{"code":0,"tenant_access_token":"fs-tenant-only","expire":7200}"#,
            ),
            (
                "/ilink/bot/getupdates",
                200,
                r#"{"ret":-14,"errmsg":"session expired ECHO-ILINK-TOK"}"#,
            ),
        ])
        .await;

        let mut qq = QqOfficialConfig::new("qq-app-2", "ECHO-QQ-SECRET");
        qq.api_base = base.clone();
        qq.token_base = base.clone();

        let mut feishu = FeishuConfig::for_app("cli_app_2", Some("ECHO-FS-SECRET".to_string()));
        feishu.base_url = base.clone();

        let mut ilink = ILinkConfig::new("ECHO-ILINK-TOK", "bot-43");
        ilink.base_url = base;

        let file = AdapterConfigFile {
            qq_official: Some(qq),
            feishu: Some(feishu),
            ilink: Some(ilink),
        };
        let reports = diagnose_adapters(&file, DoctorOptions::default())
            .await
            .expect("diagnose");
        server.await.expect("server");

        assert_eq!(reports[0].status, DoctorStatus::Rejected);
        assert_eq!(reports[1].checks[0].status, DoctorStatus::Ok);
        assert_eq!(reports[1].checks[1].status, DoctorStatus::Incomplete);
        assert_eq!(reports[1].status, DoctorStatus::Incomplete);
        assert_eq!(reports[2].status, DoctorStatus::Rejected);

        let serialized = serde_json::to_string(&reports).expect("json");
        for forbidden in ["ECHO-QQ-SECRET", "ECHO-FS-SECRET", "ECHO-ILINK-TOK", "fs-tenant-only"] {
            assert!(
                !serialized.contains(forbidden),
                "echoed secret leaked in error report: {forbidden}"
            );
        }
        assert!(serialized.contains("<redacted>"));
    }
}
