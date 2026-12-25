//! WebDriver BiDi client (Firefox family).
//!
//! BiDi is a different protocol from CDP: commands are `method` + `params`
//! and replies arrive as `success`/`error` envelopes. BiDi has no
//! accessibility domain in this adapter, so the AX path honestly reports
//! "unavailable" instead of inventing nodes.
use super::protocol::{
    AxNode, BrowserProtocol, Cookie, DownloadEvent, FaultStage, KeyModifier, MouseButton,
    NAVIGATE_TIMEOUT, NavOutcome, STEER_TIMEOUT, TabHandle, TabInfo, WsClient, fault, fault_stage,
    parse_key_combo, script_value,
};
use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// A real WebDriver BiDi client bound to one Firefox-family browser process.
pub struct BidiClient {
    ws: WsClient,
    endpoint: String,
    product: String,
    session_id: String,
    notices: Arc<Mutex<Vec<String>>>,
    downloads: Arc<Mutex<Vec<DownloadEvent>>>,
}

impl BidiClient {
    pub async fn connect(endpoint: String, product: String) -> Result<Self> {
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let ws = WsClient::connect(&endpoint, Some(sender)).await?;
        // The engine answers dialogs by itself, as the CDP adapter does: an
        // open dialog would stop its page and every command sent to it.
        let answers = json!({"alert": "accept", "beforeUnload": "accept", "confirm": "dismiss", "prompt": "dismiss", "default": "dismiss"});
        let result = ws
            .request("session.new", json!({"capabilities": {"alwaysMatch": {"unhandledPromptBehavior": answers}}}), None)
            .await
            .context("BiDi session.new failed")?;
        let session_id = result
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("BiDi session.new returned no sessionId"))?
            .to_string();
        ws.request("session.subscribe", json!({"events": ["browsingContext.userPromptOpened"]}), Some(&session_id))
            .await
            .context("BiDi session.subscribe failed")?;
        // Best-effort subscribe to BiDi download events (newer Firefox/Camoucat);
        // older versions fall back cleanly to managed-directory reconciliation.
        let _ = ws
            .request_within(
                "session.subscribe",
                json!({"events": ["browsingContext.downloadWillBegin", "browsingContext.downloadEnd"]}),
                Some(&session_id),
                STEER_TIMEOUT,
            )
            .await;
        let notices = Arc::new(Mutex::new(Vec::new()));
        let downloads = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&notices);
        let kept_downloads = Arc::clone(&downloads);
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                match event["method"].as_str() {
                    Some("browsingContext.userPromptOpened") => {
                        let dialog = &event["params"];
                        let message: String = dialog["message"].as_str().unwrap_or_default().chars().take(300).collect();
                        kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(format!(
                            "the page opened a {} dialog {message:?}; it was {} automatically",
                            dialog["type"].as_str().unwrap_or("unknown"),
                            if dialog["handler"] == "accept" { "accepted" } else { "dismissed" }
                        ));
                    }
                    Some("browsingContext.downloadWillBegin") => {
                        let params = &event["params"];
                        let id = params["navigation"]
                            .as_str()
                            .or_else(|| params["context"].as_str())
                            .unwrap_or("bidi-download")
                            .to_string();
                        kept_downloads
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(DownloadEvent {
                                download_id: id,
                                url: params["url"].as_str().map(str::to_string),
                                suggested_filename: params["suggestedFilename"]
                                    .as_str()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string),
                                file_path: None,
                                bytes: None,
                                status: "in_progress".into(),
                            });
                    }
                    Some("browsingContext.downloadEnd") => {
                        let params = &event["params"];
                        let id = params["navigation"]
                            .as_str()
                            .or_else(|| params["context"].as_str())
                            .unwrap_or("bidi-download")
                            .to_string();
                        let status = match params["status"].as_str() {
                            Some("complete") => "completed",
                            Some("canceled") => "canceled",
                            _ => "failed",
                        };
                        let file_path = params["filepath"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(PathBuf::from);
                        kept_downloads
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(DownloadEvent {
                                download_id: id,
                                url: params["url"].as_str().map(str::to_string),
                                suggested_filename: None,
                                file_path,
                                bytes: None,
                                status: status.into(),
                            });
                    }
                    _ => {}
                }
            }
        });
        Ok(Self {
            ws,
            endpoint,
            product,
            session_id,
            notices,
            downloads,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Every BiDi command after session.new carries the session id in the
    /// message root, as the protocol requires.
    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.ws.request(method, params, Some(&self.session_id)).await
    }
}

