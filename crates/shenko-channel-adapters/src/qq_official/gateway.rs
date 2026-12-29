//! The official QQ bot gateway session.
//!
//! The official platform pushes events over a WebSocket that behaves like a
//! versioned session:
//!
//! | opcode | meaning |
//! | --- | --- |
//! | 0 | Dispatch — one event |
//! | 1 | Heartbeat — the client answers with the newest sequence |
//! | 2 | Identify — the client authenticates and subscribes |
//! | 6 | Resume — the client restores a session and asks for the gap |
//! | 7 | Reconnect — the server asks the client to reconnect |
//! | 9 | Invalid Session — the session cannot be resumed |
//! | 10 | Hello — the server's first frame, carries the heartbeat interval |
//! | 11 | Heartbeat ACK |
//!
//! The session id and the newest sequence form the CURSOR. They are written
//! to disk before they are used, so a restart resumes instead of silently
//! skipping the events that arrived while the process was down. The cursor is
//! per account: it never mixes two bots.
//!
//! One gateway connection belongs to one bot account. This module never
//! starts a second personality and never answers an event on its own.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::common::{
    HealthState, ReplyContext, ReplyContextCache, endpoint_provenance, ensure_tls_provider,
    integer_field,
};
use crate::ingress::SharedAdapterIngress;

use super::api::QqOfficialApi;
use super::config::QqOfficialConfig;
use super::events::{QQ_OFFICIAL_KIND_GROUP, QQ_OFFICIAL_SOURCE, classify};
use super::group_names::{GroupNameCache, group_name_from_label, labeled_group_name};

/// The longest wait between two connection attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// How long one connection may take to reach a sent identify or resume.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

type GatewaySocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// What the platform's close code asks of the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterClose {
    Resume,
    Identify,
    /// The bot was taken down or banned; no connection is allowed.
    Stop,
}

/// The platform's rule: rate limit and expiry keep the session, a bot that is
/// down or banned must not connect, every other platform code identifies again.
fn after_close(code: u16) -> AfterClose {
    match code {
        4914 | 4915 => AfterClose::Stop,
        4008 | 4009 => AfterClose::Resume,
        4000..=4999 => AfterClose::Identify,
        _ => AfterClose::Resume,
    }
}

/// The durable cursor of one gateway session.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GatewayCursor {
    /// The session id the platform issued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The newest sequence the client has seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
}

/// Where one account's gateway cursor is stored.
pub fn cursor_path(data_dir: &Path, account: &str) -> PathBuf {
    data_dir.join(format!("qq-official-gateway-{account}.json"))
}

/// Read a stored cursor; a missing or unreadable file means "no cursor".
pub async fn load_cursor(path: &Path) -> GatewayCursor {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => GatewayCursor::default(),
    }
}

/// Write the cursor so a restart can resume.
pub async fn store_cursor(path: &Path, cursor: &GatewayCursor) -> Result<(), String> {
    let text = serde_json::to_string_pretty(cursor)
        .map_err(|error| format!("gateway cursor encode failed: {error}"))?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| format!("gateway cursor directory failed: {error}"))?;
    }
    let temporary = path.with_extension("json.tmp");
    tokio::fs::write(&temporary, text)
        .await
        .map_err(|error| format!("gateway cursor write failed: {error}"))?;
    tokio::fs::rename(temporary, path)
        .await
        .map_err(|error| format!("gateway cursor replace failed: {error}"))
}

/// Why a gateway session stopped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GatewayError {
    /// The gateway address could not be obtained.
    #[error("qq official gateway unavailable: {0}")]
    Unavailable(String),
    /// The transport failed.
    #[error("qq official gateway transport failed: {0}")]
    Transport(String),
    /// The platform closed the session.
    #[error("qq official gateway closed: {0}")]
    Closed(String),
    /// The platform does not allow this bot to connect.
    #[error("qq official gateway refuses this bot: {0}")]
    Refused(String),
    /// The event could not be made durable, so the cursor must not move.
    #[error("qq official ingress refused the event: {0}")]
    Ingress(String),
}

