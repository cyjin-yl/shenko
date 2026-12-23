//! Chrome DevTools Protocol client (Chromium family).
//!
//! The browser-level WebSocket is used; each tab is attached as a flattened
//! session so page commands never leak into another tab. Every reply is the
//! engine's own reply: an engine refusal is reported as a refusal.
use super::protocol::{
    AxNode, BrowserProtocol, Cookie, FaultStage, NAVIGATE_TIMEOUT, NavOutcome, TabHandle,
    TabInfo, WsClient, fault, fault_stage, script_value,
};
use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

/// Longest wait for a command that only steers the engine.
const STEER_TIMEOUT: Duration = Duration::from_secs(5);

/// A real CDP client bound to one browser process.
pub struct CdpClient {
    ws: Arc<WsClient>,
    endpoint: String,
    product: String,
    pages: Arc<Pages>,
}

/// The engine's own events: tabs that open, and JavaScript dialogs.
///
/// A dialog stops its page, and with it every command sent to the page or to
/// a page that shares its opener, until it is answered. One that blocks a
/// command of this client is answered here: alert and beforeunload are
/// accepted, confirm and prompt are dismissed. One that opens while no command
/// runs stays open for a human until the next command needs the page.
#[derive(Default)]
struct Pages(StdMutex<PageStates>);

#[derive(Default)]
struct PageStates {
    /// target id -> flattened session id
    attached: HashMap<String, String>,
    /// session id -> the first tab of its line of openers
    family: HashMap<String, String>,
    /// family -> commands that run now
    in_flight: HashMap<String, usize>,
    /// session id -> its open dialog
    open: HashMap<String, Value>,
    answered: Vec<String>,
}

impl PageStates {
    fn family_of(&self, session: &str) -> String {
        self.family.get(session).cloned().unwrap_or_else(|| session.into())
    }

    fn joined(&mut self, target: &Value, session: &str) {
        let text = |key: &str| target.get(key).and_then(Value::as_str);
        let Some(id) = text("targetId") else { return };
        let family = text("openerId")
            .and_then(|opener| self.attached.get(opener))
            .map_or_else(|| id.to_string(), |opener| self.family_of(opener));
        self.family.insert(session.into(), family);
        self.attached.insert(id.into(), session.into());
    }

    fn left(&mut self, session: &str) {
        self.attached.retain(|_, attached| attached != session);
        self.family.remove(session);
        self.open.remove(session);
    }
}

impl Pages {
    fn state(&self) -> MutexGuard<'_, PageStates> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn answer(&self, ws: &WsClient, session: &str, dialog: &Value) {
        let kind = dialog.get("type").and_then(Value::as_str).unwrap_or("unknown");
        let accept = matches!(kind, "alert" | "beforeunload");
        let answered = ws
            .request_within("Page.handleJavaScriptDialog", json!({"accept": accept}), Some(session), STEER_TIMEOUT)
            .await;
        if answered.is_ok() {
            let message: String =
                dialog.get("message").and_then(Value::as_str).unwrap_or_default().chars().take(300).collect();
            self.state().answered.push(format!(
                "the page opened a dialog ({kind}) {message:?}, which was {} automatically",
                if accept { "accepted" } else { "dismissed" }
            ));
        }
    }

    async fn watch(self: Arc<Self>, ws: Arc<WsClient>, mut events: tokio::sync::mpsc::UnboundedReceiver<Value>) {
        while let Some(event) = events.recv().await {
            let params = event.get("params").cloned().unwrap_or(Value::Null);
            let of_target = params.get("sessionId").and_then(Value::as_str);
            let session = event.get("sessionId").and_then(Value::as_str);
            match (event.get("method").and_then(Value::as_str), of_target, session) {
                // A new target waits until it is released here, so its page
                // domain reports a dialog that opens while it loads.
                (Some("Target.attachedToTarget"), Some(target_session), _) => {
                    let target = params.get("targetInfo").cloned().unwrap_or(Value::Null);
                    let (ws, target_session) = (Arc::clone(&ws), target_session.to_string());
                    let is_page = target.get("type").and_then(Value::as_str) == Some("page");
                    if is_page {
                        self.state().joined(&target, &target_session);
                    }
                    tokio::spawn(async move {
                        for method in is_page.then_some("Page.enable").into_iter().chain(["Runtime.runIfWaitingForDebugger"]) {
                            let _ = ws.request_within(method, json!({}), Some(&target_session), STEER_TIMEOUT).await;
                        }
                    });
                }
                (Some("Target.detachedFromTarget"), Some(target_session), _) => {
                    self.state().left(target_session);
                    ws.session_ended(target_session).await;
                }
                (Some("Page.javascriptDialogOpening"), _, Some(session)) => {
                    let blocks = {
                        let mut state = self.state();
                        let family = state.family_of(session);
                        let blocks = state.in_flight.get(&family).is_some_and(|count| *count > 0);
                        if !blocks {
                            state.open.insert(session.into(), params.clone());
                        }
                        blocks
                    };
                    if blocks {
                        self.answer(&ws, session, &params).await;
                    }
                }
                (Some("Page.javascriptDialogClosed"), _, Some(session)) => {
                    self.state().open.remove(session);
                }
                _ => {}
            }
        }
    }
}