#[async_trait::async_trait]
impl BrowserProtocol for BidiClient {
    fn kind(&self) -> &'static str {
        "bidi"
    }

    fn endpoint(&self) -> String {
        self.endpoint.clone()
    }

    fn product(&self) -> String {
        self.product.clone()
    }

    async fn create_tab(&self) -> Result<TabHandle> {
        let result = self
            .call("browsingContext.create", json!({"type": "tab"}))
            .await
            .context("BiDi browsingContext.create failed")?;
        let context = result
            .get("context")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("BiDi create returned no context id"))?
            .to_string();
        Ok(TabHandle { id: context })
    }

    async fn list_tabs(&self) -> Result<Vec<TabInfo>> {
        let result = self
            .call("browsingContext.getTree", json!({}))
            .await
            .context("BiDi browsingContext.getTree failed")?;
        let mut tabs = Vec::new();
        for context in result
            .get("contexts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let id = context
                .get("context")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if id.is_empty() {
                continue;
            }
            tabs.push(TabInfo {
                tab_id: id,
                url: context
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                // The tree names no titles.
                title: String::new(),
                group: String::new(),
            });
        }
        Ok(tabs)
    }

    async fn close_tab(&self, tab: &TabHandle) -> Result<()> {
        self.call("browsingContext.close", json!({"context": tab.id}))
            .await?;
        Ok(())
    }

    async fn navigate(&self, tab: &TabHandle, url: &str) -> Result<NavOutcome> {
        // The answer comes when the new document is there, before its pictures.
        let sent = self
            .ws
            .request_within(
                "browsingContext.navigate",
                json!({"context": tab.id, "url": url, "wait": "interactive"}),
                Some(&self.session_id),
                NAVIGATE_TIMEOUT,
            )
            .await;
        let mut outcome =
            NavOutcome { url: url.into(), loader: None, error_text: None, ready_state: None };
        match sent {
            Ok(result) => {
                if let Some(url) = result["url"].as_str() {
                    outcome.url = url.into();
                }
            }
            // The engine names a page that cannot be loaded as a failed command.
            Err(error) if fault_stage(&error) == Some(FaultStage::Answered) => {
                outcome.error_text = Some(format!("{error:#}"));
            }
            Err(error) => {
                // A server that does not answer keeps the command waiting. The
                // document that is still shown can end that wait.
                let stop = json!({"expression": "window.stop()", "target": {"context": tab.id}, "awaitPromise": false});
                if fault_stage(&error) != Some(FaultStage::Lost)
                    || self.ws.request_within("script.evaluate", stop, Some(&self.session_id), STEER_TIMEOUT).await.is_err()
                {
                    return Err(error.context("BiDi browsingContext.navigate failed"));
                }
                outcome.error_text = Some(format!(
                    "the page did not appear within {}s and loading was stopped; the request may have reached the server",
                    NAVIGATE_TIMEOUT.as_secs()
                ));
            }
        }
        Ok(outcome)
    }

    async fn evaluate_json(&self, tab: &TabHandle, script: &str) -> Result<Value> {
        let result = self
            .call(
                "script.evaluate",
                json!({
                    "expression": script,
                    "target": {"context": tab.id},
                    "awaitPromise": true,
                    "resultOwnership": "none",
                    "userActivation": true,
                }),
            )
            .await
            .context("BiDi script.evaluate failed")?;
        if let Some(details) = result.get("exceptionDetails") {
            let text = details
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("page script raised an exception");
            return Err(fault(FaultStage::Raised, text));
        }
        Ok(script_value(plain(&result["result"])))
    }

    async fn screenshot(&self, tab: &TabHandle) -> Result<Vec<u8>> {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD as B64;
        let result = self
            .call("browsingContext.captureScreenshot", json!({"context": tab.id}))
            .await
            .context("BiDi browsingContext.captureScreenshot failed")?;
        let data = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("BiDi screenshot carried no image data"))?;
        B64.decode(data).context("BiDi screenshot was not base64")
    }

    async fn ax_nodes(&self, tab: &TabHandle) -> Result<Option<Vec<AxNode>>> {
        let _ = tab;
        Ok(None)
    }

    async fn cookies(&self) -> Result<Vec<Cookie>> {
        let result = self
            .call("storage.getCookies", json!({}))
            .await
            .context("BiDi storage.getCookies failed")?;
        let mut cookies = Vec::new();
        for cookie in result
            .get("cookies")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            // A value that is not text comes as base64 and has no neutral form.
            if cookie["value"]["type"] != "string" {
                continue;
            }
            let text = |field: &Value| field.as_str().unwrap_or_default().to_string();
            cookies.push(Cookie {
                name: text(&cookie["name"]),
                value: text(&cookie["value"]["value"]),
                domain: text(&cookie["domain"]),
                path: cookie["path"].as_str().unwrap_or("/").into(),
                expires: cookie["expiry"].as_f64().unwrap_or(-1.0),
                http_only: cookie["httpOnly"].as_bool().unwrap_or(false),
                secure: cookie["secure"].as_bool().unwrap_or(false),
                same_site: match cookie["sameSite"].as_str() {
                    Some("strict") => Some("Strict".into()),
                    Some("lax") => Some("Lax".into()),
                    Some("none") => Some("None".into()),
                    _ => None,
                },
            });
        }
        Ok(cookies)
    }

    async fn set_cookies(&self, cookies: &[Cookie]) -> Result<()> {
        for cookie in cookies {
            let mut value = json!({
                "name": cookie.name,
                "value": {"type": "string", "value": cookie.value},
                "domain": cookie.domain,
                "path": cookie.path,
                "httpOnly": cookie.http_only,
                "secure": cookie.secure,
            });
            if cookie.expires >= 0.0 {
                value["expiry"] = json!(cookie.expires as i64);
            }
            if let Some(same_site) = &cookie.same_site {
                value["sameSite"] = json!(same_site.to_ascii_lowercase());
            }
            self.call("storage.setCookie", json!({"cookie": value}))
                .await
                .with_context(|| format!("BiDi storage.setCookie failed for {}", cookie.name))?;
        }
        Ok(())
    }

    async fn insert_text(&self, tab: &TabHandle, text: &str) -> Result<()> {
        // BiDi has no "insert text" primitive: the real input channel is a
        // key sequence, which is what a human produces. One keyboard types it,
        // so the characters arrive one after another.
        let keys: Vec<Value> = text
            .replace("\r\n", "\n")
            .chars()
            .flat_map(|character| ["keyDown", "keyUp"].map(|kind| json!({"type": kind, "value": character.to_string()})))
            .collect();
        let actions = json!([{"type": "key", "id": "shenko-text", "actions": keys}]);
        self.call("input.performActions", json!({"context": tab.id, "actions": actions}))
            .await
            .context("BiDi input.performActions failed")?;
        Ok(())
    }

    async fn press_key(&self, tab: &TabHandle, key: &str, modifiers: &[KeyModifier]) -> Result<()> {
        let (base_key, mods) = parse_key_combo(key, modifiers);
        let value = bidi_key_value(&base_key);
        let mut sequence: Vec<Value> = Vec::with_capacity(mods.len() * 2 + 2);
        for modifier in &mods {
            sequence.push(json!({"type": "keyDown", "value": bidi_modifier_value(*modifier)}));
        }
        sequence.push(json!({"type": "keyDown", "value": value}));
        sequence.push(json!({"type": "keyUp", "value": value}));
        for modifier in mods.iter().rev() {
            sequence.push(json!({"type": "keyUp", "value": bidi_modifier_value(*modifier)}));
        }
        self.call(
            "input.performActions",
            json!({
                "context": tab.id,
                "actions": [{
                    "type": "key",
                    "id": "shenko-key",
                    "actions": sequence,
                }],
            }),
        )
        .await
        .context("BiDi input.performActions failed")?;
        Ok(())
    }

    async fn click_at(
        &self,
        tab: &TabHandle,
        x: f64,
        y: f64,
        button: MouseButton,
        count: u32,
    ) -> Result<()> {
        let btn = button.bidi_code();
        let mut pointer_actions = vec![json!({
            "type": "pointerMove",
            "x": x.round() as i64,
            "y": y.round() as i64,
            "origin": "viewport",
        })];
        for _ in 0..count.max(1) {
            pointer_actions.push(json!({"type": "pointerDown", "button": btn}));
            pointer_actions.push(json!({"type": "pointerUp", "button": btn}));
        }
        self.call(
            "input.performActions",
            json!({
                "context": tab.id,
                "actions": [{
                    "type": "pointer",
                    "id": "shenko-mouse",
                    "parameters": {"pointerType": "mouse"},
                    "actions": pointer_actions,
                }],
            }),
        )
        .await
        .context("BiDi pointer click failed")?;
        Ok(())
    }

    async fn hover(&self, tab: &TabHandle, x: f64, y: f64) -> Result<()> {
        self.call(
            "input.performActions",
            json!({
                "context": tab.id,
                "actions": [{
                    "type": "pointer",
                    "id": "shenko-mouse",
                    "parameters": {"pointerType": "mouse"},
                    "actions": [{
                        "type": "pointerMove",
                        "x": x.round() as i64,
                        "y": y.round() as i64,
                        "origin": "viewport",
                    }],
                }],
            }),
        )
        .await
        .context("BiDi pointer hover failed")?;
        Ok(())
    }

    async fn drag(
        &self,
        tab: &TabHandle,
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
    ) -> Result<()> {
        let mut pointer_actions = vec![
            json!({
                "type": "pointerMove",
                "x": from_x.round() as i64,
                "y": from_y.round() as i64,
                "origin": "viewport",
            }),
            json!({"type": "pointerDown", "button": 0}),
        ];
        const STEPS: usize = 5;
        for step in 1..=STEPS {
            let t = step as f64 / STEPS as f64;
            let cx = from_x + (to_x - from_x) * t;
            let cy = from_y + (to_y - from_y) * t;
            pointer_actions.push(json!({
                "type": "pointerMove",
                "x": cx.round() as i64,
                "y": cy.round() as i64,
                "origin": "viewport",
                "duration": 20,
            }));
        }
        pointer_actions.push(json!({"type": "pointerUp", "button": 0}));
        self.call(
            "input.performActions",
            json!({
                "context": tab.id,
                "actions": [{
                    "type": "pointer",
                    "id": "shenko-mouse",
                    "parameters": {"pointerType": "mouse"},
                    "actions": pointer_actions,
                }],
            }),
        )
        .await
        .context("BiDi pointer drag failed")?;
        Ok(())
    }

    async fn scroll(
        &self,
        tab: &TabHandle,
        delta_x: f64,
        delta_y: f64,
        x: f64,
        y: f64,
    ) -> Result<()> {
        self.call(
            "input.performActions",
            json!({
                "context": tab.id,
                "actions": [{
                    "type": "wheel",
                    "id": "shenko-wheel",
                    "actions": [{
                        "type": "scroll",
                        "x": x.round() as i64,
                        "y": y.round() as i64,
                        "deltaX": delta_x.round() as i64,
                        "deltaY": delta_y.round() as i64,
                    }],
                }],
            }),
        )
        .await
        .context("BiDi wheel action failed")?;
        Ok(())
    }

    async fn configure_downloads(&self, dir: &Path) -> Result<()> {
        // Best-effort BiDi download behavior command; Firefox profile user.js
        // already sets browser.download.dir at launch.
        let _ = self
            .ws
            .request_within(
                "browser.setDownloadBehavior",
                json!({
                    "downloadBehavior": {
                        "type": "allowed",
                        "destinationFolder": dir.to_string_lossy(),
                    }
                }),
                Some(&self.session_id),
                STEER_TIMEOUT,
            )
            .await;
        Ok(())
    }

    fn take_download_events(&self) -> Vec<DownloadEvent> {
        std::mem::take(
            &mut *self
                .downloads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *self.notices.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    async fn close_browser(&self) {
        let _ = self.call("browser.close", json!({})).await;
    }

    async fn shutdown(&self) {
        let _ = self.call("session.end", json!({})).await;
        self.ws.close().await;
    }
}

/// A script result as plain JSON. BiDi names the type of every value and
/// gives objects as pairs. A value without a JSON form is named by its type.
fn plain(result: &Value) -> Value {
    let value = &result["value"];
    match result["type"].as_str().unwrap_or("undefined") {
        "undefined" | "null" => Value::Null,
        "string" | "number" | "boolean" => value.clone(),
        "array" => value.as_array().into_iter().flatten().map(plain).collect(),
        "object" => Value::Object(
            value
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|pair| Some((pair[0].as_str()?.to_owned(), plain(&pair[1]))))
                .collect(),
        ),
        other => json!(format!("[{other}]")),
    }
}

