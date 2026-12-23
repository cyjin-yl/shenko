//! Real browser protocol adapters: Chrome DevTools Protocol (Chromium family)
//! and WebDriver BiDi (Firefox family), both spoken over a real WebSocket
//! connection to a real running browser process.
//!
//! The adapter layer is deliberately thin and honest:
//! it speaks the engine's own protocol and reports what actually came back.
//! There is no "simulated page" and no DOM fixture here — a page that cannot
//! be reached is an error, not an empty success.
//!
//! Two rules are encoded structurally:
//! - A persistent profile directory is real profile state (cookies,
//!   localStorage, cache). It is NOT live page state: tabs, in-memory form
//!   state and open WebSockets are never restored by reopening a profile.
//!   `RestoreCoverage` states this per session instead of implying it.
//! - The protocol client is bound to one browser process. A crashed engine is
//!   a dead session, not a resumable one; recovery re-opens the profile and
//!   reports a NEW run identity.
use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, oneshot};
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// Longest wait for the websocket handshake with a local engine.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Longest wait for one protocol reply: above any bounded browser wait
/// (30 s) and a slow page load, below holding a worker slot indefinitely.
const REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Longest wait for the engine to answer `Page.navigate` (it answers when the
/// server does).
pub(super) const NAVIGATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Longest wait for a command that frees a page, such as answering a dialog.
pub(super) const STEER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Longest wait for a navigated page to finish loading. A page that is still
/// loading after it is usable and reports its own `readyState`.
pub(super) const LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Largest script an action may carry.
pub const MAX_SCRIPT_BYTES: usize = 64 * 1024;
/// Largest typed text an action may carry.
pub const MAX_TYPED_CHARS: usize = 4096;
/// Largest number of structured targets an observation carries.
pub const MAX_TARGETS: usize = 256;
/// Largest number of accessibility nodes an observation carries.
pub const MAX_AX_NODES: usize = 256;

// ---------------------------------------------------------------------------
// How far a failed command got
// ---------------------------------------------------------------------------

/// How far a command got before it failed. Only `Lost` leaves its effect
/// unknown: the command was sent and no answer to it was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultStage {
    /// The connection was already gone; nothing was sent.
    NotSent,
    /// The engine answered that it did not run the command.
    Refused,
    /// The engine accepted the command and answered with an error.
    Answered,
    /// The page script ran and raised an exception.
    Raised,
    /// The command was sent and its answer never arrived.
    Lost,
}

/// A failed protocol command.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ProtocolFault {
    pub stage: FaultStage,
    pub message: String,
}

pub(super) fn fault(stage: FaultStage, message: impl Into<String>) -> anyhow::Error {
    ProtocolFault { stage, message: message.into() }.into()
}

/// The stage of the protocol fault behind an error, when there is one.
pub(super) fn fault_stage(error: &anyhow::Error) -> Option<FaultStage> {
    error.downcast_ref::<ProtocolFault>().map(|fault| fault.stage)
}

// ---------------------------------------------------------------------------
// Shared protocol types
// ---------------------------------------------------------------------------

/// One tab of a live browser session. `id` is the engine's own handle: a
/// CDP target id or a BiDi browsing context id. It is only meaningful
/// inside the session that produced it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabHandle {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabInfo {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub group: String,
}

/// Result of one navigation request. `error_text` is the engine's own
/// refusal (e.g. `net::ERR_NAME_NOT_RESOLVED`); it is never rewritten into a
/// success.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NavOutcome {
    pub url: String,
    pub loader: Option<String>,
    pub error_text: Option<String>,
    /// The server had not answered in time and loading was stopped: the
    /// request may have reached it.
    pub stopped: bool,
    pub ready_state: Option<String>,
}