/// Counts one page command while it runs, also when its future is dropped.
struct InFlight<'a>(&'a Pages, String);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        if let Some(count) = state.in_flight.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                state.in_flight.remove(&self.1);
            }
        }
    }
}

impl CdpClient {
    /// Connect to the browser-level endpoint and read the product it names.
    pub async fn connect(endpoint: String) -> Result<Self> {
        let (events_tx, events) = tokio::sync::mpsc::unbounded_channel();
        let ws = Arc::new(WsClient::connect(&endpoint, Some(events_tx)).await?);
        let version = ws.request_within("Browser.getVersion", json!({}), None, STEER_TIMEOUT).await?;
        let product = version.get("product").and_then(Value::as_str).unwrap_or("chromium").to_string();
        let pages = Arc::new(Pages::default());
        tokio::spawn(Arc::clone(&pages).watch(Arc::clone(&ws), events));
        ws.request_within(
            "Target.setAutoAttach",
            json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}),
            None,
            STEER_TIMEOUT,
        )
        .await?;
        Ok(Self { ws, endpoint, product, pages })
    }

    /// The session of a tab. The engine attaches every tab by itself; a tab
    /// it has just named may take a moment.
    async fn attach(&self, target_id: &str) -> Result<String> {
        let deadline = tokio::time::Instant::now() + STEER_TIMEOUT;
        loop {
            if let Some(session) = self.pages.state().attached.get(target_id) {
                return Ok(session.clone());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(anyhow!("the browser has no tab {target_id}"));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Input and pictures need the tab in the foreground: the engine never
    /// answers a wheel event sent to a background tab.
    async fn to_front(&self, tab: &TabHandle) -> Result<()> {
        self.call_within(tab, "Page.bringToFront", json!({}), Some(STEER_TIMEOUT)).await.map_err(|error| {
            fault(FaultStage::NotSent, format!("the tab could not be brought to the front, so nothing was sent to it: {error:#}"))
        })?;
        Ok(())
    }

    async fn call(&self, tab: &TabHandle, method: &str, params: Value) -> Result<Value> {
        self.call_within(tab, method, params, None).await
    }

    async fn call_within(
        &self,
        tab: &TabHandle,
        method: &str,
        params: Value,
        limit: Option<Duration>,
    ) -> Result<Value> {
        let session = self.attach(&tab.id).await.map_err(|error| {
            fault(FaultStage::NotSent, format!("{method} was not sent, the tab cannot be reached: {error:#}"))
        })?;
        let (family, open) = {
            let mut state = self.pages.state();
            let family = state.family_of(&session);
            *state.in_flight.entry(family.clone()).or_default() += 1;
            let blocking: Vec<String> =
                state.open.keys().filter(|open| state.family_of(open) == family).cloned().collect();
            let open: Vec<(String, Value)> =
                blocking.into_iter().filter_map(|session| state.open.remove_entry(&session)).collect();
            (family, open)
        };
        let _in_flight = InFlight(&self.pages, family);
        for (session, dialog) in open {
            self.pages.answer(&self.ws, &session, &dialog).await;
        }
        match limit {
            Some(limit) => self.ws.request_within(method, params, Some(&session), limit).await,
            None => self.ws.request(method, params, Some(&session)).await,
        }
    }
}

#[async_trait::async_trait]
impl BrowserProtocol for CdpClient {
    fn kind(&self) -> &'static str {
        "cdp"
    }

    fn endpoint(&self) -> String {
        self.endpoint.clone()
    }

    fn product(&self) -> String {
        self.product.clone()
    }

    async fn create_tab(&self) -> Result<TabHandle> {
        let result = self
            .ws
            .request("Target.createTarget", json!({"url": "about:blank"}), None)
            .await?;
        let id = result
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("CDP createTarget returned no targetId"))?
            .to_string();
        self.attach(&id).await?;
        Ok(TabHandle { id })
    }

    async fn list_tabs(&self) -> Result<Vec<TabInfo>> {
        let result = self.ws.request("Target.getTargets", json!({}), None).await?;
        let mut tabs = Vec::new();
        for info in result
            .get("targetInfos")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            if info.get("type").and_then(Value::as_str) != Some("page") {
                continue;
            }
            tabs.push(TabInfo {
                tab_id: info
                    .get("targetId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                url: info
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                title: info
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                group: String::new(),
            });
        }
        Ok(tabs)
    }

    async fn close_tab(&self, tab: &TabHandle) -> Result<()> {
        self.ws
            .request("Target.closeTarget", json!({"targetId": tab.id}), None)
            .await?;
        Ok(())
    }

    async fn navigate(&self, tab: &TabHandle, url: &str) -> Result<NavOutcome> {
        let sent = self
            .call_within(tab, "Page.navigate", json!({"url": url}), Some(NAVIGATE_TIMEOUT))
            .await;
        let result = match sent {
            Ok(result) => result,
            Err(error) => {
                // A server that does not answer keeps the command waiting. An
                // engine that still answers can end that wait.
                if fault_stage(&error) == Some(FaultStage::Lost)
                    && self.call_within(tab, "Page.stopLoading", json!({}), Some(STEER_TIMEOUT)).await.is_ok()
                {
                    return Ok(NavOutcome {
                        url: url.to_string(),
                        loader: None,
                        error_text: Some(format!(
                            "the server did not answer within {}s and loading was stopped; the request may have reached it",
                            NAVIGATE_TIMEOUT.as_secs()
                        )),
                        stopped: true,
                        ready_state: None,
                    });
                }
                return Err(error.context("CDP Page.navigate failed"));
            }
        };
        let text = |key: &str| {
            result.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string)
        };
        Ok(NavOutcome {
            url: url.to_string(),
            loader: text("loaderId"),
            error_text: text("errorText"),
            stopped: false,
            ready_state: None,
        })
    }

    async fn document_loader(&self, tab: &TabHandle) -> Option<String> {
        let tree = self.call(tab, "Page.getFrameTree", json!({})).await.ok()?;
        tree.pointer("/frameTree/frame/loaderId").and_then(Value::as_str).map(str::to_string)
    }

    async fn evaluate_json(&self, tab: &TabHandle, script: &str) -> Result<Value> {
        let result = self
            .call(
                tab,
                "Runtime.evaluate",
                json!({
                    "expression": script,
                    "returnByValue": true,
                    "awaitPromise": true,
                    "userGesture": true,
                }),
            )
            .await
            .context("CDP Runtime.evaluate failed")?;
        if let Some(details) = result.get("exceptionDetails") {
            let text = details
                .get("exception")
                .and_then(|exception| exception.get("description"))
                .and_then(Value::as_str)
                .or_else(|| details.get("text").and_then(Value::as_str))
                .unwrap_or("page script raised an exception");
            return Err(fault(FaultStage::Raised, text));
        }
        Ok(script_value(result.pointer("/result/value").cloned().unwrap_or(Value::Null)))
    }

    async fn screenshot(&self, tab: &TabHandle) -> Result<Vec<u8>> {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD as B64;
        self.to_front(tab).await?;
        let result = self
            .call(tab, "Page.captureScreenshot", json!({"format": "png"}))
            .await
            .context("CDP Page.captureScreenshot failed")?;
        let data = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("CDP screenshot carried no image data"))?;
        B64.decode(data).context("CDP screenshot was not base64")
    }

    async fn ax_nodes(&self, tab: &TabHandle) -> Result<Option<Vec<AxNode>>> {
        let _ = self.call(tab, "Accessibility.enable", json!({})).await;
        let Ok(result) = self.call(tab, "Accessibility.getFullAXTree", json!({})).await else {
            return Ok(None);
        };
        let mut nodes = Vec::new();
        for node in result
            .get("nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            if nodes.len() >= super::protocol::MAX_AX_NODES {
                break;
            }
            let role = node
                .get("role")
                .and_then(|role| role.get("value"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if role.is_empty() {
                continue;
            }
            nodes.push(AxNode {
                role,
                name: node
                    .get("name")
                    .and_then(|name| name.get("value"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                value: node
                    .get("value")
                    .and_then(|value| value.get("value"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
        Ok(Some(nodes))
    }

    async fn cookies(&self) -> Result<Vec<Cookie>> {
        let result = self.ws.request("Storage.getCookies", json!({}), None).await?;
        let mut cookies = Vec::new();
        for cookie in result
            .get("cookies")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            cookies.push(Cookie {
                name: cookie
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                value: cookie
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                domain: cookie
                    .get("domain")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                path: cookie
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("/")
                    .to_string(),
                expires: cookie.get("expires").and_then(Value::as_f64).unwrap_or(-1.0),
                http_only: cookie
                    .get("httpOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                secure: cookie
                    .get("secure")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                same_site: cookie
                    .get("sameSite")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
        Ok(cookies)
    }

    async fn set_cookies(&self, cookies: &[Cookie]) -> Result<()> {
        let payload: Vec<Value> = cookies
            .iter()
            .map(|cookie| {
                let mut value = json!({
                    "name": cookie.name,
                    "value": cookie.value,
                    "domain": cookie.domain,
                    "path": cookie.path,
                });
                if cookie.expires >= 0.0 {
                    value["expires"] = json!(cookie.expires);
                }
                if cookie.http_only {
                    value["httpOnly"] = json!(true);
                }
                if cookie.secure {
                    value["secure"] = json!(true);
                }
                if let Some(same_site) = &cookie.same_site {
                    value["sameSite"] = json!(same_site);
                }
                value
            })
            .collect();
        self.ws
            .request("Storage.setCookies", json!({"cookies": payload}), None)
            .await?;
        Ok(())
    }

    async fn insert_text(&self, tab: &TabHandle, text: &str) -> Result<()> {
        self.to_front(tab).await?;
        self.call(tab, "Input.insertText", json!({"text": text}))
            .await
            .context("CDP Input.insertText failed")?;
        Ok(())
    }

    async fn press_key(&self, tab: &TabHandle, key: &str) -> Result<()> {
        self.to_front(tab).await?;
        let (code, key_code, text) = key_descriptor(key);
        self.call(
            tab,
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyDown",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": key_code,
                "nativeVirtualKeyCode": key_code,
                "text": text,
            }),
        )
        .await
        .context("CDP keyDown failed")?;
        self.call(
            tab,
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": key_code,
                "nativeVirtualKeyCode": key_code,
            }),
        )
        .await
        .map_err(|error| match fault_stage(&error) {
            Some(FaultStage::Lost) => error,
            // The key went down, so the page may have acted on it.
            _ => fault(FaultStage::Answered, format!("the key went down but was not released: {error:#}")),
        })
        .map(|_| ())
    }

    async fn scroll(&self, tab: &TabHandle, delta_y: f64) -> Result<()> {
        self.to_front(tab).await?;
        self.call(
            tab,
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseWheel",
                "x": 0,
                "y": 0,
                "deltaX": 0,
                "deltaY": delta_y,
            }),
        )
        .await
        .context("CDP mouseWheel failed")?;
        Ok(())
    }

    fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut self.pages.state().answered)
    }

    async fn close_browser(&self) {
        let _ = self.ws.request_within("Browser.close", json!({}), None, STEER_TIMEOUT).await;
    }

    async fn shutdown(&self) {
        self.ws.close().await;
    }
}

/// Map a named key to the CDP key fields. Unknown names fall back to a plain
/// character key so a caller is never silently ignored.
fn key_descriptor(key: &str) -> (&'static str, u32, String) {
    match key {
        "Enter" => ("Enter", 13, "\r".into()),
        "Tab" => ("Tab", 9, String::new()),
        "Escape" => ("Escape", 27, String::new()),
        "Backspace" => ("Backspace", 8, String::new()),
        "Delete" => ("Delete", 46, String::new()),
        "ArrowUp" => ("ArrowUp", 38, String::new()),
        "ArrowDown" => ("ArrowDown", 40, String::new()),
        "ArrowLeft" => ("ArrowLeft", 37, String::new()),
        "ArrowRight" => ("ArrowRight", 39, String::new()),
        "PageUp" => ("PageUp", 33, String::new()),
        "PageDown" => ("PageDown", 34, String::new()),
        "Home" => ("Home", 36, String::new()),
        "End" => ("End", 35, String::new()),
        "Space" => ("Space", 32, " ".into()),
        other => {
            let mut chars = other.chars();
            let first = chars.next().unwrap_or(' ');
            ("KeyUnknown", first as u32, first.to_string())
        }
    }
}
