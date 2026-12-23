//! Real NapCat/OneBot v11 WebSocket client
//! Connects to NapCat WS endpoint, receives CQ events, sends messages.
//!
//! Outbound calls are correlated by `echo` so a caller learns the provider's
//! actual status/retcode. A missing response is an *unknown* outcome: the
//! request may or may not have been executed, so callers must reconcile
//! instead of blindly resending (X03).
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{error, info, warn};
use url::Url;

use crate::backfill::{self, BackfillOutcome};
use crate::config::NapCatConfig;
use crate::spool::{GapStatus, IngressSpool, SpooledEvent};
use shenko_types::ids::EntityId;

/// How long an outbound action waits for its `echo` response before the
/// outcome is declared unknown.
pub const SEND_RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Install a process-wide rustls crypto provider if none is installed yet.
///
/// A `wss://` endpoint hands the TCP socket to rustls after connect. The
/// workspace graph enables both `ring` (through reqwest) and `aws-lc-rs`
/// (through `tokio-tungstenite`'s rustls roots feature), so rustls cannot pick
/// one itself and the handshake panics — before any structured error or JSON
/// report — unless a provider is installed first. Same choice as
/// `shenko-channel-adapters::ensure_tls_provider`; idempotent, a second call
/// is a no-op.
pub(crate) fn ensure_tls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Credential-free endpoint provenance: scheme, host and port only.
/// Userinfo, path, query and fragment are stripped so tokens or secrets
/// embedded in a configured URL can never reach logs, resource bindings or
/// sealed evidence. An unparseable URL reports a fixed marker, never raw text.
pub fn endpoint_provenance(ws_url: &str) -> String {
    match Url::parse(ws_url) {
        Ok(parsed) => {
            let mut endpoint = format!(
                "{}://{}",
                parsed.scheme(),
                parsed.host_str().unwrap_or("<redacted>")
            );
            if let Some(port) = parsed.port() {
                endpoint.push_str(&format!(":{port}"));
            }
            endpoint
        }
        Err(_) => "<unparseable ws_url>".to_string(),
    }
}

/// Build the WebSocket handshake request.
///
/// The configured transport token is sent as an `Authorization: Bearer`
/// header and marked sensitive, so it never travels in a URL, a log line or
/// an error message. A token the operator left in the URL query is moved
/// into the same header and removed from the query.
pub(crate) fn build_request(
    config: &NapCatConfig,
) -> anyhow::Result<tokio_tungstenite::tungstenite::handshake::client::Request> {
    let mut url = Url::parse(&config.ws_url)
        .map_err(|error| anyhow::anyhow!("NapCat WS URL 无效: {error}"))?;
    let query_token = url
        .query_pairs()
        .find(|(key, _)| key == "access_token")
        .map(|(_, value)| value.to_string());
    let token = config.access_token.clone().or(query_token);
    if token.is_some() {
        let pairs: Vec<(String, String)> = url::form_urlencoded::parse(
            url.query().unwrap_or_default().as_bytes(),
        )
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .filter(|(key, _)| key != "access_token")
        .collect();
        if pairs.is_empty() {
            url.set_query(None);
        } else {
            let encoded = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(pairs.iter().map(|(key, value)| (key.as_str(), value.as_str())))
                .finish();
            url.set_query(Some(&encoded));
        }
    }
    let mut request = url.as_str().into_client_request()?;
    if let Some(token) = token {
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| anyhow::anyhow!("NapCat access token 不可用作请求头"))?;
        value.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    Ok(request)
}

/// Pending outbound actions, keyed by echo token.
pub type PendingActions =
    Arc<parking_lot::Mutex<HashMap<String, oneshot::Sender<serde_json::Value>>>>;

/// OneBot v11 event from NapCat
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OneBotEvent {
    /// 由接收库赋值，不接受来自平台正文的伪造 ID；供控制 ledger 关联。
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub ingress_id: Option<EntityId>,
    pub post_type: String,
    pub time: Option<i64>,
    pub self_id: Option<u64>,
    #[serde(flatten)]
    pub data: serde_json::Value,
}

/// Outgoing message action
#[derive(Debug, Clone, Serialize)]
pub struct OneBotAction {
    pub action: String,
    pub params: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub echo: Option<String>,
}

/// Provider response to one outbound action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendReceipt {
    pub echo: String,
    /// OneBot `status`: `ok`, `failed` or `async`.
    pub status: String,
    pub retcode: i64,
    #[serde(default)]
    pub data: serde_json::Value,
    #[serde(default)]
    pub message: Option<String>,
}

impl SendReceipt {
    pub fn is_success(&self) -> bool {
        self.retcode == 0 && self.status != "failed"
    }
}

/// Read-only OneBot v11 query actions.
///
/// This is the *only* wire surface admitted for contact/identity reads. A
/// caller cannot name an arbitrary action: the allowlist is the type itself,
/// so a contact query can never reach `send_*` or another effectful action.
/// The request is correlated by `echo` exactly like outbound sends; a missing
/// response stays unknown, never an empty contact list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContactQuery {
    /// `get_login_info` — observed bot identity bound to this connection.
    LoginInfo,
    /// `get_friend_list` — full friend list (paginated client-side).
    FriendList,
    /// `get_stranger_info` — one platform profile by exact unsigned user id.
    StrangerInfo { user_id: u64, no_cache: bool },
    /// `get_group_list` — full group list (paginated client-side).
    GroupList,
    /// `get_group_member_list` — all members of one exact group.
    GroupMemberList { group_id: u64 },
    /// `get_group_member_info` — one exact member in one exact group.
    GroupMemberInfo { group_id: u64, user_id: u64, no_cache: bool },
    /// 按平台消息 ID 读取原件，发送引用前检查其会话。
    Message { message_id: serde_json::Number },
    Recent { count: usize },
    GroupHistory { group_id: u64, count: usize, message_seq: Option<u64> },
    PrivateHistory { user_id: u64, count: usize, message_seq: Option<u64> },
}

