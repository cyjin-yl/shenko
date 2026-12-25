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
use std::path::{Path, PathBuf};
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

/// Mouse button for real pointer actions.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub fn cdp_name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }

    pub fn cdp_mask(self) -> u32 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 4,
        }
    }

    pub fn bidi_code(self) -> u32 {
        match self {
            Self::Left => 0,
            Self::Middle => 1,
            Self::Right => 2,
        }
    }
}

/// Keyboard modifier for real key combinations.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub enum KeyModifier {
    Control,
    Shift,
    Alt,
    Meta,
}

impl KeyModifier {
    pub fn cdp_bit(self) -> u32 {
        match self {
            Self::Alt => 1,
            Self::Control => 2,
            Self::Meta => 4,
            Self::Shift => 8,
        }
    }

    pub fn key_name(self) -> &'static str {
        match self {
            Self::Control => "Control",
            Self::Shift => "Shift",
            Self::Alt => "Alt",
            Self::Meta => "Meta",
        }
    }

    pub fn parse_prefix(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "control" | "ctrl" => Some(Self::Control),
            "shift" => Some(Self::Shift),
            "alt" | "option" => Some(Self::Alt),
            "meta" | "cmd" | "command" | "super" => Some(Self::Meta),
            _ => None,
        }
    }
}

/// Split a key specification such as `"Control+Shift+a"` plus any explicit
/// `modifiers` list into `(base_key, deduped_modifiers)`.
pub fn parse_key_combo(raw_key: &str, explicit: &[KeyModifier]) -> (String, Vec<KeyModifier>) {
    let mut mods: Vec<KeyModifier> = Vec::new();
    for m in explicit {
        if !mods.contains(m) {
            mods.push(*m);
        }
    }
    if raw_key.contains('+') && raw_key.len() > 1 {
        let parts: Vec<&str> = raw_key.split('+').collect();
        if parts.len() >= 2 && parts[..parts.len() - 1].iter().all(|part| KeyModifier::parse_prefix(part).is_some()) {
            for part in &parts[..parts.len() - 1] {
                if let Some(m) = KeyModifier::parse_prefix(part)
                    && !mods.contains(&m)
                {
                    mods.push(m);
                }
            }
            let base = parts[parts.len() - 1];
            return (if base.is_empty() { "+".into() } else { base.to_string() }, mods);
        }
    }
    (raw_key.to_string(), mods)
}