/// One official QQ gateway connection.
pub struct QqGatewaySession {
    config: Arc<QqOfficialConfig>,
    api: QqOfficialApi,
    health: HealthState,
    replies: ReplyContextCache,
    cursor_path: PathBuf,
    ledger: SharedAdapterIngress,
    group_names: GroupNameCache,
}

impl QqGatewaySession {
    /// Build a session for one bot account.
    pub fn new(
        config: Arc<QqOfficialConfig>,
        api: QqOfficialApi,
        health: HealthState,
        replies: ReplyContextCache,
        cursor_path: PathBuf,
        ledger: SharedAdapterIngress,
    ) -> Self {
        Self {
            config,
            api,
            health,
            replies,
            cursor_path,
            ledger,
            group_names: GroupNameCache::new(),
        }
    }

    /// Share a group-name cache with the channel plugin.
    pub fn with_group_names(mut self, group_names: GroupNameCache) -> Self {
        self.group_names = group_names;
        self
    }

    /// Run the gateway until the runtime asks it to stop.
    ///
    /// A dropped connection is retried with a bounded backoff. The platform's
    /// "reconnect" and "invalid session" opcodes decide whether the client
    /// resumes the old session or identifies a new one.
    pub async fn run(
        &self,
        cancel: CancellationToken,
    ) -> Result<(), GatewayError> {
        self.ledger.index_message_ids().map_err(GatewayError::Ingress)?;
        let mut cursor = load_cursor(&self.cursor_path).await;
        let mut backoff = Duration::from_secs(1);
        loop {
            if cancel.is_cancelled() {
                self.health
                    .transition("stopped", Some("runtime asked the connector to stop".into()))
                    .await;
                return Ok(());
            }
            self.health
                .transition("connecting", Some("opening the gateway connection".into()))
                .await;
            let started = tokio::time::Instant::now();
            let outcome = self
                .run_once(&cancel, &mut cursor)
                .await;
            match outcome {
                Ok(()) => {
                    // A clean end still means the connection is gone.
                    self.health
                        .transition("degraded", Some("gateway connection ended".into()))
                        .await;
                }
                Err(error) => {
                    self.health
                        .transition("degraded", Some(error.to_string()))
                        .await;
                    // Only the owner can lift this, so another attempt is noise.
                    if matches!(error, GatewayError::Refused(_)) {
                        tracing::error!(err=%error, "qq official gateway stops connecting");
                        cancel.cancelled().await;
                        self.health.transition("stopped", None).await;
                        return Ok(());
                    }
                }
            }
            // A connection that lasted is not part of a failure streak.
            if started.elapsed() > MAX_BACKOFF {
                backoff = Duration::from_secs(1);
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    self.health.transition("stopped", None).await;
                    return Ok(());
                }
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    /// Connect and send the identify or resume.
    async fn open(&self, cursor: &GatewayCursor) -> Result<(GatewaySocket, Duration), GatewayError> {
        let gateway = self
            .api
            .gateway_url()
            .await
            .map_err(|error| GatewayError::Unavailable(error.to_string()))?;
        tracing::info!(gateway=%endpoint_provenance(&gateway), "qq official gateway connecting");
        ensure_tls_provider();
        let (mut socket, _) = tokio_tungstenite::connect_async(&gateway)
            .await
            .map_err(|error| GatewayError::Transport(error.to_string()))?;

        let token = self
            .api
            .access_token()
            .await
            .map_err(|error| GatewayError::Unavailable(error.to_string()))?;
        let heartbeat_interval = self
            .handshake(&mut socket, &token, cursor)
            .await
            .map_err(GatewayError::Transport)?;
        Ok((socket, heartbeat_interval))
    }

    /// One connection attempt.
    async fn run_once(
        &self,
        cancel: &CancellationToken,
        cursor: &mut GatewayCursor,
    ) -> Result<(), GatewayError> {
        let opening = tokio::time::timeout(OPEN_TIMEOUT, self.open(cursor));
        let Some(opened) = cancel.run_until_cancelled(opening).await else { return Ok(()) };
        let (mut socket, heartbeat_interval) = opened
            .map_err(|_| GatewayError::Transport("gateway handshake timed out".into()))??;
        // The platform answers every heartbeat. A silent interval after one
        // means the connection is dead even if the socket never closes.
        let mut unanswered = false;
        let mut heartbeat = tokio::time::interval(heartbeat_interval);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = socket.close(None).await;
                    return Ok(());
                }
                _ = heartbeat.tick() => {
                    if unanswered {
                        return Err(GatewayError::Closed("gateway stopped answering heartbeats".into()));
                    }
                    unanswered = true;
                    let payload = json!({
                        "op": 1,
                        "d": cursor.seq,
                    });
                    socket
                        .send(Message::Text(payload.to_string().into()))
                        .await
                        .map_err(|error| GatewayError::Transport(error.to_string()))?;
                }
                message = socket.next() => {
                    let Some(message) = message else {
                        return Err(GatewayError::Closed("gateway closed the connection".into()));
                    };
                    let message = message.map_err(|error| GatewayError::Transport(error.to_string()))?;
                    unanswered = false;
                    let text = match message {
                        Message::Text(text) => text,
                        Message::Close(Some(close)) => {
                            let code = u16::from(close.code);
                            let next = after_close(code);
                            if next != AfterClose::Resume {
                                *cursor = GatewayCursor::default();
                                store_cursor(&self.cursor_path, cursor).await.map_err(GatewayError::Ingress)?;
                            }
                            let detail = format!("code {code}: {}", close.reason);
                            return Err(match next {
                                AfterClose::Stop => GatewayError::Refused(detail),
                                _ => GatewayError::Closed(detail),
                            });
                        }
                        _ => continue,
                    };
                    let frame: Value = serde_json::from_str(&text)
                        .map_err(|error| GatewayError::Transport(error.to_string()))?;
                    let opcode = frame.get("op").and_then(Value::as_i64).unwrap_or(-1);
                    match opcode {
                        0 => {
                            // Resume replays events *before* RESUMED. Even the first
                            // frame must cross the ledger before either cursor moves.
                            let event = frame["t"].as_str();
                            if event == Some("READY") {
                                let session_id = frame["d"]["session_id"].as_str()
                                    .ok_or_else(|| GatewayError::Transport("READY missing session_id".into()))?;
                                cursor.session_id = Some(session_id.to_owned());
                                cursor.seq = None;
                            } else {
                                self.handle_dispatch(&frame, cursor.session_id.as_deref()).await.map_err(GatewayError::Ingress)?;
                            }
                            if let Some(seq) = frame["s"].as_i64() {
                                cursor.seq = Some(seq);
                            }
                            store_cursor(&self.cursor_path, cursor).await.map_err(GatewayError::Ingress)?;
                            if matches!(event, Some("READY" | "RESUMED")) {
                                self.health.transition("ready", Some("gateway session established".into())).await;
                            }
                        }
                        7 => {
                            // The server asks for a reconnect; resume keeps
                            // the session so the gap is replayed.
                            return Ok(());
                        }
                        9 => {
                            // The session cannot be resumed; identify again.
                            cursor.session_id = None;
                            cursor.seq = None;
                            store_cursor(&self.cursor_path, cursor).await.map_err(GatewayError::Ingress)?;
                            return Ok(());
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// Identify or resume, and read the heartbeat interval from the Hello.
    async fn handshake(
        &self,
        socket: &mut GatewaySocket,
        token: &str,
        cursor: &GatewayCursor,
    ) -> Result<Duration, String> {
        let hello = socket
            .next()
            .await
            .ok_or_else(|| "gateway closed before the hello frame".to_string())?
            .map_err(|error| format!("gateway hello receive failed: {error}"))?;
        let Message::Text(text) = hello else {
            return Err("gateway did not send a text hello frame".to_string());
        };
        let frame: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
        if frame["op"] != 10 {
            return Err("gateway did not send Hello".into());
        }
        let interval = frame
            .get("d")
            .and_then(|data| data.get("heartbeat_interval"))
            .and_then(Value::as_u64)
            .unwrap_or(41_250);
        let interval = Duration::from_millis(interval.max(1_000));

        let payload = match (&cursor.session_id, cursor.seq) {
            (Some(session_id), Some(seq)) => json!({
                "op": 6,
                "d": {
                    "token": format!("QQBot {token}"),
                    "session_id": session_id,
                    "seq": seq,
                }
            }),
            _ => json!({
                "op": 2,
                "d": {
                    "token": format!("QQBot {token}"),
                    "intents": self.config.intents,
                    "shard": self.config.shard,
                    "properties": {
                        "$os": "linux",
                        "$browser": "shenko",
                        "$device": "shenko",
                    }
                }
            }),
        };
        socket
            .send(Message::Text(payload.to_string().into()))
            .await
            .map_err(|error| format!("identify failed: {error}"))?;

        Ok(interval)
    }

    /// Classify one dispatch frame and make it durable.
    ///
    /// The classified envelope and the platform's own frame are written to the
    /// account's ingress ledger before the cursor advances. An error here is
    /// returned to `run_once`, which ends the connection without storing the
    /// new sequence: the platform replays the window.
    async fn handle_dispatch(&self, frame: &Value, session: Option<&str>) -> Result<(), String> {
        let Some(envelope) = classify(&self.config, frame) else {
            return Ok(());
        };
        self.health.observe_event().await;
        if envelope.message_id.is_empty() {
            self.ledger.quarantine_missing_id(
                QQ_OFFICIAL_SOURCE,
                session.unwrap_or_default(),
                frame,
            )?;
            tracing::warn!("QQ dispatch quarantined without a platform message id");
            return Ok(());
        }
        // Older ledgers used gateway s as the revision. Compare the original
        // frame's business sequence, never the old revision or the new s.
        let sequence = integer_field(&frame["d"], "msg_seq");
        let original =
            self.ledger
                .original_message(QQ_OFFICIAL_SOURCE, &envelope.message_id, |event| {
                    event.envelope.account == envelope.account
                        && event.envelope.conversation == envelope.conversation
                        && integer_field(&event.raw["d"], "msg_seq") == sequence
                })?;
        let (envelope, replay) = match original {
            Some(original) => {
                // A replayed envelope already carries the label its own
                // ingress wrote, so it is used as it stands. It is never put
                // back into the name cache: inserting it would renew the
                // 20-minute freshness, and every expiry would then reload the
                // same old name so `resolve` stopped calling `group_info`,
                // hiding a later rename for as long as the group stayed
                // active.
                (original, true)
            }
            None => {
                let mut envelope = envelope;
                if let Some(target) = envelope.reply_target.as_mut()
                    && target.kind == QQ_OFFICIAL_KIND_GROUP
                {
                    // The newest persisted label for this conversation is one
                    // indexed seek on `adapter_ingress_reply_target`. It is
                    // only a fallback for a cold cache or an API outage, so it
                    // is read and never inserted into the name cache: an
                    // inserted name would stay fresh, and each expiry would
                    // reload the same old label instead of letting `resolve`
                    // refresh from `group_info` and discover a rename.
                    let persisted = if self.group_names.get(&target.id).is_none() {
                        self.ledger
                            .latest_reply_label(&target.id, &target.kind)
                            .ok()
                            .flatten()
                            .and_then(|label| group_name_from_label(&label))
                    } else {
                        None
                    };
                    if let Some(name) = self.group_names.resolve(&self.api, &target.id).await {
                        target.label = labeled_group_name(&name);
                    } else if let Some(name) = persisted {
                        target.label = labeled_group_name(&name);
                    }
                }
                let recorded = self.ledger.record(QQ_OFFICIAL_SOURCE, &envelope, frame)?;
                if recorded.is_new() {
                    (envelope, false)
                } else {
                    let stored = self
                        .ledger
                        .event(recorded.event_id())?
                        .ok_or("recorded QQ event missing")?;
                    if stored.envelope.conversation != envelope.conversation {
                        return Err(
                            "QQ message identity conflicts with another conversation".into()
                        );
                    }
                    (stored.envelope, true)
                }
            }
        };
        // 互动 ID 只能作为 event_id 或用于回应，不能覆盖普通消息的 msg_id。
        if frame["t"] != super::events::QQ_OFFICIAL_EVENT_INTERACTION_CREATE
            && let Some(target) = &envelope.reply_target {
            let conversation = target.conversation.as_ref().unwrap_or(&target.id);
            self.replies.record_ordered(
                conversation,
                ReplyContext {
                    message_id: envelope.message_id,
                    context_token: None,
                    thread_id: None,
                    at: envelope.occurred_at.unwrap_or(envelope.received_at),
                },
                replay,
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::common::PlatformHttp;
    use crate::ingress::AdapterIngress;

    use super::*;

    const GROUP: &str = "A7DE841309BF462D925FC8B0E6974381";

    /// A pushed group frame; `id` and `msg_seq` form its ledger identity.
    fn group_frame(message_id: &str, msg_seq: i64) -> Value {
        json!({
            "op": 0,
            "t": "GROUP_AT_MESSAGE_CREATE",
            "d": {
                "id": message_id,
                "msg_seq": msg_seq,
                "group_openid": GROUP,
                "author": {"member_openid": "U1", "username": "Alice"},
                "content": "周末聚餐吗？",
            }
        })
    }

    /// A config whose API hosts are a certainly-closed port, so a test that
    /// reaches the network fails fast instead of hanging on the real API.
    fn test_config() -> QqOfficialConfig {
        let mut config = QqOfficialConfig::new("app-1", "secret-1");
        config.api_base = "http://127.0.0.1:9".to_string();
        config.token_base = "http://127.0.0.1:9".to_string();
        config
    }

    fn test_ledger() -> Arc<AdapterIngress> {
        let ledger = Arc::new(AdapterIngress::in_memory("qq-official", "qq:app-1").expect("ingress"));
        ledger.index_reply_targets().expect("reply target index");
        ledger
    }

    fn session(
        config: Arc<QqOfficialConfig>,
        ledger: Arc<AdapterIngress>,
        group_names: GroupNameCache,
    ) -> QqGatewaySession {
        let api = QqOfficialApi::new(Arc::clone(&config), PlatformHttp::new().expect("http"));
        QqGatewaySession::new(
            config,
            api,
            HealthState::disabled("qq-official", "qq:app-1", "test"),
            ReplyContextCache::new(16, Duration::from_secs(3600)),
            PathBuf::from("/nonexistent/qq-official-gateway-app-1.json"),
            ledger,
        )
        .with_group_names(group_names)
    }

    /// A replayed stored envelope keeps the label its own ingress recorded,
    /// and must not renew the name cache's freshness with it.
    #[tokio::test]
    async fn replayed_group_envelope_keeps_its_stored_label_and_leaves_the_cache_cold() {
        let config = Arc::new(test_config());
        let ledger = test_ledger();
        let group_names = GroupNameCache::new();
        let session = session(Arc::clone(&config), Arc::clone(&ledger), group_names.clone());

        // Stored before a restart with a resolved label; the platform replays
        // it now while the in-memory cache is cold again.
        let frame = group_frame("replay-msg-1", 42);
        let mut stored = classify(&config, &frame).expect("classify");
        stored.reply_target.as_mut().expect("reply target").label = labeled_group_name("户外徒步群");
        ledger.record(QQ_OFFICIAL_SOURCE, &stored, &frame).expect("record");

        session.handle_dispatch(&frame, None).await.expect("dispatch");
        assert_eq!(group_names.get(GROUP).as_deref(), None);

        // The replayed envelope is recorded with its own resolved label.
        let events = ledger.unacked(0, 16).expect("unacked");
        let recorded = events.iter()
            .find(|event| event.envelope.message_id == "replay-msg-1")
            .expect("replayed message was recorded");
        assert_eq!(
            recorded.envelope.reply_target.as_ref().expect("reply target").label,
            labeled_group_name("户外徒步群"),
        );
    }

    /// With the name API unreachable, a new group message falls back to the
    /// conversation's latest persisted label instead of the bare placeholder,
    /// and the cache stays cold so a later rename can still be discovered.
    #[tokio::test]
    async fn new_group_message_falls_back_to_the_persisted_label_when_the_api_is_down() {
        let config = Arc::new(test_config());
        let ledger = test_ledger();
        let group_names = GroupNameCache::new();
        let session = session(Arc::clone(&config), Arc::clone(&ledger), group_names.clone());

        // An earlier message of the same group was stored with a resolved name.
        let older = group_frame("older-msg-1", 41);
        let mut stored = classify(&config, &older).expect("classify");
        stored.reply_target.as_mut().expect("reply target").label = labeled_group_name("户外徒步群");
        ledger.record(QQ_OFFICIAL_SOURCE, &stored, &older).expect("record");

        // The API endpoint is closed, so `resolve` finds no name.
        let frame = group_frame("new-msg-2", 43);
        session.handle_dispatch(&frame, None).await.expect("dispatch");
        assert_eq!(group_names.get(GROUP).as_deref(), None);

        // The recorded event keeps the resolved label, not the bare id.
        let events = ledger.unacked(0, 16).expect("unacked");
        let recorded = events.iter()
            .find(|event| event.envelope.message_id == "new-msg-2")
            .expect("new message was recorded");
        assert_eq!(
            recorded.envelope.reply_target.as_ref().expect("reply target").label,
            labeled_group_name("户外徒步群"),
        );
    }

    /// A bare placeholder recorded after a resolved name (a cold cache after a
    /// restart) must not hide the resolved name from the fallback: the newest
    /// *resolvable* label wins, not merely the newest non-null one.
    #[tokio::test]
    async fn persisted_label_fallback_skips_placeholders_recorded_after_a_name() {
        let config = Arc::new(test_config());
        let ledger = test_ledger();
        let group_names = GroupNameCache::new();
        let session = session(Arc::clone(&config), Arc::clone(&ledger), group_names.clone());

        // An older message resolved to a name.
        let resolved = group_frame("resolved-msg-1", 41);
        let mut stored = classify(&config, &resolved).expect("classify");
        stored.reply_target.as_mut().expect("reply target").label = labeled_group_name("户外徒步群");
        ledger.record(QQ_OFFICIAL_SOURCE, &stored, &resolved).expect("record");

        // A newer message was recorded with the bare `群 <id>` placeholder
        // while the cache was cold.
        let placeholder = group_frame("placeholder-msg-2", 42);
        let classified = classify(&config, &placeholder).expect("classify");
        ledger.record(QQ_OFFICIAL_SOURCE, &classified, &placeholder).expect("record");

        // A third message with the API down falls back to the resolved name.
        let frame = group_frame("new-msg-3", 43);
        session.handle_dispatch(&frame, None).await.expect("dispatch");

        let events = ledger.unacked(0, 16).expect("unacked");
        let recorded = events.iter()
            .find(|event| event.envelope.message_id == "new-msg-3")
            .expect("new message was recorded");
        assert_eq!(
            recorded.envelope.reply_target.as_ref().expect("reply target").label,
            labeled_group_name("户外徒步群"),
        );
    }
}