impl NavOutcome {
    /// Whether the server may have received the request of a page that did
    /// not load. Only errors that precede a connection rule it out.
    pub fn may_have_arrived(&self) -> bool {
        const BEFORE_ANY_REQUEST: [&str; 14] = [
            "ERR_NAME_NOT_RESOLVED", "ERR_NAME_RESOLUTION_FAILED", "ERR_CONNECTION_REFUSED",
            "ERR_CONNECTION_TIMED_OUT", "ERR_ADDRESS_UNREACHABLE", "ERR_ADDRESS_INVALID",
            "ERR_INTERNET_DISCONNECTED", "ERR_INVALID_URL", "ERR_UNKNOWN_URL_SCHEME", "ERR_UNSAFE_PORT",
            "ERR_FILE_NOT_FOUND", "NS_ERROR_UNKNOWN_HOST", "NS_ERROR_CONNECTION_REFUSED", "NS_ERROR_MALFORMED_URI",
        ];
        self.error_text.as_ref().is_some_and(|text| !BEFORE_ANY_REQUEST.iter().any(|name| text.contains(name)))
    }
}

/// What the current document of a tab reports about itself.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PageState {
    pub url: String,
    pub title: String,
    pub ready_state: String,
}

/// A browser cookie in a protocol-neutral shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    /// Unix seconds; negative means a session cookie.
    pub expires: f64,
    pub http_only: bool,
    pub secure: bool,
    pub same_site: Option<String>,
}

/// What a reopened profile actually restores, and what it never restores.
/// storageState is not live page continuity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreCoverage {
    /// Cookies / localStorage / cache written by the real profile directory.
    pub persistent_profile: bool,
    /// Cookies + localStorage can be exported and re-imported as
    /// `storageState` (a weaker, origin-scoped form).
    pub storage_state_exportable: bool,
    /// Live tabs are never restored by reopening a profile.
    pub live_tabs_restored: bool,
    /// In-page memory (forms, JS state, open WebSockets) is never restored.
    pub in_page_state_restored: bool,
    pub note: String,
}

impl Default for RestoreCoverage {
    fn default() -> Self {
        Self {
            persistent_profile: true,
            storage_state_exportable: true,
            live_tabs_restored: false,
            in_page_state_restored: false,
            note: "a reopened profile restores persistent profile state only; live tabs, in-page memory and open sockets are not restored and are never claimed to be".into(),
        }
    }
}

/// A structured page target (link, button, input) as the page itself
/// reports it. No coordinates are invented: a target without a verified
/// bounding box is still returned, marked as such.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageTarget {
    pub role: String,
    pub name: String,
    pub selector: String,
    pub href: Option<String>,
    pub input_type: Option<String>,
    pub value_len: Option<usize>,
    pub visible: bool,
    pub rect: Option<[f64; 4]>,
}

/// One accessibility node in the browser's own AX tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AxNode {
    pub role: String,
    pub name: String,
    pub value: Option<String>,
}

/// The page viewport as the page itself reports it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    pub device_scale_factor: f64,
}