/// Protocol-level download lifecycle event emitted by CDP or WebDriver BiDi.
#[derive(Debug, Clone)]
pub struct DownloadEvent {
    pub download_id: String,
    pub url: Option<String>,
    pub suggested_filename: Option<String>,
    pub file_path: Option<PathBuf>,
    pub bytes: Option<u64>,
    /// "in_progress" | "completed" | "canceled" | "failed"
    pub status: String,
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
    /// Press one named key (optionally with modifier keys) through the
    /// engine's real input channel.
    async fn press_key(&self, tab: &TabHandle, key: &str, modifiers: &[KeyModifier]) -> Result<()>;
    /// Click at viewport coordinates through the engine's real pointer channel.
    async fn click_at(
        &self,
        tab: &TabHandle,
        x: f64,
        y: f64,
        button: MouseButton,
        count: u32,
    ) -> Result<()>;
    /// Move the pointer to viewport coordinates without clicking.
    async fn hover(&self, tab: &TabHandle, x: f64, y: f64) -> Result<()>;
    /// Drag the primary mouse button from `(from_x, from_y)` to `(to_x, to_y)`.
    async fn drag(&self, tab: &TabHandle, from_x: f64, from_y: f64, to_x: f64, to_y: f64) -> Result<()>;
    /// Scroll the viewport at `(x, y)` by a real wheel/gesture amount `(delta_x, delta_y)`.
    async fn scroll(&self, tab: &TabHandle, delta_x: f64, delta_y: f64, x: f64, y: f64) -> Result<()>;
    /// Configure the engine's download behavior to save into `dir`.
    async fn configure_downloads(&self, _dir: &Path) -> Result<()> {
        Ok(())
    }
    /// Download lifecycle events reported by the engine since the last call.
    fn take_download_events(&self) -> Vec<DownloadEvent> {
        vec![]
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::protocol_bidi::BidiClient;
    use crate::browser::protocol_cdp::CdpClient;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn cdp_and_bidi_protocol_input_and_downloads_over_loopback_ws() {
        assert_eq!(
            parse_key_combo("Control+Shift+a", &[]),
            ("a".into(), vec![KeyModifier::Control, KeyModifier::Shift])
        );

        // --- CDP loopback mock server ---
        let cdp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cdp_addr = cdp_listener.local_addr().unwrap();
        let cdp_seen = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let cdp_seen_srv = Arc::clone(&cdp_seen);
        let cdp_task = tokio::spawn(async move {
            let (stream, _) = cdp_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap_or_default().to_string();
                cdp_seen_srv.lock().unwrap().push(req.clone());
                let result = match method.as_str() {
                    "Browser.getVersion" => json!({"product": "Chromium/test"}),
                    "Target.setAutoAttach" => {
                        let ev = json!({
                            "method": "Target.attachedToTarget",
                            "params": {"sessionId": "sess-1", "targetInfo": {"targetId": "tab-1", "type": "page"}}
                        });
                        ws.send(Message::text(ev.to_string())).await.unwrap();
                        json!({})
                    }
                    "Browser.setDownloadBehavior" => {
                        let ev1 = json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {"guid": "g1", "url": "https://x/a.bin", "suggestedFilename": "a.bin"}
                        });
                        let ev2 = json!({
                            "method": "Browser.downloadProgress",
                            "params": {"guid": "g1", "receivedBytes": 42, "totalBytes": 42, "state": "completed"}
                        });
                        ws.send(Message::text(ev1.to_string())).await.unwrap();
                        ws.send(Message::text(ev2.to_string())).await.unwrap();
                        json!({})
                    }
                    _ => json!({}),
                };
                ws.send(Message::text(json!({"id": id, "result": result}).to_string())).await.unwrap();
            }
        });

        let cdp = CdpClient::connect(format!("ws://{cdp_addr}/devtools/browser/test")).await.unwrap();
        let tab = TabHandle { id: "tab-1".into() };
        cdp.configure_downloads(Path::new("/tmp/dl")).await.unwrap();
        cdp.click_at(&tab, 42.0, 84.0, MouseButton::Right, 2).await.unwrap();
        cdp.hover(&tab, 12.0, 34.0).await.unwrap();
        cdp.drag(&tab, 1.0, 2.0, 10.0, 20.0).await.unwrap();
        cdp.scroll(&tab, 10.0, 250.0, 100.0, 150.0).await.unwrap();
        cdp.press_key(&tab, "Control+a", &[]).await.unwrap();
        let cdp_dl = cdp.take_download_events();
        assert_eq!(cdp_dl.len(), 2);
        assert_eq!(cdp_dl[1].status, "completed");
        let cdp_msgs = cdp_seen.lock().unwrap().clone();
        assert!(cdp_msgs.iter().any(|m| m["method"] == "Browser.setDownloadBehavior" && m["params"]["eventsEnabled"] == true));
        assert!(cdp_msgs.iter().any(|m| m["method"] == "Input.dispatchMouseEvent" && m["params"]["type"] == "mousePressed" && m["params"]["button"] == "right" && m["params"]["clickCount"] == 2));
        assert!(cdp_msgs.iter().any(|m| m["method"] == "Input.dispatchMouseEvent" && m["params"]["type"] == "mouseWheel" && m["params"]["deltaX"] == 10.0 && m["params"]["deltaY"] == 250.0));
        assert!(cdp_msgs.iter().any(|m| m["method"] == "Input.dispatchKeyEvent" && m["params"]["key"] == "a" && m["params"]["modifiers"] == 2 && m["params"]["text"] == ""));
        cdp.shutdown().await;
        cdp_task.abort();

        // --- BiDi loopback mock server ---
        let bidi_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bidi_addr = bidi_listener.local_addr().unwrap();
        let bidi_seen = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let bidi_seen_srv = Arc::clone(&bidi_seen);
        let bidi_task = tokio::spawn(async move {
            let (stream, _) = bidi_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap_or_default().to_string();
                bidi_seen_srv.lock().unwrap().push(req.clone());
                let result = match method.as_str() {
                    "session.new" => json!({"sessionId": "bidi-1"}),
                    "browser.setDownloadBehavior" => {
                        let ev1 = json!({
                            "method": "browsingContext.downloadWillBegin",
                            "params": {"navigation": "nav-1", "url": "https://x/b.pdf", "suggestedFilename": "b.pdf"}
                        });
                        let ev2 = json!({
                            "method": "browsingContext.downloadEnd",
                            "params": {"navigation": "nav-1", "status": "complete", "filepath": "/tmp/dl/b.pdf", "url": "https://x/b.pdf"}
                        });
                        ws.send(Message::text(ev1.to_string())).await.unwrap();
                        ws.send(Message::text(ev2.to_string())).await.unwrap();
                        json!({})
                    }
                    _ => json!({}),
                };
                ws.send(Message::text(json!({"id": id, "result": result}).to_string())).await.unwrap();
            }
        });

        let bidi = BidiClient::connect(format!("ws://{bidi_addr}/session"), "firefox-test".into()).await.unwrap();
        bidi.configure_downloads(Path::new("/tmp/dl")).await.unwrap();
        bidi.click_at(&tab, 50.0, 60.0, MouseButton::Middle, 1).await.unwrap();
        bidi.hover(&tab, 70.0, 80.0).await.unwrap();
        bidi.drag(&tab, 5.0, 6.0, 25.0, 36.0).await.unwrap();
        bidi.scroll(&tab, -20.0, 120.0, 50.0, 60.0).await.unwrap();
        bidi.press_key(&tab, "Enter", &[KeyModifier::Shift]).await.unwrap();
        let bidi_dl = bidi.take_download_events();
        assert_eq!(bidi_dl.len(), 2);
        assert_eq!(bidi_dl[1].status, "completed");
        let bidi_msgs = bidi_seen.lock().unwrap().clone();
        assert!(bidi_msgs.iter().any(|m| m["method"] == "browser.setDownloadBehavior"));
        assert!(bidi_msgs.iter().any(|m| m["method"] == "input.performActions" && m["params"]["actions"][0]["type"] == "pointer"));
        assert!(bidi_msgs.iter().any(|m| m["method"] == "input.performActions" && m["params"]["actions"][0]["type"] == "wheel" && m["params"]["actions"][0]["actions"][0]["deltaX"] == -20));
        assert!(bidi_msgs.iter().any(|m| m["method"] == "input.performActions" && m["params"]["actions"][0]["type"] == "key" && m["params"]["actions"][0]["actions"].as_array().unwrap().len() == 4));
        bidi.shutdown().await;
        bidi_task.abort();
    }
}