/// BiDi code point for a keyboard modifier key.
fn bidi_modifier_value(modifier: KeyModifier) -> &'static str {
    match modifier {
        KeyModifier::Control => "\u{e009}",
        KeyModifier::Shift => "\u{e008}",
        KeyModifier::Alt => "\u{e00a}",
        KeyModifier::Meta => "\u{e03d}",
    }
}

/// BiDi names a key by the code point the WebDriver standard gives it, or by its character.
fn bidi_key_value(key: &str) -> String {
    match key {
        "Enter" => "\u{e007}".into(),
        "Tab" => "\u{e004}".into(),
        "Escape" => "\u{e00c}".into(),
        "Backspace" => "\u{e003}".into(),
        "Delete" => "\u{e017}".into(),
        "ArrowUp" => "\u{e013}".into(),
        "ArrowDown" => "\u{e015}".into(),
        "ArrowLeft" => "\u{e012}".into(),
        "ArrowRight" => "\u{e014}".into(),
        "PageUp" => "\u{e00e}".into(),
        "PageDown" => "\u{e00f}".into(),
        "Home" => "\u{e011}".into(),
        "End" => "\u{e010}".into(),
        "Space" => " ".into(),
        "Control" => "\u{e009}".into(),
        "Shift" => "\u{e008}".into(),
        "Alt" => "\u{e00a}".into(),
        "Meta" => "\u{e03d}".into(),
        "F1" => "\u{e031}".into(),
        "F2" => "\u{e032}".into(),
        "F3" => "\u{e033}".into(),
        "F4" => "\u{e034}".into(),
        "F5" => "\u{e035}".into(),
        "F6" => "\u{e036}".into(),
        "F7" => "\u{e037}".into(),
        "F8" => "\u{e038}".into(),
        "F9" => "\u{e039}".into(),
        "F10" => "\u{e03a}".into(),
        "F11" => "\u{e03b}".into(),
        "F12" => "\u{e03c}".into(),
        other => other.to_string(),
    }
}
