//! Page actions, controller epoch/lease control and identity operations.
//!
//! an action is bound to one observation and one
//! live controller epoch. A stale observation, a revoked lease or a page that
//! changed underneath the agent is rejected before anything is sent. The
//! receipt of a delivered action says when its effect on the application is
//! not verified. Only a command that was sent and never answered is unknown.
//! Nothing is replayed.
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::Value;
use shenko_types::ids::EntityId;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::protocol::{FaultStage, TabHandle, fault_stage};
use super::engine::EngineFamily;
use super::sandbox;
use super::{
    ActionReceipt, ActionReport, ActionRequest, BrowserProvider, BrowserSession, ControlFacts, ControlOp, ControlRequest,
    ControllerRole, IdentityFacts, IdentityOp, IdentityRequest, ObserveOptions, PageAction, StorageState,
    now_rfc3339,
};

/// Longest a `wait_for` action may poll.
const MAX_WAIT_MS: u64 = 30_000;
/// Longest accepted typed text.
const MAX_TYPED_CHARS: usize = 4096;
/// Longest accepted action script.
const MAX_SCRIPT_BYTES: usize = 64 * 1024;
/// Longest script result kept in a receipt.
const MAX_SCRIPT_RESULT_BYTES: usize = 64 * 1024;
/// Longest wait for a page that starts loading because of a batch.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
/// What an acknowledged input proves, and what it does not.
const UNVERIFIED: &str =
    "delivered; how the application reacted is not verified, look at the page";

/// Read the focused element's current value length, so a typed text can be
/// verified instead of merely assumed.
const ACTIVE_VALUE_SCRIPT: &str = r#"(function () {
  const el = document.activeElement;
  if (!el) return JSON.stringify({ok: false});
  const value = el.value === undefined ? "" : String(el.value);
  return JSON.stringify({ok: true, length: value.length, tag: el.tagName.toLowerCase()});
})()"#;

impl BrowserProvider {
    /// Perform a bounded list of actions on one tab of a live session.
    pub async fn act(&self, request: ActionRequest, caller: EntityId) -> Result<ActionReport> {
        let session = self.session(request.session_id)?;
        ensure!(
            !request.actions.is_empty() && request.actions.len() <= 32,
            "actions must be 1..=32 entries"
        );
        // The lease is checked before anything is sent: a human takeover
        // moves the epoch, and the agent's late input is rejected.
        self.check_input_lease(&session, &request, caller).await?;
        let tab = self.resolve_tab(&session, request.tab_id.as_deref()).await?;

        // The observation the caller bound to must be one this session
        // actually produced, and the page must still be the page it saw.
        let bound = {
            let observations = session.observations.lock().await;
            observations.get(&tab.handle.id).cloned()
        };
        let Some(bound) = bound else {
            bail!("this browser session has no observation to bind the action to; observe first");
        };
        ensure!(
            bound.observation_id == request.observation_id,
            "the observation id does not belong to the current observation of this tab"
        );
        let current = self
            .observe_tab(&session, &tab.handle, &ObserveOptions::default())
            .await
            .context("re-read the page before acting")?;
        ensure!(
            current.identity_digest == bound.identity_digest,
            "the page changed since the observation ({} -> {}); observe again before acting",
            bound.identity_digest,
            current.identity_digest
        );

        // The lease and the controller epoch are re-validated before every
        // dispatch, not only before the batch: a takeover may land while an
        // earlier action (for example a wait_for) is still running, and every
        // later action must then be refused instead of reaching the human's
        // session.
        let mut receipts: Vec<ActionReceipt> = Vec::new();
        for (index, action) in request.actions.iter().enumerate() {
            let stop = if receipts.last().is_some_and(|receipt| receipt.effect == "unknown") {
                Some("the previous action was sent and never answered; look at the page before acting again".into())
            } else {
                self.check_input_lease(&session, &request, caller).await.err().map(|error| {
                    format!("control of this session changed while the batch was running: {error}")
                })
            };
            if let Some(reason) = stop {
                receipts.extend(request.actions.iter().enumerate().skip(index).map(|(skipped, remaining)| {
                    ActionReceipt {
                        index: skipped,
                        kind: remaining.kind().to_string(),
                        transport: "refused".into(),
                        effect: "none".into(),
                        detail: Some(format!("the action was never dispatched: {reason}")),
                        observed_effect: None,
                        screenshot_object: None,
                        sandbox_path: None,
                    }
                }));
                break;
            }
            receipts.push(self.run_action(&session, &tab.handle, action, index).await);
        }
        // A click may have started loading another page or opened a tab.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let mut notices = session.protocol.take_notices();
        notices.extend(self.sync_downloads(&session).await);
        let known: Vec<String> = session.tabs.lock().await.keys().cloned().collect();
        if self.sync_tabs(&session).await.is_ok() {
            notices.extend(self.tab_facts(&session).await.into_iter().filter(|tab| !known.contains(&tab.tab_id)).map(
                |tab| format!("a new tab opened during the batch: tab_id {}, {}", tab.tab_id, tab.url),
            ));
        }
        session.protocol.wait_loaded(&tab.handle, None, SETTLE_TIMEOUT).await;
        let after = self
            .observe_tab(&session, &tab.handle, &ObserveOptions::default())
            .await
            .ok();
        if let Some(after) = after.as_ref() {
            let mut observations = session.observations.lock().await;
            observations.insert(tab.handle.id.clone(), after.clone());
        }
        let effect = aggregate_effect(&receipts);
        Ok(ActionReport {
            session_id: session.session_id,
            tab_id: tab.handle.id.clone(),
            observation_id: request.observation_id,
            controller_epoch: session.epoch.load(Ordering::Relaxed),
            receipts,
            after,
            effect,
            notices,
        })
    }

    /// Verify the caller still holds this session's input lease at the
    /// current controller epoch. A human takeover moves the epoch and drops
    /// the agent's lease, so late input is rejected instead of racing the
    /// human.
    async fn check_input_lease(
        &self,
        session: &Arc<BrowserSession>,
        request: &ActionRequest,
        caller: EntityId,
    ) -> Result<()> {
        let lease = session.lease.lock().await;
        let Some(lease) = lease.as_ref() else {
            bail!("no input lease is held for this browser session; acquire control first");
        };
        ensure!(
            lease.token == request.lease_token,
            "lease token does not match the current input lease"
        );
        ensure!(
            lease.holder == caller,
            "the input lease belongs to a different controller instance"
        );
        ensure!(
            lease.epoch == session.epoch.load(Ordering::Relaxed),
            "the controller epoch moved (a human took over this session); \
             take a fresh observation and acquire a new lease before acting"
        );
        ensure!(
            lease.role == ControllerRole::Agent,
            "a human currently holds control of this browser session"
        );
        Ok(())
    }