impl ContactQuery {
    /// The fixed read-only OneBot action allowlist.
    pub const ACTIONS: &'static [&'static str] = &[
        "get_login_info",
        "get_friend_list",
        "get_stranger_info",
        "get_group_list",
        "get_group_member_list",
        "get_group_member_info",
    ];

    pub const CONVERSATION_ACTIONS: &'static [&'static str] = &[
        "get_recent_contact", "get_group_msg_history", "get_friend_msg_history",
    ];

    pub(crate) fn action(&self) -> &'static str {
        match self {
            Self::Message { .. } => "get_msg",
            Self::Recent { .. } => "get_recent_contact",
            Self::GroupHistory { .. } => "get_group_msg_history",
            Self::PrivateHistory { .. } => "get_friend_msg_history",
            Self::LoginInfo => "get_login_info",
            Self::FriendList => "get_friend_list",
            Self::StrangerInfo { .. } => "get_stranger_info",
            Self::GroupList => "get_group_list",
            Self::GroupMemberList { .. } => "get_group_member_list",
            Self::GroupMemberInfo { .. } => "get_group_member_info",
        }
    }

    pub(crate) fn params(self) -> serde_json::Value {
        fn history(key: &str, peer: u64, count: usize, message_seq: Option<u64>) -> serde_json::Value {
            let mut params = serde_json::json!({key: peer.to_string(), "count": count, "reverse_order": false});
            if let Some(seq) = message_seq { params["message_seq"] = seq.to_string().into(); }
            params
        }
        match self {
            Self::Message { message_id } => serde_json::json!({"message_id": message_id}),
            Self::Recent { count } => serde_json::json!({"count": count}),
            Self::GroupHistory { group_id, count, message_seq } => history("group_id", group_id, count, message_seq),
            Self::PrivateHistory { user_id, count, message_seq } => history("user_id", user_id, count, message_seq),
            Self::LoginInfo | Self::FriendList | Self::GroupList => {
                serde_json::Value::Null
            }
            Self::StrangerInfo { user_id, no_cache } => {
                serde_json::json!({ "user_id": user_id, "no_cache": no_cache })
            }
            Self::GroupMemberList { group_id } => {
                serde_json::json!({ "group_id": group_id })
            }
            Self::GroupMemberInfo {
                group_id,
                user_id,
                no_cache,
            } => serde_json::json!({
                "group_id": group_id,
                "user_id": user_id,
                "no_cache": no_cache,
            }),
        }
    }
}

/// The observed provenance of one read-only query exchange: the exact action,
/// its echo token, which account/channel answered, when, and the untouched
/// raw frame. A caller must classify `raw` itself — a nonzero retcode or a
/// response carrying another account's `self_id` is a real observation, not a
/// silently failed request.
#[derive(Debug, Clone)]
pub struct QueryReceipt {
    /// The OneBot action that was actually sent (allowlist member).
    pub action: &'static str,
    /// Correlation token; identical semantics to outbound sends.
    pub echo: String,
    /// When this process observed the matched raw response.
    pub observed_at: chrono::DateTime<chrono::Utc>,
    /// Configured local account the connector serves (`bot_qq`), recorded as
    /// provenance — the observed `self_id` inside `raw` may legitimately
    /// disagree and must be classified, not ignored.
    pub configured_account: u64,
    /// The connector endpoint in credential-free form (scheme/host/port only).
    pub ws_url: String,
    /// The complete unmodified response frame matched to `echo`.
    pub raw: serde_json::Value,
}

impl QueryReceipt {
    /// The observed connection account, if the response carried `self_id`.
    /// A `0` or otherwise unexpected value still surfaces verbatim — callers
    /// classify it via `foreign_self_id()` rather than trusting the frame.
    pub fn observed_self_id(&self) -> Option<u64> {
        self.raw.get("self_id").and_then(|v| v.as_u64())
    }

    /// `Some(id)` only when the response binds an account that is not the
    /// configured one — a foreign-account admission attempt.
    pub fn foreign_self_id(&self) -> Option<u64> {
        match self.observed_self_id() {
            Some(id) if id != self.configured_account => Some(id),
            _ => None,
        }
    }

    /// Parsed convenience view; `raw` remains authoritative.
    pub fn receipt(&self) -> SendReceipt {
        SendReceipt {
            echo: self.echo.clone(),
            status: self
                .raw
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string(),
            retcode: self.raw.get("retcode").and_then(|v| v.as_i64()).unwrap_or(-1),
            data: self.raw.get("data").cloned().unwrap_or(serde_json::Value::Null),
            message: self
                .raw
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        }
    }
}

/// Why an outbound call did not produce a definite answer.
#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("napcat action channel closed — connector not running")]
    Disconnected,
    /// The request may have reached the provider. Never auto-retry.
    #[error("unknown outcome: {0}")]
    Unknown(String),
}