/// The protocol-neutral browser surface used by the provider.
#[async_trait::async_trait]
pub trait BrowserProtocol: Send + Sync {
    /// "cdp" or "bidi".
    fn kind(&self) -> &'static str;
    /// The real WebSocket endpoint this client is bound to.
    fn endpoint(&self) -> String;
    /// The browser's own reported product/version string.
    fn product(&self) -> String;
    /// Open an empty tab.
    async fn create_tab(&self) -> Result<TabHandle>;
    async fn list_tabs(&self) -> Result<Vec<TabInfo>>;
    async fn close_tab(&self, tab: &TabHandle) -> Result<()>;
    async fn navigate(&self, tab: &TabHandle, url: &str) -> Result<NavOutcome>;
    /// The loader of the tab's current document, when the engine names one.
    async fn document_loader(&self, _tab: &TabHandle) -> Option<String> {
        None
    }
    /// Wait until the document of `loader` (any document when `None`) has
    /// loaded, at most `limit`. Returns the last state the page reported.
    async fn wait_loaded(
        &self,
        tab: &TabHandle,
        loader: Option<&str>,
        limit: std::time::Duration,
    ) -> Option<PageState> {
        const POLL: std::time::Duration = std::time::Duration::from_millis(100);
        let mut last = None;
        let _ = tokio::time::timeout(limit, async {
            // The previous document answers until the new one is committed.
            while let (Some(wanted), Some(current)) = (loader, self.document_loader(tab).await) {
                if current == wanted {
                    break;
                }
                tokio::time::sleep(POLL).await;
            }
            loop {
                match self.evaluate_json(tab, super::scripts::PAGE_STATE_SCRIPT).await {
                    Ok(value) => {
                        let state: PageState = serde_json::from_value(value).unwrap_or_default();
                        let loaded = state.ready_state == "complete";
                        last = Some(state);
                        if loaded {
                            return;
                        }
                    }
                    // A document being replaced refuses scripts for a moment.
                    Err(error) if fault_stage(&error) == Some(FaultStage::Answered) => {}
                    Err(_) => return,
                }
                tokio::time::sleep(POLL).await;
            }
        })
        .await;
        last
    }
    /// Evaluate a script. A string result that is JSON is parsed; any other
    /// string is returned as it is.
    async fn evaluate_json(&self, tab: &TabHandle, script: &str) -> Result<Value>;
    async fn screenshot(&self, tab: &TabHandle) -> Result<Vec<u8>>;
    /// The browser's own accessibility tree, when the engine exposes one.
    async fn ax_nodes(&self, tab: &TabHandle) -> Result<Option<Vec<AxNode>>>;
    async fn cookies(&self) -> Result<Vec<Cookie>>;
    async fn set_cookies(&self, cookies: &[Cookie]) -> Result<()>;
    /// Insert text at the focused element through the engine's real input
    /// channel (not a scripted value assignment).
    async fn insert_text(&self, tab: &TabHandle, text: &str) -> Result<()>;
    /// Press one named key through the engine's real input channel.
    async fn press_key(&self, tab: &TabHandle, key: &str) -> Result<()>;
    /// Scroll the viewport by a real wheel/gesture amount.
    async fn scroll(&self, tab: &TabHandle, delta_y: f64) -> Result<()>;
    /// Page events the adapter answered by itself since the last call, in
    /// plain words.
    fn take_notices(&self) -> Vec<String> {
        vec![]
    }
    /// Ask the engine to exit by itself, so it writes its profile.
    async fn close_browser(&self);
    async fn shutdown(&self);
}

/// A string result of a page script: parsed when it is JSON.
pub(super) fn script_value(value: Value) -> Value {
    match value {
        Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
        other => other,
    }
}

// ---------------------------------------------------------------------------
// WebSocket JSON transport
// ---------------------------------------------------------------------------

/// A request waiting for its reply, and the page session it was sent to.
struct Waiter {
    session: Option<String>,
    reply: oneshot::Sender<Result<Value>>,
}

/// Requests waiting for their reply; `None` once the connection has ended.
type Pending = Arc<Mutex<Option<HashMap<u64, Waiter>>>>;

/// A multiplexed JSON-over-WebSocket client. Requests are correlated by the
/// protocol's own numeric id; unsolicited events go to `events`, and a closed
/// connection fails every outstanding request instead of hanging it.
pub struct WsClient {
    sink: Mutex<futures::stream::SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>>,
    pending: Pending,
    next_id: AtomicU64,
}