    /// Run one action and describe what actually happened.
    async fn run_action(
        &self,
        session: &Arc<BrowserSession>,
        tab: &TabHandle,
        action: &PageAction,
        index: usize,
    ) -> ActionReceipt {
        let kind = action.kind();
        let mut receipt = ActionReceipt {
            index,
            kind: kind.to_string(),
            transport: "acked".into(),
            effect: "none".into(),
            detail: None,
            observed_effect: None,
            screenshot_object: None,
            sandbox_path: None,
        };
        match action {
            PageAction::Navigate { url } => {
                if url.len() > super::MAX_URL {
                    return rejected(receipt, "url is too long");
                }
                match self.navigate(session, tab, url).await {
                    Ok(outcome) => match &outcome.error_text {
                        Some(error) => {
                            receipt.effect = if outcome.may_have_arrived() { "partial" } else { "none" }.into();
                            receipt.detail = Some(format!("the page did not load: {error}"));
                        }
                        None => {
                            receipt.effect = "complete".into();
                            receipt.observed_effect = Some(format!(
                                "the tab shows {} ({})",
                                outcome.url,
                                outcome.ready_state.as_deref().unwrap_or("load state not reported")
                            ));
                        }
                    },
                    Err(error) => faulted(&mut receipt, &error, "partial"),
                }
            }
            PageAction::Click { selector, text } => {
                if selector.is_none() && text.is_none() {
                    return rejected(receipt, "a click needs a selector or a text");
                }
                let script = super::scripts::click_script(selector.as_deref(), text.as_deref());
                match session.protocol.evaluate_json(tab, &script).await {
                    Ok(result) if !found(&result) => {
                        return rejected(receipt, "no element matched the requested target");
                    }
                    Ok(result) => {
                        receipt.effect = "partial".into();
                        receipt.detail = Some(UNVERIFIED.into());
                        receipt.observed_effect = result
                            .get("tag")
                            .and_then(Value::as_str)
                            .map(|tag| format!("clicked a <{tag}> element"));
                    }
                    // A handler's exception does not reach the script, so the
                    // script itself failed before it clicked.
                    Err(error) => faulted(&mut receipt, &error, "none"),
                }
            }
            PageAction::ClickAt {
                x,
                y,
                button,
                count,
            } => {
                if !x.is_finite() || !y.is_finite() {
                    return rejected(receipt, "click_at coordinates must be finite numbers");
                }
                if *count == 0 || *count > 3 {
                    return rejected(receipt, "click_at count must be 1..=3");
                }
                match session.protocol.click_at(tab, *x, *y, *button, *count).await {
                    Ok(()) => {
                        receipt.effect = "partial".into();
                        receipt.detail = Some(UNVERIFIED.into());
                        receipt.observed_effect = Some(format!(
                            "clicked ({x:.0}, {y:.0}) with {} button (count {count})",
                            button.cdp_name()
                        ));
                    }
                    Err(error) => faulted(&mut receipt, &error, "partial"),
                }
            }
            PageAction::Hover { selector, x, y } => {
                let coords = match (selector.as_deref(), x, y) {
                    (Some(selector), _, _) => {
                        let script = super::scripts::locate_script(selector);
                        match session.protocol.evaluate_json(tab, &script).await {
                            Ok(result) if !found(&result) => {
                                return rejected(receipt, "no element matched the requested hover selector");
                            }
                            Ok(result) => {
                                let cx = result.get("x").and_then(Value::as_f64);
                                let cy = result.get("y").and_then(Value::as_f64);
                                match (cx, cy) {
                                    (Some(cx), Some(cy)) if cx.is_finite() && cy.is_finite() => (cx, cy),
                                    _ => return rejected(receipt, "hover target had no finite bounding box"),
                                }
                            }
                            Err(error) => {
                                faulted(&mut receipt, &error, "none");
                                return receipt;
                            }
                        }
                    }
                    (None, Some(x), Some(y)) if x.is_finite() && y.is_finite() => (*x, *y),
                    _ => {
                        return rejected(receipt, "hover requires a selector or finite x and y coordinates");
                    }
                };
                match session.protocol.hover(tab, coords.0, coords.1).await {
                    Ok(()) => {
                        receipt.effect = "partial".into();
                        receipt.detail = Some(UNVERIFIED.into());
                        receipt.observed_effect =
                            Some(format!("moved pointer to ({:.0}, {:.0})", coords.0, coords.1));
                    }
                    Err(error) => faulted(&mut receipt, &error, "partial"),
                }
            }
            PageAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => {
                if !from_x.is_finite()
                    || !from_y.is_finite()
                    || !to_x.is_finite()
                    || !to_y.is_finite()
                {
                    return rejected(receipt, "drag coordinates must be finite numbers");
                }
                match session.protocol.drag(tab, *from_x, *from_y, *to_x, *to_y).await {
                    Ok(()) => {
                        receipt.effect = "partial".into();
                        receipt.detail = Some(UNVERIFIED.into());
                        receipt.observed_effect = Some(format!(
                            "dragged from ({from_x:.0}, {from_y:.0}) to ({to_x:.0}, {to_y:.0})"
                        ));
                    }
                    Err(error) => faulted(&mut receipt, &error, "partial"),
                }
            }
            PageAction::Fill {
                selector,
                value,
                submit,
            } => {
                if value.len() > 64 * 1024 {
                    return rejected(receipt, "value is too long");
                }
                let script = super::scripts::fill_script(selector, value, *submit);
                match session.protocol.evaluate_json(tab, &script).await {
                    Ok(result) if !found(&result) => {
                        return rejected(receipt, "no element matched the requested field");
                    }
                    Ok(result) if result.get("holdsValue").and_then(Value::as_bool) == Some(false) => {
                        let tag = result.get("tag").and_then(Value::as_str).unwrap_or("element");
                        return rejected(receipt, &format!("a <{tag}> holds no value; click it and use type"));
                    }
                    Ok(result) => {
                        let submitted = result
                            .get("submitted")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let length = result.get("valueLen").and_then(Value::as_u64).unwrap_or(0);
                        receipt.effect = "partial".into();
                        receipt.detail = Some(UNVERIFIED.into());
                        receipt.observed_effect = Some(format!(
                            "the field now holds {length} characters{}",
                            if submitted {
                                " and the form was submitted"
                            } else {
                                ""
                            }
                        ));
                    }
                    Err(error) => faulted(&mut receipt, &error, "partial"),
                }
            }
            PageAction::Type { text } => {
                if text.is_empty() || text.chars().count() > MAX_TYPED_CHARS {
                    return rejected(receipt, "text must be 1..=4096 characters");
                }
                match session.protocol.insert_text(tab, text).await {
                    Ok(()) => {
                        receipt.effect = "partial".into();
                        receipt.detail = Some(UNVERIFIED.into());
                        receipt.observed_effect =
                            Some(match session.protocol.evaluate_json(tab, ACTIVE_VALUE_SCRIPT).await {
                                Ok(result) => {
                                    let length = result
                                        .get("length")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0);
                                    format!("the focused field holds {length} characters")
                                }
                                Err(error) => format!("the focused field could not be read back: {error:#}"),
                            });
                    }
                    Err(error) => faulted(&mut receipt, &error, "partial"),
                }
            }
            PageAction::Press { key, modifiers } => {
                if key.is_empty() || key.len() > 64 {
                    return rejected(receipt, "key name must be 1..=64 characters");
                }
                match session.protocol.press_key(tab, key, modifiers).await {
                    Ok(()) => {
                        receipt.effect = "partial".into();
                        receipt.detail = Some(UNVERIFIED.into());
                        receipt.observed_effect = if modifiers.is_empty() {
                            Some(format!("pressed {key}"))
                        } else {
                            let mods: Vec<&str> = modifiers.iter().map(|m| m.key_name()).collect();
                            Some(format!("pressed {}+{key}", mods.join("+")))
                        };
                    }
                    Err(error) => faulted(&mut receipt, &error, "partial"),
                }
            }
            PageAction::Scroll { dx, dy, x, y } => {
                if !dx.is_finite()
                    || !dy.is_finite()
                    || x.is_some_and(|v| !v.is_finite())
                    || y.is_some_and(|v| !v.is_finite())
                {
                    return rejected(receipt, "scroll deltas and coordinates must be finite numbers");
                }
                let (px, py) = (x.unwrap_or(0.0), y.unwrap_or(0.0));
                match session.protocol.scroll(tab, *dx, *dy, px, py).await {
                    Ok(()) => {
                        receipt.effect = "partial".into();
                        receipt.detail = Some(UNVERIFIED.into());
                        receipt.observed_effect = Some(if *dx == 0.0 {
                            format!("sent a wheel movement of {dy}")
                        } else {
                            format!("sent a wheel movement of ({dx}, {dy})")
                        });
                    }
                    Err(error) => faulted(&mut receipt, &error, "partial"),
                }
            }
            PageAction::WaitFor {
                selector,
                timeout_ms,
            } => {
                let timeout = timeout_ms.unwrap_or(5_000).min(MAX_WAIT_MS);
                let script = super::scripts::exists_script(selector);
                let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout);
                receipt.detail = Some(format!("{selector} did not match within {timeout}ms"));
                while tokio::time::Instant::now() < deadline {
                    match session.protocol.evaluate_json(tab, &script).await {
                        Ok(result) if found(&result) => {
                            receipt.effect = "complete".into();
                            receipt.detail = None;
                            receipt.observed_effect = Some(format!("{selector} matched"));
                            break;
                        }
                        Ok(_) => {}
                        // A document being replaced refuses scripts for a moment.
                        Err(error) if fault_stage(&error) == Some(FaultStage::Answered) => {}
                        Err(error) => return rejected(receipt, &format!("{error:#}")),
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            PageAction::Evaluate { script } => {
                if script.len() > MAX_SCRIPT_BYTES {
                    return rejected(receipt, "script is too long");
                }
                match session.protocol.evaluate_json(tab, script).await {
                    Ok(result) => {
                        let text = match result {
                            Value::String(text) => text,
                            other => other.to_string(),
                        };
                        receipt.effect = "complete".into();
                        receipt.observed_effect = Some(super::view::clip(&text, MAX_SCRIPT_RESULT_BYTES));
                    }
                    Err(error) => faulted(&mut receipt, &error, "partial"),
                }
            }
            PageAction::Screenshot { save_to } => {
                let bytes = match session.protocol.screenshot(tab).await {
                    Ok(bytes) => bytes,
                    Err(error) => return rejected(receipt, &format!("{error:#}")),
                };
                let sealed = self.store.cas.seal_object(
                    &bytes,
                    "image/png",
                    "browser-effects",
                    "browser-screenshot",
                    1,
                );
                match sealed {
                    Ok(sealed) => {
                        let digest = sealed.object.digest.to_string();
                        let mut sandbox_path = None;
                        match (&self.home_dir, save_to) {
                            (Some(home), Some(explicit)) => {
                                match sandbox::write_home_file(home, explicit, &bytes) {
                                    Ok(saved) => sandbox_path = Some(saved),
                                    Err(error) => {
                                        receipt.detail = Some(format!(
                                            "screenshot sealed to CAS but could not be saved to {explicit}: {error:#}"
                                        ));
                                    }
                                }
                            }
                            (Some(home), None) => {
                                let default_path = sandbox::default_screenshot_guest_path(&tab.id);
                                if let Ok(saved) = sandbox::write_home_file(home, &default_path, &bytes) {
                                    sandbox_path = Some(saved);
                                }
                            }
                            (None, Some(explicit)) => {
                                receipt.detail = Some(format!(
                                    "screenshot sealed to CAS, but save_to={explicit} requires a configured sandbox /home directory"
                                ));
                            }
                            (None, None) => {}
                        }
                        receipt.effect = "complete".into();
                        receipt.observed_effect = Some(digest);
                        receipt.screenshot_object = Some(sealed.object);
                        receipt.sandbox_path = sandbox_path;
                    }
                    Err(error) => {
                        self.store.close_external_writer();
                        receipt.transport = "failed".into();
                        receipt.detail = Some(error.to_string());
                    }
                }
            }
        }
        receipt
    }

    // ------------------------------------------------------------------
    // Controller epoch and input lease
    // ------------------------------------------------------------------

    /// Manage the single controller of one session: acquire, release,
    /// human takeover, hand-back and status.
    pub async fn control(
        &self,
        request: ControlRequest,
        caller: EntityId,
    ) -> Result<ControlFacts> {
        let session = self.session(request.session_id)?;
        let mut lease = session.lease.lock().await;
        match request.op {
            ControlOp::Acquire => {
                if lease
                    .as_ref()
                    .is_some_and(|lease| lease.role == ControllerRole::Human)
                {
                    bail!("a human currently holds control of this browser session");
                }
                let token = EntityId::new();
                let epoch = session.epoch.load(Ordering::Relaxed);
                *lease = Some(super::Lease {
                    token,
                    holder: caller,
                    role: ControllerRole::Agent,
                    epoch,
                    acquired_at: now_rfc3339(),
                });
                Ok(ControlFacts {
                    session_id: session.session_id,
                    controller_epoch: epoch,
                    holder: Some(caller.to_string()),
                    role: Some(ControllerRole::Agent),
                    lease_token: Some(token),
                    acquired_at: lease.as_ref().map(|lease| lease.acquired_at.clone()),
                    display_domain_id: session.domain_id.clone(),
                    note: "the agent holds the input lease at this controller epoch".into(),
                })
            }
            ControlOp::Release => {
                if let Some(current) = lease.as_ref() {
                    if let Some(token) = request.lease_token {
                        ensure!(
                            current.token == token,
                            "the lease token does not match the current input lease"
                        );
                    }
                    ensure!(
                        current.role == ControllerRole::Agent,
                        "a human holds control; use hand_back instead"
                    );
                }
                *lease = None;
                Ok(ControlFacts {
                    session_id: session.session_id,
                    controller_epoch: session.epoch.load(Ordering::Relaxed),
                    holder: None,
                    role: None,
                    lease_token: None,
                    acquired_at: None,
                    display_domain_id: session.domain_id.clone(),
                    note: "the input lease was released; a new lease must be acquired before acting"
                        .into(),
                })
            }
            ControlOp::Takeover => {
                // A human takes over the live session: the epoch moves, so
                // every input the agent still holds becomes invalid.
                let epoch = session.epoch.fetch_add(1, Ordering::Relaxed) + 1;
                let token = EntityId::new();
                *lease = Some(super::Lease {
                    token,
                    holder: caller,
                    role: ControllerRole::Human,
                    epoch,
                    acquired_at: now_rfc3339(),
                });
                Ok(ControlFacts {
                    session_id: session.session_id,
                    controller_epoch: epoch,
                    holder: Some(caller.to_string()),
                    role: Some(ControllerRole::Human),
                    lease_token: Some(token),
                    acquired_at: lease.as_ref().map(|lease| lease.acquired_at.clone()),
                    display_domain_id: session.domain_id.clone(),
                    note: "a human holds control; the agent's previous epoch is invalid and its \
                            late input is rejected"
                        .into(),
                })
            }
            ControlOp::HandBack => {
                if lease
                    .as_ref()
                    .is_some_and(|lease| lease.role == ControllerRole::Human)
                {
                    *lease = None;
                }
                Ok(ControlFacts {
                    session_id: session.session_id,
                    controller_epoch: session.epoch.load(Ordering::Relaxed),
                    holder: None,
                    role: None,
                    lease_token: None,
                    acquired_at: None,
                    display_domain_id: session.domain_id.clone(),
                    note: "control was handed back; the agent must acquire a new lease and take a \
                            fresh observation before acting"
                        .into(),
                })
            }
            ControlOp::Status => Ok(ControlFacts {
                session_id: session.session_id,
                controller_epoch: session.epoch.load(Ordering::Relaxed),
                holder: lease.as_ref().map(|_| caller.to_string()),
                role: lease.as_ref().map(|lease| lease.role),
                lease_token: lease.as_ref().map(|lease| lease.token),
                acquired_at: lease.as_ref().map(|lease| lease.acquired_at.clone()),
                display_domain_id: session.domain_id.clone(),
                note: "current controller state of this session".into(),
            }),
        }
    }

    // ------------------------------------------------------------------
    // Identity operations
    // ------------------------------------------------------------------

    /// Manage persistent identities and the weaker storageState form.
    pub async fn identity_op(&self, request: IdentityRequest) -> Result<IdentityFacts> {
        match request.op {
            IdentityOp::Create => {
                let profile_id = request
                    .profile_id
                    .clone()
                    .ok_or_else(|| anyhow!("create requires a profile_id"))?;
                let family = request
                    .engine
                    .as_deref()
                    .and_then(super::engine::family_named)
                    .unwrap_or(EngineFamily::Chromium);
                self.create_identity(&profile_id, family)
            }
            IdentityOp::List => {
                let identities = self.list_identities();
                let mut facts = IdentityFacts {
                    profile_id: String::new(),
                    directory: String::new(),
                    engine_family: String::new(),
                    created_at: now_rfc3339(),
                    writer: None,
                    live_sessions: vec![],
                    storage_state: None,
                    note: format!("{} known persistent identities", identities.len()),
                };
                facts.storage_state = None;
                Ok(facts)
            }
            IdentityOp::Describe => {
                let profile_id = request
                    .profile_id
                    .clone()
                    .ok_or_else(|| anyhow!("describe requires a profile_id"))?;
                let identities = self.list_identities();
                identities
                    .into_iter()
                    .find(|identity| identity.profile_id == profile_id)
                    .ok_or_else(|| anyhow!("unknown persistent identity {profile_id}"))
            }
            IdentityOp::ExportState => {
                let session_id = request
                    .session_id
                    .ok_or_else(|| anyhow!("export_state requires a live session_id"))?;
                let session = self.session(session_id)?;
                let tab = self.resolve_tab(&session, request.tab_id.as_deref()).await?;
                let cookies = session.protocol.cookies().await?;
                let local = session
                    .protocol
                    .evaluate_json(&tab.handle, &super::scripts::local_storage_script())
                    .await?;
                let items = local
                    .get("items")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let state = StorageState {
                    origin: local
                        .get("origin")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    cookies,
                    local_storage: items,
                    exported_at: now_rfc3339(),
                    note: "storageState is cookies plus origin-scoped localStorage. It is not \
                            live page state: tabs, in-page memory and open sockets are not \
                            included and are not restored by it"
                        .into(),
                };
                let profile_id = session.profile_id.clone();
                let mut facts = self
                    .list_identities()
                    .into_iter()
                    .find(|identity| identity.profile_id == profile_id)
                    .unwrap_or(IdentityFacts {
                        profile_id: profile_id.clone(),
                        directory: self.profile_dir(&profile_id).to_string_lossy().to_string(),
                        engine_family: String::new(),
                        created_at: now_rfc3339(),
                        writer: None,
                        live_sessions: vec![],
                        storage_state: None,
                        note: String::new(),
                    });
                facts.storage_state = Some(state);
                Ok(facts)
            }
            IdentityOp::ImportState => {
                let session_id = request
                    .session_id
                    .ok_or_else(|| anyhow!("import_state requires a live session_id"))?;
                let session = self.session(session_id)?;
                let tab = self.resolve_tab(&session, request.tab_id.as_deref()).await?;
                let state = request
                    .state
                    .ok_or_else(|| anyhow!("import_state requires the storage state document"))?;
                let cookies = state
                    .get("cookies")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                Some(super::protocol::Cookie {
                                    name: item.get("name")?.as_str()?.to_string(),
                                    value: item.get("value")?.as_str()?.to_string(),
                                    domain: item
                                        .get("domain")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    path: item
                                        .get("path")
                                        .and_then(Value::as_str)
                                        .unwrap_or("/")
                                        .to_string(),
                                    expires: item.get("expires").and_then(Value::as_f64).unwrap_or(-1.0),
                                    http_only: item
                                        .get("http_only")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false),
                                    secure: item
                                        .get("secure")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false),
                                    same_site: item
                                        .get("same_site")
                                        .and_then(Value::as_str)
                                        .map(str::to_string),
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if !cookies.is_empty() {
                    session.protocol.set_cookies(&cookies).await?;
                }
                let items = state
                    .get("local_storage")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                // The cookies are already set, so a refused localStorage write
                // is part of the outcome and not a failed import.
                let mut stored = format!("{} localStorage entries", items.len());
                if !items.is_empty() {
                    let script = super::scripts::set_local_storage_script(&items);
                    let refused = match session.protocol.evaluate_json(&tab.handle, &script).await {
                        Ok(result) => result.get("error").map(Value::to_string),
                        Err(error) if fault_stage(&error) == Some(FaultStage::Lost) => return Err(error),
                        Err(error) => Some(format!("{error:#}")),
                    };
                    if let Some(refused) = refused {
                        stored = format!("no confirmed localStorage entries ({refused})");
                    }
                }
                let profile_id = session.profile_id.clone();
                let mut facts = self
                    .list_identities()
                    .into_iter()
                    .find(|identity| identity.profile_id == profile_id)
                    .unwrap_or(IdentityFacts {
                        profile_id: profile_id.clone(),
                        directory: self.profile_dir(&profile_id).to_string_lossy().to_string(),
                        engine_family: String::new(),
                        created_at: now_rfc3339(),
                        writer: None,
                        live_sessions: vec![],
                        storage_state: None,
                        note: String::new(),
                    });
                facts.note = format!(
                    "imported {} cookies and {stored} into the live session",
                    cookies.len()
                );
                Ok(facts)
            }
        }
    }
}

fn found(result: &Value) -> bool {
    result.get("found").and_then(Value::as_bool).unwrap_or(false)
}

fn rejected(mut receipt: ActionReceipt, reason: &str) -> ActionReceipt {
    receipt.transport = "rejected".into();
    receipt.detail = Some(reason.into());
    receipt
}

/// Write down how far a failed command got. `raised` is the effect a page
/// script may have had before it raised an exception.
fn faulted(receipt: &mut ActionReceipt, error: &anyhow::Error, raised: &str) {
    let (transport, effect, note) = match fault_stage(error) {
        Some(FaultStage::Lost) => ("unknown", "unknown", ""),
        Some(FaultStage::Answered) => {
            ("acked", "partial", "; what it changed before that is not verified, look at the page")
        }
        Some(FaultStage::Raised) if raised == "partial" => {
            ("acked", "partial", "; what the script changed before that is not verified, look at the page")
        }
        Some(FaultStage::NotSent | FaultStage::Refused | FaultStage::Raised) | None => ("rejected", "none", ""),
    };
    receipt.transport = transport.into();
    receipt.effect = effect.into();
    receipt.detail = Some(format!("{error:#}{note}"));
}

/// The effect of a whole batch. One unanswered command makes it unknown;
/// a batch that did only some of its work is partial.
fn aggregate_effect(receipts: &[ActionReceipt]) -> String {
    let all = |effect: &str| receipts.iter().all(|receipt| receipt.effect == effect);
    if receipts.iter().any(|receipt| receipt.effect == "unknown") {
        "unknown"
    } else if all("none") {
        "none"
    } else if all("complete") {
        "complete"
    } else {
        "partial"
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::engine::{EngineFamily, EngineSpec, SessionMode};
    use crate::browser::protocol::{
        AxNode, BrowserProtocol, Cookie, KeyModifier, MouseButton, NavOutcome, TabInfo,
    };
    use crate::desktop::HumanInputObserver;
    use shenko_store::Store;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use tokio::sync::Mutex as AsyncMutex;

    /// A protocol boundary that stands in for the real browser: the page
    /// itself is synthetic, but every lease/epoch/observer/refusal decision
    /// runs through the production `act` path, and every input dispatch is
    /// recorded so refused actions can be proven never to have been sent.
    struct RecordingProtocol {
        wait_found: bool,
        wait_selector: String,
        wait_started: Arc<tokio::sync::Notify>,
        pressed: StdMutex<Vec<String>>,
        typed: StdMutex<Vec<String>>,
    }

    impl RecordingProtocol {
        fn snapshot(&self) -> Value {
            serde_json::json!({
                "url": "https://example.test/",
                "title": "fixture",
                "readyState": "complete",
                "text": "fixture",
                "textTruncated": false,
                "viewport": {"width": 1280, "height": 720, "deviceScaleFactor": 1.0},
                "links": [],
                "inputs": [],
                "buttons": []
            })
        }
    }

    #[async_trait::async_trait]
    impl BrowserProtocol for RecordingProtocol {
        fn kind(&self) -> &'static str {
            "test"
        }
        fn endpoint(&self) -> String {
            "test://fixture".into()
        }
        fn product(&self) -> String {
            "fixture".into()
        }
        async fn create_tab(&self) -> Result<TabHandle> {
            Ok(TabHandle { id: "tab-1".into() })
        }
        async fn list_tabs(&self) -> Result<Vec<TabInfo>> {
            Ok(vec![TabInfo {
                tab_id: "tab-1".into(),
                url: "https://example.test/".into(),
                title: "fixture".into(),
                group: String::new(),
            }])
        }
        async fn close_tab(&self, _tab: &TabHandle) -> Result<()> {
            Ok(())
        }
        async fn navigate(&self, _tab: &TabHandle, url: &str) -> Result<NavOutcome> {
            Ok(NavOutcome {
                url: url.into(),
                loader: None,
                error_text: None,
                ready_state: Some("complete".into()),
            })
        }
        async fn evaluate_json(&self, _tab: &TabHandle, script: &str) -> Result<Value> {
            if script == super::super::scripts::exists_script(&self.wait_selector) {
                self.wait_started.notify_one();
                return Ok(serde_json::json!({"found": self.wait_found}));
            }
            if script.contains("MAX_TARGETS = 256") || script == super::super::scripts::PAGE_STATE_SCRIPT {
                return Ok(self.snapshot());
            }
            if script == ACTIVE_VALUE_SCRIPT {
                return Ok(serde_json::json!({"ok": true, "length": 5, "tag": "input"}));
            }
            Ok(serde_json::json!({"found": true, "tag": "button"}))
        }
        async fn screenshot(&self, _tab: &TabHandle) -> Result<Vec<u8>> {
            Ok(b"png".to_vec())
        }
        async fn ax_nodes(&self, _tab: &TabHandle) -> Result<Option<Vec<AxNode>>> {
            Ok(None)
        }
        async fn cookies(&self) -> Result<Vec<Cookie>> {
            Ok(vec![])
        }
        async fn set_cookies(&self, _cookies: &[Cookie]) -> Result<()> {
            Ok(())
        }
        async fn insert_text(&self, _tab: &TabHandle, text: &str) -> Result<()> {
            self.typed.lock().unwrap().push(text.into());
            Ok(())
        }
        async fn press_key(&self, _tab: &TabHandle, key: &str, _modifiers: &[KeyModifier]) -> Result<()> {
            self.pressed.lock().unwrap().push(key.into());
            Ok(())
        }
        async fn click_at(
            &self,
            _tab: &TabHandle,
            _x: f64,
            _y: f64,
            _button: MouseButton,
            _count: u32,
        ) -> Result<()> {
            Ok(())
        }
        async fn hover(&self, _tab: &TabHandle, _x: f64, _y: f64) -> Result<()> {
            Ok(())
        }
        async fn drag(
            &self,
            _tab: &TabHandle,
            _from_x: f64,
            _from_y: f64,
            _to_x: f64,
            _to_y: f64,
        ) -> Result<()> {
            Ok(())
        }
        async fn scroll(
            &self,
            _tab: &TabHandle,
            _delta_x: f64,
            _delta_y: f64,
            _x: f64,
            _y: f64,
        ) -> Result<()> {
            Ok(())
        }
        async fn close_browser(&self) {}
        async fn shutdown(&self) {}
    }

    /// A live session registered with the provider exactly like an open one,
    /// bound to the shared display domain the human-input observer watches.
    fn test_provider(wait_found: bool) -> (Arc<BrowserProvider>, Arc<RecordingProtocol>, EntityId) {
        let dir = std::env::temp_dir().join(format!("shenko-browser-act-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap());
        let provider = Arc::new(BrowserProvider::new(store, dir));
        let protocol = Arc::new(RecordingProtocol {
            wait_found,
            wait_selector: "#ready".into(),
            wait_started: Arc::new(tokio::sync::Notify::new()),
            pressed: StdMutex::new(vec![]),
            typed: StdMutex::new(vec![]),
        });
        let session_id = EntityId::new();
        let handle = TabHandle { id: "tab-1".into() };
        let mut tabs = BTreeMap::new();
        tabs.insert(
            "tab-1".to_string(),
            crate::browser::TabEntry {
                handle,
                group: "default".into(),
                url: "https://example.test/".into(),
                title: "fixture".into(),
                revision: 1,
                opened: 0,
            },
        );
        let session = Arc::new(BrowserSession {
            session_id,
            profile_id: "default".into(),
            ephemeral: false,
            ephemeral_dir: StdMutex::new(None),
            run_id: "run-1".into(),
            engine: EngineSpec {
                path: PathBuf::from("/fixture/browser"),
                name: "fixture".into(),
                family: EngineFamily::Chromium,
                version: "1".into(),
                env: BTreeMap::new(),
            },
            mode_requested: "headless".into(),
            mode_effective: SessionMode::Headless,
            mode_degradation: None,
            display: None,
            domain_id: Some("test-domain".into()),
            endpoint: "test://fixture".into(),
            product: "fixture".into(),
            protocol: protocol.clone(),
            process: AsyncMutex::new(None),
            writer: StdMutex::new(None),
            display_handle: AsyncMutex::new(None),
            epoch: AtomicU64::new(1),
            lease: AsyncMutex::new(None),
            tabs: AsyncMutex::new(tabs),
            observations: AsyncMutex::new(BTreeMap::new()),
            download_dir: provider.root().join("downloads/default"),
            download_sandbox_dir: None,
            downloads: AsyncMutex::new(BTreeMap::new()),
            known_download_files: AsyncMutex::new(BTreeMap::new()),
            pending_download_notices: AsyncMutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        provider.state().sessions.insert(session_id, session);
        (provider, protocol, session_id)
    }

    fn action_request(
        session_id: EntityId,
        observation_id: String,
        lease_token: EntityId,
    ) -> ActionRequest {
        ActionRequest {
            session_id,
            tab_id: None,
            observation_id,
            lease_token,
            actions: vec![
                PageAction::WaitFor {
                    selector: "#ready".into(),
                    timeout_ms: Some(2_000),
                },
                PageAction::Press {
                    key: "Enter".into(),
                    modifiers: vec![],
                },
                PageAction::Type {
                    text: "hello".into(),
                },
            ],
        }
    }

    /// A human takeover lands while the first action is still waiting. The
    /// real human-input observer moves the epoch and revokes the lease, so
    /// every later action must be refused and must never reach the page.
    #[tokio::test]
    async fn takeover_during_a_running_action_refuses_the_rest_of_the_batch() {
        let (provider, protocol, session_id) = test_provider(false);
        let caller = EntityId::new();
        let facts = provider
            .control(
                ControlRequest {
                    session_id,
                    op: ControlOp::Acquire,
                    role: None,
                    lease_token: None,
                },
                caller,
            )
            .await
            .unwrap();
        let observation = provider
            .observe(session_id, None, ObserveOptions::default())
            .await
            .unwrap();

        let acting = Arc::clone(&provider);
        let request = action_request(
            session_id,
            observation.observation_id,
            facts.lease_token.unwrap(),
        );
        let batch = tokio::spawn(async move { acting.act(request, caller).await });
        // Deterministic rendezvous: the first wait_for poll was dispatched
        // and the action keeps waiting for its bounded deadline, so the
        // takeover provably lands while the batch is mid-run.
        protocol.wait_started.notified().await;
        // The real observer path: same display domain, synchronous epoch
        // move plus the leased-agent revocation it schedules.
        HumanInputObserver::on_human_input(provider.as_ref(), "test-domain");

        let report = batch.await.unwrap().unwrap();
        assert_eq!(report.receipts.len(), 3);
        assert_eq!(report.receipts[0].kind, "wait_for");
        assert_eq!(report.receipts[0].transport, "acked");
        assert_eq!(report.receipts[1].kind, "press");
        assert_eq!(report.receipts[1].transport, "refused");
        assert_eq!(report.receipts[1].effect, "none");
        assert!(
            report.receipts[1]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("control"))
        );
        assert_eq!(report.receipts[2].kind, "type");
        assert_eq!(report.receipts[2].transport, "refused");
        // Nothing reached the human-controlled page after the takeover.
        assert!(protocol.pressed.lock().unwrap().is_empty());
        assert!(protocol.typed.lock().unwrap().is_empty());
        assert_eq!(report.controller_epoch, 2);
        // The wait missed and the rest was never sent: a known outcome.
        assert_eq!(report.effect, "none");
    }

    /// Without a takeover the batch is unchanged: every action dispatches in
    /// order and the report carries no refusal.
    #[tokio::test]
    async fn batch_without_takeover_runs_every_action() {
        let (provider, protocol, session_id) = test_provider(true);
        let caller = EntityId::new();
        let facts = provider
            .control(
                ControlRequest {
                    session_id,
                    op: ControlOp::Acquire,
                    role: None,
                    lease_token: None,
                },
                caller,
            )
            .await
            .unwrap();
        let observation = provider
            .observe(session_id, None, ObserveOptions::default())
            .await
            .unwrap();
        let request = action_request(
            session_id,
            observation.observation_id,
            facts.lease_token.unwrap(),
        );
        let report = provider.act(request, caller).await.unwrap();

        assert_eq!(report.receipts.len(), 3);
        assert!(
            report
                .receipts
                .iter()
                .all(|receipt| receipt.transport == "acked")
        );
        assert_eq!(report.receipts[0].effect, "complete");
        // An acknowledged key press settles; its receipt keeps what is unproven.
        assert_eq!(report.receipts[1].effect, "partial");
        assert!(report.receipts[1].detail.as_deref().is_some_and(|detail| detail.contains("not verified")));
        assert_eq!(report.effect, "partial");
        assert_eq!(protocol.pressed.lock().unwrap().clone(), vec!["Enter"]);
        assert_eq!(protocol.typed.lock().unwrap().clone(), vec!["hello"]);
        assert_eq!(report.controller_epoch, 1);
    }

    #[tokio::test]
    async fn browser_closed_loop_input_screenshots_downloads_and_persistent_profiles() {
        use crate::browser::handlers::{
            BrowserActionHandler, BrowserPageHandler, BrowserSessionHandler,
        };
        use crate::browser::protocol::DownloadEvent;
        use shenko_kernel::task::NativeTaskHandler;

        struct FullProtocol {
            events: StdMutex<Vec<String>>,
            downloads: StdMutex<Vec<DownloadEvent>>,
        }
        #[async_trait::async_trait]
        impl BrowserProtocol for FullProtocol {
            fn kind(&self) -> &'static str { "test" }
            fn endpoint(&self) -> String { "test://full".into() }
            fn product(&self) -> String { "fixture".into() }
            async fn create_tab(&self) -> Result<TabHandle> { Ok(TabHandle { id: "tab-1".into() }) }
            async fn list_tabs(&self) -> Result<Vec<TabInfo>> {
                Ok(vec![TabInfo { tab_id: "tab-1".into(), url: "https://example.test/".into(), title: "Demo".into(), group: String::new() }])
            }
            async fn close_tab(&self, _tab: &TabHandle) -> Result<()> { Ok(()) }
            async fn navigate(&self, _tab: &TabHandle, url: &str) -> Result<NavOutcome> {
                self.events.lock().unwrap().push(format!("navigate:{url}"));
                Ok(NavOutcome { url: url.into(), loader: None, error_text: None, ready_state: Some("complete".into()) })
            }
            async fn evaluate_json(&self, _tab: &TabHandle, script: &str) -> Result<Value> {
                if script.contains("MAX_TARGETS = 256") || script == super::super::scripts::PAGE_STATE_SCRIPT {
                    return Ok(serde_json::json!({
                        "url": "https://example.test/",
                        "title": "Demo",
                        "readyState": "complete",
                        "text": "hello world",
                        "textTruncated": false,
                        "viewport": {"width": 1280, "height": 720, "deviceScaleFactor": 1.0},
                        "links": [{"role": "link", "name": "Docs", "selector": "a#docs", "href": "/docs", "visible": true, "rect": [10.4, 20.6, 80.2, 24.0]}],
                        "inputs": [],
                        "buttons": []
                    }));
                }
                if script.contains("scrollIntoView") && script.contains("rect.width / 2") {
                    return Ok(serde_json::json!({"found": true, "tag": "a", "x": 50.5, "y": 32.6}));
                }
                Ok(serde_json::json!({"found": true, "tag": "button"}))
            }
            async fn screenshot(&self, _tab: &TabHandle) -> Result<Vec<u8>> {
                Ok(b"\x89PNG\r\n\x1a\nfake-png".to_vec())
            }
            async fn ax_nodes(&self, _tab: &TabHandle) -> Result<Option<Vec<AxNode>>> { Ok(None) }
            async fn cookies(&self) -> Result<Vec<Cookie>> { Ok(vec![]) }
            async fn set_cookies(&self, _cookies: &[Cookie]) -> Result<()> { Ok(()) }
            async fn insert_text(&self, _tab: &TabHandle, _text: &str) -> Result<()> { Ok(()) }
            async fn press_key(&self, _tab: &TabHandle, key: &str, modifiers: &[KeyModifier]) -> Result<()> {
                self.events.lock().unwrap().push(format!("press:{key}:{modifiers:?}"));
                Ok(())
            }
            async fn click_at(&self, _tab: &TabHandle, x: f64, y: f64, button: MouseButton, count: u32) -> Result<()> {
                self.events.lock().unwrap().push(format!("click_at:{x},{y}:{}:{count}", button.cdp_name()));
                Ok(())
            }
            async fn hover(&self, _tab: &TabHandle, x: f64, y: f64) -> Result<()> {
                self.events.lock().unwrap().push(format!("hover:{x},{y}"));
                Ok(())
            }
            async fn drag(&self, _tab: &TabHandle, fx: f64, fy: f64, tx: f64, ty: f64) -> Result<()> {
                self.events.lock().unwrap().push(format!("drag:{fx},{fy}->{tx},{ty}"));
                Ok(())
            }
            async fn scroll(&self, _tab: &TabHandle, dx: f64, dy: f64, x: f64, y: f64) -> Result<()> {
                self.events.lock().unwrap().push(format!("scroll:{dx},{dy}@{x},{y}"));
                Ok(())
            }
            fn take_download_events(&self) -> Vec<DownloadEvent> {
                std::mem::take(&mut *self.downloads.lock().unwrap())
            }
            async fn close_browser(&self) {}
            async fn shutdown(&self) {}
        }

        let dir = std::env::temp_dir().join(format!("shenko-browser-loop-{}", EntityId::new()));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap());
        let provider = Arc::new(
            BrowserProvider::new(Arc::clone(&store), dir.join("browser")).with_home_dir(home.clone()),
        );

        // Verify tool definition versions bumped to v2 (#709).
        assert_eq!(BrowserSessionHandler::new(Arc::clone(&provider)).descriptor().unwrap().definition_version, 2);
        assert_eq!(BrowserPageHandler::new(Arc::clone(&provider)).descriptor().unwrap().definition_version, 2);
        assert_eq!(BrowserActionHandler::new(Arc::clone(&provider)).descriptor().unwrap().definition_version, 2);

        // Create persistent profile + verify survival across provider restart (kept outside /home).
        let created = provider.create_identity("work", EngineFamily::Firefox).unwrap();
        assert!(!PathBuf::from(&created.directory).starts_with(&home));
        std::fs::write(PathBuf::from(&created.directory).join("cookies.sqlite"), b"cookie-db").unwrap();
        let reopened = BrowserProvider::new(Arc::clone(&store), dir.join("browser")).with_home_dir(home.clone());
        let listed = reopened.list_identities();
        assert!(listed.iter().any(|id| id.profile_id == "work" && id.engine_family == "firefox"), "{listed:?}");
        assert_eq!(std::fs::read(PathBuf::from(&created.directory).join("cookies.sqlite")).unwrap(), b"cookie-db");

        // Attach a live session with managed downloads directory under /home/.browser/downloads/default.
        let dl_dir = home.join(".browser/downloads/default");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let protocol = Arc::new(FullProtocol { events: StdMutex::new(vec![]), downloads: StdMutex::new(vec![]) });
        let session_id = EntityId::new();
        let mut tabs = BTreeMap::new();
        tabs.insert("tab-1".to_string(), crate::browser::TabEntry {
            handle: TabHandle { id: "tab-1".into() },
            group: "default".into(),
            url: "https://example.test/".into(),
            title: "Demo".into(),
            revision: 1,
            opened: 0,
        });
        let ephem_path = dir.join("browser/ephemeral/temp-test");
        std::fs::create_dir_all(&ephem_path).unwrap();
        let session = Arc::new(BrowserSession {
            session_id,
            profile_id: "default".into(),
            ephemeral: false,
            ephemeral_dir: StdMutex::new(None),
            run_id: "run-full".into(),
            engine: EngineSpec {
                path: PathBuf::from("/fixture/browser"),
                name: "fixture".into(),
                family: EngineFamily::Chromium,
                version: "1".into(),
                env: BTreeMap::new(),
            },
            mode_requested: "headless".into(),
            mode_effective: SessionMode::Headless,
            mode_degradation: None,
            display: None,
            domain_id: None,
            endpoint: "test://full".into(),
            product: "fixture".into(),
            protocol: protocol.clone(),
            process: AsyncMutex::new(None),
            writer: StdMutex::new(None),
            display_handle: AsyncMutex::new(None),
            epoch: AtomicU64::new(1),
            lease: AsyncMutex::new(None),
            tabs: AsyncMutex::new(tabs),
            observations: AsyncMutex::new(BTreeMap::new()),
            download_dir: dl_dir.clone(),
            download_sandbox_dir: Some("/home/.browser/downloads/default".into()),
            downloads: AsyncMutex::new(BTreeMap::new()),
            known_download_files: AsyncMutex::new(BTreeMap::new()),
            pending_download_notices: AsyncMutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        provider.state().sessions.insert(session_id, session);

        // 1. Screenshot observe -> CAS object + sandbox_path + viewport + target rect.
        let obs = provider
            .observe(session_id, None, ObserveOptions { screenshot: true, accessibility: false, save_to: Some("/home/shots/view.png".into()) })
            .await
            .unwrap();
        assert_eq!(obs.screenshot_sandbox_path.as_deref(), Some("/home/shots/view.png"));
        assert!(obs.screenshot_object.is_some());
        assert_eq!(std::fs::read(home.join("shots/view.png")).unwrap(), b"\x89PNG\r\n\x1a\nfake-png");
        let page_view = Value::Object(crate::browser::view::page(&obs, 0, crate::browser::view::RESULT_BYTES));
        assert_eq!(page_view["viewport"]["width"], 1280);
        assert_eq!(page_view["viewport"]["height"], 720);
        assert_eq!(page_view["usable_targets"][0]["rect"], serde_json::json!({"x": 10, "y": 21, "w": 80, "h": 24}));
        assert_eq!(page_view["sandbox_path"], "/home/shots/view.png");
        assert_eq!(page_view["images"].as_array().unwrap().len(), 1);

        // 2. Real mouse/keyboard actions + screenshot action.
        let caller = EntityId::new();
        let lease = provider
            .control(ControlRequest { session_id, op: ControlOp::Acquire, role: None, lease_token: None }, caller)
            .await
            .unwrap()
            .lease_token
            .unwrap();
        let report = provider
            .act(ActionRequest {
                session_id,
                tab_id: None,
                observation_id: obs.observation_id,
                lease_token: lease,
                actions: vec![
                    PageAction::ClickAt { x: 100.0, y: 200.0, button: MouseButton::Right, count: 2 },
                    PageAction::Hover { selector: Some("a#docs".into()), x: None, y: None },
                    PageAction::Drag { from_x: 10.0, from_y: 20.0, to_x: 90.0, to_y: 120.0 },
                    PageAction::Scroll { dx: 15.0, dy: 300.0, x: Some(400.0), y: Some(300.0) },
                    PageAction::Press { key: "a".into(), modifiers: vec![KeyModifier::Control] },
                    PageAction::Screenshot { save_to: Some("/home/shots/act.png".into()) },
                ],
            }, caller)
            .await
            .unwrap();
        assert_eq!(report.receipts.len(), 6);
        assert_eq!(report.receipts[5].sandbox_path.as_deref(), Some("/home/shots/act.png"));
        assert!(report.receipts[5].screenshot_object.is_some());
        let report_view = crate::browser::view::report(&report);
        assert_eq!(report_view["images"].as_array().unwrap().len(), 1);
        let events = protocol.events.lock().unwrap().clone();
        assert_eq!(events, vec![
            "click_at:100,200:right:2",
            "hover:50.5,32.6",
            "drag:10,20->90,120",
            "scroll:15,300@400,300",
            "press:a:[Control]",
        ]);

        // 3. Managed download sealing (protocol event + disk fallback) and observe notices.
        std::fs::write(dl_dir.join("report.csv"), b"a,b\n1,2\n").unwrap();
        protocol.downloads.lock().unwrap().push(DownloadEvent {
            download_id: "dl-1".into(),
            url: Some("https://example.test/report.csv".into()),
            suggested_filename: Some("report.csv".into()),
            file_path: Some(dl_dir.join("report.csv")),
            bytes: Some(8),
            status: "completed".into(),
        });
        std::fs::write(dl_dir.join("extra.txt"), b"hello").unwrap();
        let obs2 = provider.observe(session_id, None, ObserveOptions::default()).await.unwrap();
        assert!(obs2.notices.iter().any(|n| n.contains("report.csv") && n.contains("/home/.browser/downloads/default/report.csv")), "{:?}", obs2.notices);
        assert!(obs2.notices.iter().any(|n| n.contains("extra.txt") && n.contains("blake3:")), "{:?}", obs2.notices);
        let (dl_sandbox_dir, listed_dl) = provider.list_downloads(session_id).await.unwrap();
        assert_eq!(dl_sandbox_dir.as_deref(), Some("/home/.browser/downloads/default"));
        assert_eq!(listed_dl.len(), 2);
        assert!(listed_dl.iter().all(|d| d.status == "completed" && d.digest.is_some() && d.sandbox_path.is_some()));

        // 4. Ephemeral guard cleans up temporary directory on drop/close.
        let guard = crate::browser::EphemeralDir(ephem_path.clone());
        assert!(ephem_path.exists());
        drop(guard);
        assert!(!ephem_path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