#[derive(Clone)]
pub struct NapCatClient {
    pub config: NapCatConfig,
    event_tx: mpsc::Sender<OneBotEvent>,
    action_tx: mpsc::Sender<OneBotAction>,
    /// Echo token → waiter. Shared with `run_connection_loop`.
    pub pending_actions: PendingActions,
    pub spool: Arc<IngressSpool>,
}

impl std::fmt::Debug for NapCatClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NapCatClient")
            .field("config", &self.config)
            .field("spool_pending", &self.spool.pending_count())
            .field("pending_actions", &self.pending_actions.lock().len())
            .finish()
    }
}

impl NapCatClient {
    /// 兼容临时内存模式；生产调用 open_persistent。
    pub fn new(
        config: NapCatConfig,
    ) -> (
        Self,
        mpsc::Receiver<OneBotEvent>,
        mpsc::Receiver<OneBotAction>,
    ) {
        Self::with_spool(config.clone(), Arc::new(IngressSpool::new(config.bot_qq)))
    }

    /// 生产显式选择独立持久接收库；打开失败直接返回，不退回内存。
    pub fn open_persistent(
        config: NapCatConfig,
        path: impl AsRef<std::path::Path>,
    ) -> anyhow::Result<(
        Self,
        mpsc::Receiver<OneBotEvent>,
        mpsc::Receiver<OneBotAction>,
    )> {
        let spool = Arc::new(IngressSpool::open(path, config.bot_qq)?);
        Ok(Self::with_spool(config, spool))
    }

    /// Open a connector whose ingress spool is an on-disk SQLite file under a
    /// unique temporary directory. Reception stays durable (it is a real file
    /// spool, never memory); only the location is not the runtime's data
    /// directory. Tests and non-canonical embedders use this; the subject
    /// runtime uses `open_persistent` inside its own data directory.
    pub fn open_isolated(
        config: NapCatConfig,
    ) -> anyhow::Result<(
        Self,
        mpsc::Receiver<OneBotEvent>,
        mpsc::Receiver<OneBotAction>,
    )> {
        let dir = std::env::temp_dir().join(format!(
            "shenko-napcat-spool-{}-{}",
            std::process::id(),
            shenko_types::ids::EntityId::new()
        ));
        std::fs::create_dir_all(&dir)?;
        Self::open_persistent(config, dir.join("ingress.sqlite"))
    }

    fn with_spool(
        config: NapCatConfig,
        spool: Arc<IngressSpool>,
    ) -> (
        Self,
        mpsc::Receiver<OneBotEvent>,
        mpsc::Receiver<OneBotAction>,
    ) {
        let (event_tx, event_rx) = mpsc::channel(256);
        let (action_tx, action_rx) = mpsc::channel(256);
        (
            Self {
                config,
                event_tx,
                action_tx,
                pending_actions: Arc::new(parking_lot::Mutex::new(HashMap::new())),
                spool,
            },
            event_rx,
            action_rx,
        )
    }

    /// Sender for inbound events; hand to `run_connection_loop`.
    pub fn event_sender(&self) -> mpsc::Sender<OneBotEvent> {
        self.event_tx.clone()
    }

    /// Send a private message via NapCat, generating a fresh echo token.
    pub async fn send_private_message(
        &self,
        user_id: u64,
        message: &str,
    ) -> Result<SendReceipt, SendError> {
        let echo = uuid::Uuid::new_v4().to_string();
        self.send_private_message_with_echo(user_id, message, echo)
            .await
    }

    /// Send a group message via NapCat, generating a fresh echo token.
    pub async fn send_group_message(
        &self,
        group_id: u64,
        message: &str,
    ) -> Result<SendReceipt, SendError> {
        let echo = uuid::Uuid::new_v4().to_string();
        self.send_group_message_with_echo(group_id, message, echo)
            .await
    }

    /// Send a private message using a caller-supplied echo token (the durable
    /// operation ledger keeps the same token so late echoes are attributable).
    pub async fn send_private_message_with_echo(
        &self,
        user_id: u64,
        message: &str,
        echo: String,
    ) -> Result<SendReceipt, SendError> {
        self.send_action_with_echo(
            "send_private_msg",
            serde_json::json!({ "user_id": user_id, "message": message }),
            echo,
        )
        .await
    }

    /// Send a group message using a caller-supplied echo token.
    pub async fn send_group_message_with_echo(
        &self,
        group_id: u64,
        message: &str,
        echo: String,
    ) -> Result<SendReceipt, SendError> {
        self.send_action_with_echo(
            "send_group_msg",
            serde_json::json!({ "group_id": group_id, "message": message }),
            echo,
        )
        .await
    }

    /// Enqueue one action and await its correlated response.
    ///
    /// The action name and parameters are the caller's; the plugin layer
    /// decides which platform action a publication becomes.
    pub async fn send_action_with_echo(
        &self,
        action: &str,
        params: serde_json::Value,
        echo: String,
    ) -> Result<SendReceipt, SendError> {
        self.send_action_value(action, params, echo.clone())
            .await
            .map(|value| SendReceipt {
                echo,
                status: value
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
                retcode: value.get("retcode").and_then(|v| v.as_i64()).unwrap_or(-1),
                data: value
                    .get("data")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
                message: value
                    .get("message")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            })
    }