impl WsClient {
    pub async fn connect(
        url: &str,
        events: Option<tokio::sync::mpsc::UnboundedSender<Value>>,
    ) -> Result<Self> {
        let request = url
            .into_client_request()
            .context("browser protocol endpoint is not a valid websocket URL")?;
        let (stream, _response) = tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(request))
            .await
            .context("the browser protocol endpoint did not answer the websocket handshake")?
            .context("browser protocol websocket handshake failed")?;
        let (sink, mut source) = stream.split();
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let reader_pending = Arc::clone(&pending);
        tokio::spawn(async move {
            while let Some(message) = source.next().await {
                let Ok(message) = message else { break };
                let text = match message {
                    Message::Text(text) => text.to_string(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                // Only replies carry an id. An event is never an answer.
                let Some(id) = value.get("id").and_then(Value::as_u64) else {
                    if let Some(events) = &events {
                        let _ = events.send(value);
                    }
                    continue;
                };
                let waiter = reader_pending.lock().await.as_mut().and_then(|waiters| waiters.remove(&id));
                if let Some(waiter) = waiter {
                    let payload = protocol_result(&value);
                    let _ = waiter.reply.send(payload);
                }
            }
            for waiter in reader_pending.lock().await.take().into_iter().flat_map(HashMap::into_values) {
                let _ = waiter.reply.send(Err(fault(
                    FaultStage::Lost,
                    "the browser connection closed before a reply; the effect of the command is unknown",
                )));
            }
        });
        Ok(Self {
            sink: Mutex::new(sink),
            pending,
            next_id: AtomicU64::new(1),
        })
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Result<Value> {
        self.request_within(method, params, session, REPLY_TIMEOUT).await
    }

    /// One command and its reply. A command can wait forever on a page that
    /// stays loaded (a script awaiting a promise that never settles), holding
    /// one of the shared native worker slots, so every reply is bounded.
    pub async fn request_within(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
        limit: std::time::Duration,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        match self.pending.lock().await.as_mut() {
            Some(waiters) => waiters.insert(id, Waiter { session: session.map(str::to_string), reply: tx }),
            None => {
                return Err(fault(
                    FaultStage::NotSent,
                    format!("the browser connection is closed; {method} was not sent"),
                ));
            }
        };
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        let exchange = async {
            self.sink
                .lock()
                .await
                .send(Message::text(message.to_string()))
                .await
                .map_err(|error| {
                    fault(
                        FaultStage::Lost,
                        format!("sending {method} to the browser failed: {error}; its effect is unknown"),
                    )
                })?;
            rx.await.unwrap_or_else(|_| {
                Err(fault(FaultStage::Lost, format!("the browser connection closed before {method} was answered")))
            })
        };
        let result = tokio::time::timeout(limit, exchange).await.unwrap_or_else(|_| {
            Err(fault(
                FaultStage::Lost,
                format!("{method} got no reply within {}s; its effect is unknown", limit.as_secs()),
            ))
        });
        if let Some(waiters) = self.pending.lock().await.as_mut() {
            waiters.remove(&id);
        }
        result
    }

    /// End every request to a page session that no longer exists: the engine
    /// never answers them.
    pub(super) async fn session_ended(&self, session: &str) {
        let mut pending = self.pending.lock().await;
        let Some(waiters) = pending.as_mut() else { return };
        let ended: Vec<u64> =
            waiters.iter().filter(|(_, waiter)| waiter.session.as_deref() == Some(session)).map(|(id, _)| *id).collect();
        for waiter in ended.iter().filter_map(|id| waiters.remove(id)) {
            let _ = waiter.reply.send(Err(fault(
                FaultStage::Lost,
                "the tab closed before it answered; the effect of the command is unknown",
            )));
        }
    }

    pub async fn close(&self) {
        let _ = self.sink.lock().await.close().await;
    }
}

/// The result of a reply, or the engine's own error. BiDi names its error in
/// `error` and explains it in `message`; CDP nests a code and a message.
fn protocol_result(value: &Value) -> Result<Value> {
    let Some(error) = value.get("error") else {
        return Ok(value.get("result").cloned().unwrap_or(Value::Null));
    };
    let (stage, message, detail) = match error.as_str() {
        Some(name) => (
            if name == "unknown error" { FaultStage::Answered } else { FaultStage::Refused },
            name,
            value.get("message"),
        ),
        None => (
            // Protocol-level refusals and a session that no longer exists
            // precede execution; -32000 says only that the command failed.
            match error.get("code").and_then(Value::as_i64) {
                Some(-32700..=-32600 | -32001) => FaultStage::Refused,
                _ => FaultStage::Answered,
            },
            error.get("message").and_then(Value::as_str).unwrap_or("browser protocol error"),
            error.get("data"),
        ),
    };
    let detail = detail.and_then(Value::as_str).filter(|detail| !detail.is_empty());
    Err(fault(stage, format!("{message}{}", detail.map(|detail| format!(" ({detail})")).unwrap_or_default())))
}