    /// Enqueue one action and await the raw correlated response frame.
    /// Echo matching is the single correlation path shared with outbound
    /// sends: duplicate, late and unmatched responses never reach the caller.
    async fn send_action_value(
        &self,
        action: &str,
        params: serde_json::Value,
        echo: String,
    ) -> Result<serde_json::Value, SendError> {
        let (tx, rx) = oneshot::channel();
        self.pending_actions.lock().insert(echo.clone(), tx);

        let action = OneBotAction {
            action: action.to_string(),
            params,
            echo: Some(echo.clone()),
        };
        // A queue that stays full (a long outage) must not hang the caller.
        // An action that never entered the queue never left the process.
        if !matches!(tokio::time::timeout(SEND_RESPONSE_TIMEOUT, self.action_tx.send(action)).await, Ok(Ok(()))) {
            self.pending_actions.lock().remove(&echo);
            return Err(SendError::Disconnected);
        }

        match tokio::time::timeout(SEND_RESPONSE_TIMEOUT, rx).await {
            Ok(Ok(value)) => Ok(value),
            // The connector dropped the waiter (disconnect/cancel) — the action
            // may already have been written to the socket. Unknown, not failed.
            Ok(Err(_)) => Err(SendError::Unknown(
                "connector dropped pending action".into(),
            )),
            Err(_) => {
                // Late responses for this echo are ignored by the reader loop.
                self.pending_actions.lock().remove(&echo);
                Err(SendError::Unknown(format!(
                    "no response within {}s",
                    SEND_RESPONSE_TIMEOUT.as_secs()
                )))
            }
        }
    }

    /// Run one read-only contact/identity query over the same connection and
    /// echo protocol as outbound sends.
    ///
    /// The wire surface is fixed by `ContactQuery`; this method cannot send
    /// messages or perform any mutating action. The returned receipt carries
    /// the untouched raw frame plus connection provenance; classification
    /// (retcode, foreign `self_id`, payload shape) is the caller's job.
    ///
    /// `SendError::Disconnected` means the request provably never reached the
    /// socket; `SendError::Unknown` means it may have been delivered — the
    /// caller must reconcile instead of assuming no answer.
    pub async fn query(&self, query: ContactQuery) -> Result<QueryReceipt, SendError> {
        let echo = uuid::Uuid::new_v4().to_string();
        self.query_with_echo(query, echo).await
    }

    /// Read-only query with a caller-supplied echo token, mirroring
    /// `send_*_with_echo` so a durable caller can keep the same token.
    pub async fn query_with_echo(
        &self,
        query: ContactQuery,
        echo: String,
    ) -> Result<QueryReceipt, SendError> {
        let action = query.action();
        let params = query.params();
        let raw = self.send_action_value(action, params, echo.clone()).await?;
        Ok(QueryReceipt {
            action,
            echo,
            observed_at: chrono::Utc::now(),
            configured_account: self.config.bot_qq,
            ws_url: endpoint_provenance(&self.config.ws_url),
            raw,
        })
    }

    /// Run the WS connection loop — reconnects on disconnect
    pub async fn run_connection_loop(
        config: NapCatConfig,
        event_tx: mpsc::Sender<OneBotEvent>,
        action_rx: mpsc::Receiver<OneBotAction>,
        pending_actions: PendingActions,
        spool: Arc<IngressSpool>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        // Replay can wait on bounded subject admission without stopping the socket.
        // Both futures are scoped here: an error stops the connector, not a detached task.
        let result = tokio::select! {
            result = Self::delivery_loop(event_tx, spool.clone(), cancel.clone()) => result,
            result = Self::connection_loop(
                config, action_rx, pending_actions.clone(), spool.clone(), cancel,
            ) => result,
        };
        spool.record_disconnect()?;
        pending_actions.lock().clear();
        if let Err(err) = &result {
            error!(err=%err, "NapCat: 接收循环失败，未确认事件留待重开核对");
        }
        result
    }

    /// Hand every pending spooled event to `event_tx`. `run_connection_loop`
    /// already runs it; a source without a socket runs it alone.
    pub async fn delivery_loop(
        event_tx: mpsc::Sender<OneBotEvent>,
        spool: Arc<IngressSpool>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        // Process-local delivery watermark, NOT an ACK. Never reset it on a scan
        // or socket reconnect; a process reopen intentionally replays stable IDs.
        let mut after = 0;
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(100));
        loop {
            let events = spool.pending_after(after, 256)?;
            if events.is_empty() {
                tokio::select! {
                    _ = tick.tick() => {},
                    _ = cancel.cancelled() => return Ok(()),
                }
                continue;
            }
            for event in events {
                let seq = event.seq;
                if !Self::deliver_spooled(&event_tx, &spool, event, &cancel).await? {
                    return Ok(());
                }
                after = seq;
                // SQLite settlement is synchronous; do not monopolize a
                // single-thread executor across a page of disk-backed writes.
                tokio::task::yield_now().await;
            }
        }
    }

    async fn connection_loop(
        config: NapCatConfig,
        mut action_rx: mpsc::Receiver<OneBotAction>,
        pending_actions: PendingActions,
        spool: Arc<IngressSpool>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        let existing_gaps = spool.gaps()?;
        let last_observed = spool.last_observed_at()?;
        let had_prior_state = last_observed.is_some() || !existing_gaps.is_empty();
        let startup_disconnected_at =
            backfill::startup_disconnect_anchor(&existing_gaps, last_observed, chrono::Utc::now());
        // A process reopen is itself an uncovered interval.
        spool.record_disconnect_at(startup_disconnected_at)?;
        let mut ever_connected = false;
        loop {
            if cancel.is_cancelled() {
                break;
            }

            let request = build_request(&config)?;

            info!(url=%endpoint_provenance(&config.ws_url), "NapCat: connecting");

            ensure_tls_provider();
            let connected = tokio::select! {
                result = connect_async(request) => result,
                _ = cancel.cancelled() => break,
            };
            match connected {
                Err(e) => {
                    warn!(err=%e, "NapCat: connection failed, retrying in {}ms", config.reconnect_interval_ms);
                    tokio::select! {
                        _ = tokio::time::sleep(tokio::time::Duration::from_millis(config.reconnect_interval_ms)) => {},
                        _ = cancel.cancelled() => break,
                    }
                    continue;
                }
                Ok((mut ws_stream, _)) => {
                    info!("NapCat: connected");
                    spool.record_reconnect()?;

                    let mut enter_steady_state = true;
                    if config.backfill_on_reconnect {
                        let reconciling = spool.reconciling_gaps()?;
                        if !reconciling.is_empty() {
                            if ever_connected || had_prior_state {
                                match backfill::reconcile_reconnecting_gaps(
                                    &mut ws_stream,
                                    &spool,
                                    config.bot_qq,
                                    &reconciling,
                                    &cancel,
                                )
                                .await?
                                {
                                    BackfillOutcome::Completed(summary) => {
                                        info!(
                                            status = ?summary.status,
                                            chats_checked = summary.chats_checked,
                                            messages_fetched = summary.messages_fetched,
                                            messages_ingested = summary.messages_ingested,
                                            live_buffered = summary.live_buffered,
                                            "NapCat: gap backfill finished"
                                        );
                                    }
                                    BackfillOutcome::Disconnected | BackfillOutcome::Cancelled => {
                                        spool.record_disconnect()?;
                                        enter_steady_state = false;
                                    }
                                }
                            } else {
                                // First connection of a brand-new spool has no
                                // prior offline interval to backfill; settle
                                // the startup marker so future reconnect
                                // windows start at the actual disconnect.
                                let ids: Vec<EntityId> =
                                    reconciling.iter().map(|gap| gap.gap_id).collect();
                                spool.settle_reconciling_gaps(&ids, GapStatus::Acknowledged)?;
                            }
                        }
                    }
                    ever_connected = true;

                    if enter_steady_state {
                        let (mut write, mut read) = ws_stream.split();
                        // A dead peer (half-open socket, wedged NapCat) never
                        // closes the stream; the idle deadline notices it, and
                        // pings keep a live but quiet peer answering.
                        let idle_deadline = std::time::Duration::from_millis(config.idle_deadline_ms.max(1));
                        let ping_interval = idle_deadline / 3;
                        let mut last_frame = tokio::time::Instant::now();
                        let mut ping = tokio::time::interval_at(last_frame + ping_interval, ping_interval);
                        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

                        loop {
                            tokio::select! {
                                msg = read.next() => {
                                    if matches!(msg, Some(Ok(_))) {
                                        last_frame = tokio::time::Instant::now();
                                    }
                                    match msg {
                                        Some(Ok(Message::Text(text))) => {
                                            let value: serde_json::Value = match serde_json::from_str(&text) {
                                                Ok(v) => v,
                                                Err(e) => {
                                                    warn!(err=%e, "NapCat: non-JSON message");
                                                    continue;
                                                }
                                            };

                                            if value.get("post_type").is_some() {
                                                // 原文先落盘，再解析和交付。解析失败仍可从接收库恢复。
                                                // Connectivity frames stay out of the
                                                // subject inbox: a heartbeat is
                                                // evidence the socket is alive, not a
                                                // message a person wrote.
                                                spool.ingest(value)?;
                                            } else if let Some(echo) = value.get("echo").and_then(|v| v.as_str()) {
                                                // Action response — route to its waiter.
                                                let waiter = pending_actions.lock().remove(echo);
                                                match waiter {
                                                    Some(tx) => { let _ = tx.send(value); }
                                                    None => {
                                                        // E.g. a response that arrived after our timeout.
                                                        // The ledger marks it unknown and reconciles later.
                                                        tracing::debug!(echo, "NapCat: unmatched action response");
                                                    }
                                                }
                                            } else {
                                                tracing::debug!("NapCat: unrecognized message");
                                            }
                                        }
                                        Some(Ok(Message::Close(_))) | None => {
                                            warn!("NapCat: connection closed");
                                            spool.record_disconnect()?;
                                            break;
                                        }
                                        Some(Err(e)) => {
                                            warn!(err=%e, "NapCat: WS error");
                                            spool.record_disconnect()?;
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                                action = action_rx.recv() => {
                                    match action {
                                        Some(a) => {
                                            // A caller that already timed out recorded this
                                            // action as Unknown; writing it now would deliver
                                            // it late and unreconciled.
                                            if a.echo.as_ref().is_some_and(|echo| !pending_actions.lock().contains_key(echo)) {
                                                tracing::debug!(action = %a.action, "NapCat: dropping an action whose caller stopped waiting");
                                                continue;
                                            }
                                            let json = serde_json::to_string(&a)?;
                                            match tokio::time::timeout(SEND_RESPONSE_TIMEOUT, write.send(Message::Text(json.into()))).await {
                                                Ok(Ok(())) => {}
                                                Ok(Err(e)) => {
                                                    warn!(err=%e, "NapCat: send failed");
                                                    spool.record_disconnect()?;
                                                    break;
                                                }
                                                Err(_) => {
                                                    warn!("NapCat: socket write stalled; reconnecting");
                                                    spool.record_disconnect()?;
                                                    break;
                                                }
                                            }
                                        }
                                        None => break,
                                    }
                                }
                                _ = ping.tick() => {
                                    if !matches!(tokio::time::timeout(SEND_RESPONSE_TIMEOUT, write.send(Message::Ping(Vec::new().into()))).await, Ok(Ok(()))) {
                                        warn!("NapCat: ping could not be written; reconnecting");
                                        spool.record_disconnect()?;
                                        break;
                                    }
                                }
                                _ = tokio::time::sleep_until(last_frame + idle_deadline) => {
                                    // A half-open socket or a wedged NapCat never
                                    // closes; recording the disconnect lets the
                                    // reconnect path backfill the silent window.
                                    warn!(idle_ms = config.idle_deadline_ms, "NapCat: no frame received; reconnecting");
                                    spool.record_disconnect()?;
                                    break;
                                }
                                _ = cancel.cancelled() => { spool.record_disconnect()?; break; }
                            }
                        }
                    }

                    // This connection is gone. Every action still waiting may
                    // have reached NapCat before the socket dropped, so its
                    // outcome is unknown — wake the callers instead of letting
                    // them sit until timeout. Actions still sitting in the
                    // queue were never written; discard them so they are not
                    // silently transmitted on the next connection while their
                    // callers were told "unknown". reconcile, no
                    // implicit retry.
                    while action_rx.try_recv().is_ok() {}
                    pending_actions.lock().clear();
                }
            }

            if cancel.is_cancelled() {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(
                config.reconnect_interval_ms,
            ))
            .await;
        }
        pending_actions.lock().clear();
        info!("NapCat: connection loop terminated");
        Ok(())
    }

    async fn deliver_spooled(
        event_tx: &mpsc::Sender<OneBotEvent>,
        spool: &IngressSpool,
        event: SpooledEvent,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<bool> {
        let mut normalized = match serde_json::from_value::<OneBotEvent>(event.raw) {
            Ok(value) => value,
            Err(err) => {
                warn!(id=%event.spool_id, err=%err, "NapCat: 解析失败，保留原始 pending 事件");
                return Ok(true);
            }
        };
        // flatten 中保留的平台同名字段不能在序列化时伪造本地身份。
        if let Some(data) = normalized.data.as_object_mut() {
            data.remove("ingress_id");
        }
        normalized.ingress_id = Some(event.spool_id);
        tokio::select! {
            sent = event_tx.send(normalized) => {
                sent.map_err(|_| anyhow::anyhow!("NapCat 消费 channel 已关闭，事件仍未确认"))?;
            }
            _ = cancel.cancelled() => return Ok(false),
        }
        spool.mark_delivered(event.spool_id)?;
        // 不调用 ack：channel 成功不等于主体已提交处置。
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;
    use std::time::Duration;

    #[tokio::test]
    async fn socket_persists_new_observations_while_replay_is_backpressured() {
        let dir = std::env::temp_dir().join(format!("shenko-backpressure-{}", EntityId::new()));
        std::fs::create_dir(&dir).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = NapCatConfig {
            ws_url: format!("ws://{}", listener.local_addr().unwrap()),
            bot_qq: 9,
            ..Default::default()
        };
        let (client, mut rx, actions) = NapCatClient::open_persistent(config.clone(), dir.join("ingress.sqlite")).unwrap();
        let raw = |id| json!({"post_type":"message", "message_type":"group", "group_id":7,
            "user_id":8, "message_id":id, "raw_message":"original", "sender":{"nickname":"before"}});
        let mut first = None;
        for id in 1..=600 {
            let event = client.spool.ingest(raw(id)).unwrap().event().unwrap();
            if id == 1 { first = Some(event.spool_id); }
        }
        let (stop_tx, stop_rx) = oneshot::channel();
        let (connected_tx, connected_rx) = oneshot::channel();
        let (live_tx, live_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = connected_tx.send(());
            let _ = live_rx.await;
            let mut metadata = raw(1);
            metadata["sender"]["nickname"] = json!("after");
            let mut conflict = metadata.clone();
            conflict["raw_message"] = json!("changed command");
            for value in [raw(601), metadata, conflict] {
                ws.send(Message::Text(value.to_string().into())).await.unwrap();
            }
            let _ = stop_rx.await;
        });
        let cancel = tokio_util::sync::CancellationToken::new();
        let connector = tokio::spawn(NapCatClient::run_connection_loop(
            config, client.event_sender(), actions, client.pending_actions.clone(), client.spool.clone(), cancel.clone(),
        ));
        // Establish the connection despite the >channel-size durable backlog.
        tokio::time::timeout(Duration::from_secs(5), connected_rx).await.unwrap().unwrap();
        // Let delivery hit real backpressure, then send new socket observations.
        tokio::time::timeout(Duration::from_secs(60), async {
            while rx.len() != 256 { tokio::time::sleep(Duration::from_millis(10)).await; }
        }).await.unwrap();
        live_tx.send(()).unwrap();
        // No consumer drains the bounded channel until the socket has durably
        // accepted a fresh event and conflicting observations of the first one.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if client.spool.cursor().unwrap().last_seq == 601
                    && client.spool.observations(first.unwrap()).unwrap().len() == 3 { break; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert_eq!(rx.len(), 256);
        let observations = client.spool.observations(first.unwrap()).unwrap();
        assert_eq!(observations[1].kind, crate::spool::ObservationKind::MetadataOnly);
        assert_eq!(observations[2].kind, crate::spool::ObservationKind::Conflict);
        let mut ids = HashSet::new();
        for _ in 0..601 {
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
            assert!(ids.insert(event.ingress_id.unwrap()));
        }
        assert!(tokio::time::timeout(Duration::from_millis(250), rx.recv()).await.is_err());
        assert_eq!(client.spool.pending_count().unwrap(), 601); // channel delivery is never ACK
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), connector).await.unwrap().unwrap().unwrap();
        let _ = stop_tx.send(());
        server.await.unwrap();
        let reopened = IngressSpool::open(dir.join("ingress.sqlite"), 9).unwrap();
        assert_eq!(reopened.pending_count().unwrap(), 601);
        assert_eq!(reopened.consume(1).unwrap()[0].spool_id, first.unwrap());
        // Keep the fixture on container disk for independent inspection.
    }

    /// A peer that accepts the socket and then never sends a frame (a wedged
    /// NapCat, a half-open connection) is treated as dead: the connector
    /// records the silent window as a disconnect and connects again. The
    /// server below never reads, so the connector's pings also go unanswered:
    /// this is the "ping sent, no pong" case.
    #[tokio::test]
    async fn a_silent_connection_is_reconnected_after_the_idle_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = NapCatConfig {
            ws_url: format!("ws://{}", listener.local_addr().unwrap()),
            bot_qq: 9,
            reconnect_interval_ms: 50,
            idle_deadline_ms: 300,
            ..Default::default()
        };
        let (client, _events, actions) = NapCatClient::new(config.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        let connector = tokio::spawn(NapCatClient::run_connection_loop(
            config.clone(),
            client.event_sender(),
            actions,
            client.pending_actions.clone(),
            client.spool.clone(),
            cancel.clone(),
        ));
        // Hold the first socket open without ever reading or answering it,
        // so not even the ping gets a pong.
        let (first, _) = listener.accept().await.unwrap();
        let _silent = tokio_tungstenite::accept_async(first).await.unwrap();
        let second = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await;
        assert!(second.is_ok(), "the connector never gave up on the silent socket");
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), connector).await.unwrap().unwrap().unwrap();
    }

    /// A quiet but live peer is kept: it sends no events, but it answers the
    /// connector's pings, and those pongs alone keep the idle deadline from
    /// expiring, so the connector never reconnects.
    #[tokio::test]
    async fn a_quiet_peer_that_answers_pings_keeps_its_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = NapCatConfig {
            ws_url: format!("ws://{}", listener.local_addr().unwrap()),
            bot_qq: 9,
            reconnect_interval_ms: 50,
            idle_deadline_ms: 300,
            ..Default::default()
        };
        let (client, _events, actions) = NapCatClient::new(config.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        let connector = tokio::spawn(NapCatClient::run_connection_loop(
            config.clone(),
            client.event_sender(),
            actions,
            client.pending_actions.clone(),
            client.spool.clone(),
            cancel.clone(),
        ));
        let (first, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(first).await.unwrap();
        // Reading drives tungstenite's automatic pong; no data frame is sent.
        let pings = tokio::spawn(async move {
            let mut pings = 0_u32;
            while let Some(Ok(message)) = ws.next().await {
                if matches!(message, Message::Ping(_)) {
                    pings += 1;
                }
            }
            pings
        });
        // Several idle deadlines pass without a reconnect.
        let second = tokio::time::timeout(Duration::from_millis(1_500), listener.accept()).await;
        assert!(second.is_err(), "a live peer answering pings was reconnected");
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), connector).await.unwrap().unwrap().unwrap();
        assert!(pings.await.unwrap() >= 3, "the connector did not keep pinging the quiet peer");
    }

    /// Loopback OneBot read: the request is echo-correlated, the untouched raw
    /// frame and credential-free connection provenance come back, and a
    /// duplicate response frame can never reach a second caller.
    #[tokio::test]
    async fn contact_query_matches_echo_with_provenance_and_ignores_duplicates() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = NapCatConfig {
            // Embedded credentials must never survive into receipts or logs.
            ws_url: format!(
                "ws://token:secret@{}/p?access_token=redacted-secret",
                addr
            ),
            bot_qq: 9,
            reconnect_interval_ms: 50,
            ..Default::default()
        };
        let (client, _events, actions) = NapCatClient::new(config.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        let connector = tokio::spawn(NapCatClient::run_connection_loop(
            config.clone(),
            client.event_sender(),
            actions,
            client.pending_actions.clone(),
            client.spool.clone(),
            cancel.clone(),
        ));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let Some(Ok(Message::Text(text))) = ws.next().await else {
                panic!("no request");
            };
            let request: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(request["action"].as_str().unwrap(), "get_friend_list");
            let echo = request["echo"].as_str().unwrap().to_string();
            // The provider answers the same echo twice; the waiter is gone
            // after the first match and the duplicate is dropped unmatched.
            for _ in 0..2 {
                ws.send(Message::Text(json!({
                    "status": "ok", "retcode": 0, "echo": echo,
                    "data": [
                        {"user_id": 1001u64, "nickname": "阿澈", "remark": "澈"},
                        {"user_id": 18446744073709551615u64, "nickname": "高位", "remark": ""}
                    ],
                    "self_id": 9u64,
                }).to_string().into())).await.unwrap();
            }
            echo
        });
        let friends = tokio::time::timeout(Duration::from_secs(10), async {
            client.query(ContactQuery::FriendList).await
        }).await.unwrap().unwrap();
        assert_eq!(friends.action, "get_friend_list");
        assert_eq!(friends.configured_account, 9);
        assert_eq!(
            friends.ws_url,
            format!("ws://{addr}")
        );
        assert!(!friends.ws_url.contains("secret") && !friends.ws_url.contains('?'));
        assert_eq!(friends.observed_self_id(), Some(9));
        assert_eq!(friends.foreign_self_id(), None);
        assert!(friends.receipt().is_success());
        // The exact unsigned id survives the raw frame unmodified.
        assert_eq!(
            friends.raw.pointer("/data/1/user_id").and_then(|v| v.as_u64()),
            Some(u64::MAX)
        );
        assert_eq!(server.await.unwrap(), friends.echo);
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), connector)
            .await.unwrap().unwrap().unwrap();
    }

    /// A request whose socket dies after its pending entry was established is
    /// typed unknown (never failed, never an empty list), and a replayed frame
    /// under the old echo is ignored rather than admitted on reconnect.
    #[tokio::test]
    async fn contact_query_drop_is_unknown_and_stale_echo_not_admitted() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = NapCatConfig {
            ws_url: format!("ws://{}", listener.local_addr().unwrap()),
            bot_qq: 9,
            reconnect_interval_ms: 50,
            ..Default::default()
        };
        let (client, _events, actions) = NapCatClient::new(config.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        let connector = tokio::spawn(NapCatClient::run_connection_loop(
            config.clone(),
            client.event_sender(),
            actions,
            client.pending_actions.clone(),
            client.spool.clone(),
            cancel.clone(),
        ));
        let (first_echo_tx, first_echo_rx) = oneshot::channel::<String>();
        let (read_ack_tx, read_ack_rx) = oneshot::channel::<()>();
        let mut first_echo_tx = Some(first_echo_tx);
        let mut read_ack_tx = Some(read_ack_tx);
        let server = tokio::spawn(async move {
            // Connection 1: answer the first request, then read the second
            // request and only then drop the socket — the pending entry is
            // provably established before the disconnect.
            {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let Some(Ok(Message::Text(text))) = ws.next().await else {
                    panic!("no first request");
                };
                let request: serde_json::Value = serde_json::from_str(&text).unwrap();
                let echo = request["echo"].as_str().unwrap().to_string();
                first_echo_tx.take().unwrap().send(echo.clone()).unwrap();
                ws.send(Message::Text(json!({
                    "status": "ok", "retcode": 0, "echo": echo,
                    "data": [{"group_id": 100u64, "group_name": "g"}],
                }).to_string().into())).await.unwrap();
                let Some(Ok(Message::Text(text))) = ws.next().await else {
                    panic!("no second request on the first connection");
                };
                let _request: serde_json::Value = serde_json::from_str(&text).unwrap();
                // Pending entry exists; now the socket dies unanswered.
                read_ack_tx.take().unwrap().send(()).unwrap();
            }
            // Connection 2: read the next real request, then replay the first
            // echo's frame before answering — the stale frame must not be
            // admitted as the new answer.
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = first_echo_rx.await.unwrap();
            let Some(Ok(Message::Text(text))) = ws.next().await else {
                panic!("no request on the second connection");
            };
            let request: serde_json::Value = serde_json::from_str(&text).unwrap();
            let echo = request["echo"].as_str().unwrap().to_string();
            ws.send(Message::Text(json!({
                "status": "ok", "retcode": 0, "echo": first,
                "data": [{"group_id": 100u64, "group_name": "stale"}],
            }).to_string().into())).await.unwrap();
            ws.send(Message::Text(json!({
                "status": "ok", "retcode": 0, "echo": echo,
                "data": [{"group_id": 200u64, "group_name": "fresh"}],
            }).to_string().into())).await.unwrap();
            echo
        });
        let first = tokio::time::timeout(Duration::from_secs(10), async {
            client.query(ContactQuery::GroupList).await
        }).await.unwrap().unwrap();
        assert_eq!(first.raw.pointer("/data/0/group_id").and_then(|v| v.as_u64()), Some(100));
        let dropped = tokio::spawn({
            let client = client.clone();
            async move {
                client.query(ContactQuery::StrangerInfo { user_id: 7, no_cache: false }).await
            }
        });
        // The server has received the second request: its pending entry is
        // established before the socket closes, so the outcome is provably
        // unknown delivery, not "never sent".
        read_ack_rx.await.unwrap();
        let dropped = tokio::time::timeout(Duration::from_secs(10), dropped)
            .await.unwrap().unwrap();
        assert!(matches!(dropped, Err(SendError::Unknown(_))));
        // The next real query is written on the reconnected socket; the server
        // answers it only after replaying a stale frame under the first echo.
        let third = tokio::time::timeout(Duration::from_secs(10), async {
            client.query(ContactQuery::GroupList).await
        }).await.unwrap().unwrap();
        // Stale-echo admission is impossible: the matched answer is the fresh
        // one bound to this request's own echo.
        assert_eq!(third.raw.pointer("/data/0/group_name").and_then(|v| v.as_str()), Some("fresh"));
        assert_ne!(third.echo, first.echo);
        assert_eq!(server.await.unwrap(), third.echo);
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), connector)
            .await.unwrap().unwrap().unwrap();
    }
}
