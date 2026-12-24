//! Live browser sessions: open, close, observe.
//!
//! A session is one real browser process bound to one real protocol client
//! and one persistent profile. Sessions are independent: a failure in one
//! profile never blocks another profile's work, and there is no global
//! browser lock — only the per-profile single-writer rule.
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::time::Duration;
use serde_json::Value;
use shenko_types::ids::EntityId;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::desktop::HumanInputObserver;
use super::engine::{self, Discovery, EngineChoice, EngineFamily, EngineSpec, SessionMode};
use super::protocol::{
    FaultStage, LOAD_TIMEOUT, NavOutcome, PageTarget, RestoreCoverage, TabHandle, Viewport, fault, fault_stage,
};
use super::view::clip;
use super::{
    BrowserProvider, BrowserSession, ControllerRole, ObserveOptions, RequestedMode,
    Observation, SessionFacts, SessionRequest, TabEntry, TabFacts, WriterFacts, digest_hex, now_rfc3339,
    redact_endpoint, writer_facts, MAX_NAME, MAX_URL, OBSERVATION_VALIDITY_MS,
};

impl HumanInputObserver for BrowserProvider {
    /// A human took over a live display domain. Every browser session bound
    /// to that domain loses its agent lease and bumps the input epoch, so the
    /// next agent act must be taken over explicitly instead of silently
    /// continuing the human's session.
    fn on_human_input(&self, domain_id: &str) {
        let sessions: Vec<Arc<BrowserSession>> = self
            .state()
            .sessions
            .values()
            .filter(|session| session.domain_id.as_deref() == Some(domain_id))
            .cloned()
            .collect();
        for session in sessions {
            session.epoch.fetch_add(1, Ordering::Relaxed);
            let session = Arc::clone(&session);
            tokio::spawn(async move {
                let mut lease = session.lease.lock().await;
                if lease.as_ref().is_some_and(|lease| lease.role == ControllerRole::Agent) {
                    *lease = None;
                }
            });
        }
    }
}

/// The default persistent identity name.
pub const DEFAULT_PROFILE: &str = "default";
const DEFAULT_GROUP: &str = "default";
/// The group of tabs that a page, the browser itself or a human opened.
const ADOPTED_GROUP: &str = "opened-elsewhere";
pub(super) const BLANK: &str = "about:blank";
/// How long a browser may take to exit by itself.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(8);

impl BrowserProvider {
    /// Open a real browser session against a persistent identity.
    pub async fn open_session(
        &self,
        request: SessionRequest,
        caller: EntityId,
        node: &str,
    ) -> Result<SessionFacts> {
        let profile_id = request
            .profile_id
            .clone()
            .unwrap_or_else(|| DEFAULT_PROFILE.to_string());
        Self::validate_profile_id(&profile_id)?;
        let group = request.group.unwrap_or_else(|| DEFAULT_GROUP.into());
        ensure!(group.len() <= MAX_NAME, "group name is too long");
        let url = request.url.unwrap_or_else(|| BLANK.into());
        ensure!(url.len() <= MAX_URL, "url is too long");

        let choice = EngineChoice::resolve(request.engine.as_deref());
        let supplied = match &self.engine_files {
            Some(files) => files().context("list the engines of browser plugins")?,
            None => vec![],
        };
        let found = engine::discover(&choice, &supplied)
            .await
            .context("find a browser engine")?;
        ensure!(
            !found.engines.is_empty(),
            "no {}browser engine was found on this node: no enabled plugin supplies one, and no chromium/chrome \
             or firefox/camoucat is installed in the pinned system and PATH locations{}",
            match &choice {
                EngineChoice::Family(family) => format!("{} ", family.as_str()),
                _ => String::new(),
            },
            found.notes.iter().map(|note| format!("; {note}")).collect::<String>()
        );
        let engine = self.select_engine(&found, &profile_id, &choice)?;

        // The persistent identity is created before the browser starts, so the
        // profile directory is real and the writer lock has a subject.
        self.create_identity(&profile_id, engine.family)?;
        let directory = self.profile_dir(&profile_id);

        let requested_mode = request.mode.unwrap_or_default();
        let (mode, display_handle, degradation) = match requested_mode {
            RequestedMode::Headless => (SessionMode::Headless, None, None),
            RequestedMode::VirtualHeaded => {
                let display = engine::acquire_display()
                    .await
                    .context("virtual-headed mode was requested but unavailable")?;
                (SessionMode::VirtualHeaded, Some(display), None)
            }
            RequestedMode::Auto => match engine::acquire_display().await {
                Ok(display) => (SessionMode::VirtualHeaded, Some(display), None),
                Err(error) => (
                    SessionMode::Headless,
                    None,
                    Some(format!(
                        "virtual-headed was the default but this node has no display capability, \
                         so the session runs truly headless: {error}"
                    )),
                ),
            },
        };

        let session_id = EntityId::new();
        let writer = self.acquire_writer(&profile_id, caller, node, session_id)?;
        let record = writer.record.clone();
        // A browser that did not come up has loaded no page.
        let launched = engine::launch(&engine, &directory, mode, display_handle.as_ref())
            .await
            .map_err(|error| fault(FaultStage::NotSent, format!("{error:#}")))?;

        // A failure from here on drops the session: its process is killed, its
        // display stops and the profile's write ownership is given back.
        let session = Arc::new(BrowserSession {
            session_id,
            profile_id: profile_id.clone(),
            run_id: digest_hex(session_id.to_string().as_bytes()),
            engine,
            mode_requested: requested_mode.as_str().into(),
            mode_effective: mode,
            mode_degradation: degradation,
            display: display_handle.as_ref().map(|display| display.display.clone()),
            domain_id: display_handle.as_ref().and_then(|display| display.domain_id.clone()),
            endpoint: redact_endpoint(&launched.endpoint),
            product: launched.product,
            protocol: launched.protocol,
            process: super::AsyncMutex::new(launched.process),
            writer: std::sync::Mutex::new(Some(writer)),
            display_handle: super::AsyncMutex::new(display_handle),
            epoch: std::sync::atomic::AtomicU64::new(1),
            lease: super::AsyncMutex::new(None),
            tabs: super::AsyncMutex::new(BTreeMap::new()),
            observations: super::AsyncMutex::new(BTreeMap::new()),
            closed: std::sync::atomic::AtomicBool::new(false),
        });
        let (_, navigation) = self
            .open_tab(&session, &url, group)
            .await
            .context("open the first browser tab")?;
        {
            let mut state = self.state();
            state.sessions.insert(session_id, Arc::clone(&session));
            if let Some(identity) = state.identities.get_mut(&profile_id) {
                identity.writer = Some(record);
            }
        }
        let mut facts = self.session_facts(&session).await?;
        facts.notes.extend(found.notes);
        if let Some(error) = navigation.and_then(|outcome| outcome.error_text) {
            facts.notes.push(format!("the session is open, but {url} did not load: {error}"));
        }
        Ok(facts)
    }

    fn select_engine(
        &self,
        found: &Discovery,
        profile_id: &str,
        choice: &EngineChoice,
    ) -> Result<EngineSpec> {
        // Without a preference a profile keeps its engine family: another
        // family cannot read the logins in it.
        let family = match choice {
            EngineChoice::Any => self.recorded_family(profile_id),
            _ => None,
        };
        let Some(family) = family else { return Ok(found.engines[0].clone()) };
        if let Some(engine) = found.engines.iter().find(|engine| engine.family == family) {
            return Ok(engine.clone());
        }
        ensure!(
            !self.profile_has_data(profile_id),
            "profile {profile_id} belongs to the {} browser family and no such engine is available now{}; use another \
             profile_id, or name an engine to open this profile without the logins it has",
            family.as_str(),
            found.notes.iter().map(|note| format!("; {note}")).collect::<String>()
        );
        Ok(found.engines[0].clone())
    }

    /// The engine family of an existing identity, also of one that an earlier
    /// run of this provider created.
    pub(super) fn recorded_family(&self, profile_id: &str) -> Option<EngineFamily> {
        if let Some(identity) = self.state().identities.get(profile_id) {
            return Some(identity.family);
        }
        let record: Value = serde_json::from_slice(&std::fs::read(self.identity_meta_path(profile_id)).ok()?).ok()?;
        serde_json::from_value(record["engine_family"].clone()).ok()
    }

    /// Whether a browser has already written to this profile.
    pub(super) fn profile_has_data(&self, profile_id: &str) -> bool {
        std::fs::read_dir(self.profile_dir(profile_id)).is_ok_and(|mut entries| entries.next().is_some())
    }

    /// Close a live session: the browser is asked to exit and killed when it
    /// does not, the virtual display is released and the profile's single
    /// write ownership is given back.
    pub async fn close_session(&self, session_id: EntityId) -> Result<SessionFacts> {
        let session = self.session(session_id)?;
        let mut facts = self.session_facts(&session).await?;
        session.closed.store(true, Ordering::Relaxed);
        match session.process.lock().await.take() {
            Some(mut child) => {
                // The browser writes recent cookies while it exits.
                let exit = async {
                    session.protocol.close_browser().await;
                    child.wait().await
                };
                if tokio::time::timeout(CLOSE_TIMEOUT, exit).await.is_err() {
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(CLOSE_TIMEOUT, child.wait()).await;
                    facts.notes.push(format!(
                        "the browser did not exit within {}s and was killed; its most recent profile changes may be lost",
                        CLOSE_TIMEOUT.as_secs()
                    ));
                }
            }
            None => facts.notes.push(
                "this session had joined a browser that was already running; that browser was left running".into(),
            ),
        }
        session.protocol.shutdown().await;
        *session.display_handle.lock().await = None;
        {
            let mut state = self.state();
            state.sessions.remove(&session_id);
            if let Some(identity) = state.identities.get_mut(&session.profile_id) {
                if identity
                    .writer
                    .as_ref()
                    .is_some_and(|writer| writer.session_id == session_id)
                {
                    identity.writer = None;
                }
            }
        }
        *session.writer.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        Ok(facts)
    }

    /// Every live session of this provider.
    pub async fn list_sessions(&self) -> Result<Vec<SessionFacts>> {
        let sessions: Vec<Arc<BrowserSession>> = {
            let state = self.state();
            state.sessions.values().cloned().collect()
        };
        let mut facts = Vec::with_capacity(sessions.len());
        for session in sessions {
            facts.push(self.session_facts(&session).await?);
        }
        Ok(facts)
    }

    pub(super) fn session(&self, session_id: EntityId) -> Result<Arc<BrowserSession>> {
        let state = self.state();
        let session = state
            .sessions
            .get(&session_id)
            .cloned()
            .ok_or_else(|| anyhow!("browser session {session_id} is not live in this process"))?;
        if session.closed.load(Ordering::Relaxed) {
            bail!("browser session {session_id} is closed");
        }
        Ok(session)
    }

    pub(super) async fn session_facts(&self, session: &Arc<BrowserSession>) -> Result<SessionFacts> {
        let tab_facts = self.tab_facts(session).await;
        let writer = {
            let state = self.state();
            state
                .identities
                .get(&session.profile_id)
                .and_then(|identity| identity.writer.as_ref().map(writer_facts))
        };
        Ok(SessionFacts {
            session_id: session.session_id,
            profile_id: session.profile_id.clone(),
            run_id: session.run_id.clone(),
            engine_name: session.engine.name.clone(),
            engine_version: session.engine.version.clone(),
            engine_path: session.engine.path.to_string_lossy().to_string(),
            engine_family: session.engine.family.as_str().into(),
            protocol: session.protocol.kind().to_string(),
            product: session.product.clone(),
            mode_requested: session.mode_requested.clone(),
            mode_effective: session.mode_effective.as_str().to_string(),
            mode_degradation: session.mode_degradation.clone(),
            display: session.display.clone(),
            display_domain_id: session.domain_id.clone(),
            endpoint: session.endpoint.clone(),
            tabs: tab_facts,
            controller_epoch: session.epoch.load(Ordering::Relaxed),
            restore: RestoreCoverage::default(),
            opened_at: now_rfc3339(),
            writer_owner: writer.unwrap_or(WriterFacts {
                instance: EntityId::nil(),
                node: String::new(),
                pid: 0,
                acquired_at: String::new(),
            }),
            notes: vec![],
        })
    }

    // ------------------------------------------------------------------
    // Tabs
    // ------------------------------------------------------------------

    /// The session's tabs, oldest first.
    pub(super) async fn tab_facts(&self, session: &BrowserSession) -> Vec<TabFacts> {
        let tabs = session.tabs.lock().await;
        let mut tabs: Vec<&TabEntry> = tabs.values().collect();
        tabs.sort_by_key(|tab| tab.opened);
        tabs.into_iter()
            .map(|tab| TabFacts {
                tab_id: tab.handle.id.clone(),
                group: tab.group.clone(),
                url: clip(&tab.url, 500),
                title: clip(&tab.title, 200),
                revision: tab.revision,
            })
            .collect()
    }

    /// Bring the tab table in line with the engine: tabs opened by a page or
    /// a human join it, closed ones leave it. The table stays locked while the
    /// engine answers, so a tab that is just being opened is not dropped.
    pub(super) async fn sync_tabs(&self, session: &BrowserSession) -> Result<()> {
        let mut tabs = session.tabs.lock().await;
        // Listing changes nothing, so its failure never stands for the command
        // that was to follow.
        let live = session.protocol.list_tabs().await.map_err(|error| {
            fault(FaultStage::NotSent, format!("the browser did not list its open tabs: {error:#}"))
        })?;
        tabs.retain(|id, _| live.iter().any(|tab| tab.tab_id == *id));
        for tab in live {
            let opened = next_position(&tabs);
            let entry = tabs.entry(tab.tab_id.clone()).or_insert_with(|| TabEntry {
                handle: TabHandle { id: tab.tab_id },
                group: ADOPTED_GROUP.into(),
                url: String::new(),
                title: String::new(),
                revision: 1,
                opened,
            });
            // An engine that lists no titles leaves the one the page reported.
            if !tab.title.is_empty() || entry.url != tab.url {
                entry.title = tab.title;
            }
            entry.url = tab.url;
        }
        session.observations.lock().await.retain(|id, _| tabs.contains_key(id));
        Ok(())
    }

    /// Open a tab of this session and load `url` in it. A page that does not
    /// load leaves a usable tab and its reason in the outcome.
    pub(super) async fn open_tab(
        &self,
        session: &BrowserSession,
        url: &str,
        group: String,
    ) -> Result<(TabHandle, Option<NavOutcome>)> {
        let handle = {
            let mut tabs = session.tabs.lock().await;
            let handle = session.protocol.create_tab().await?;
            let opened = next_position(&tabs);
            tabs.insert(
                handle.id.clone(),
                TabEntry {
                    handle: handle.clone(),
                    group,
                    url: BLANK.into(),
                    title: String::new(),
                    revision: 1,
                    opened,
                },
            );
            handle
        };
        let navigation = match url {
            BLANK => None,
            url => Some(self.navigate(session, &handle, url).await?),
        };
        Ok((handle, navigation))
    }

    /// Navigate one tab and wait a bounded time for the page to load. The
    /// outcome names the address and the load state the page itself reports.
    pub(super) async fn navigate(
        &self,
        session: &BrowserSession,
        tab: &TabHandle,
        url: &str,
    ) -> Result<NavOutcome> {
        let mut outcome = session.protocol.navigate(tab, url).await?;
        if outcome.error_text.is_none()
            && let Some(state) =
                session.protocol.wait_loaded(tab, outcome.loader.as_deref(), LOAD_TIMEOUT).await
        {
            if let Some(entry) = session.tabs.lock().await.get_mut(&tab.id) {
                entry.url.clone_from(&state.url);
                entry.title = state.title;
            }
            outcome.url = state.url;
            outcome.ready_state = Some(state.ready_state);
        }
        Ok(outcome)
    }

    /// Close one tab and wait until the engine no longer lists it. Returns
    /// whether it is gone.
    pub(super) async fn close_tab(&self, session: &Arc<BrowserSession>, tab_id: &str) -> Result<bool> {
        let tab = self.resolve_tab(session, Some(tab_id)).await?.handle;
        session.protocol.close_tab(&tab).await?;
        for _ in 0..40 {
            match self.sync_tabs(session).await {
                Ok(()) if session.tabs.lock().await.contains_key(tab_id) => {}
                Ok(()) => return Ok(true),
                // A browser may exit with its last tab. Any other failure to
                // list leaves the accepted close unconfirmed.
                Err(_) => {
                    let gone = session.protocol.list_tabs().await.err();
                    return Ok(gone.is_some_and(|error| fault_stage(&error) == Some(FaultStage::NotSent)));
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(false)
    }

    // ------------------------------------------------------------------
    // Observation
    // ------------------------------------------------------------------

    /// Take a fresh observation of one page. The observation is
    /// content-bound: its id is the digest of its own content.
    pub async fn observe(
        &self,
        session_id: EntityId,
        tab_id: Option<&str>,
        options: ObserveOptions,
    ) -> Result<Observation> {
        let session = self.session(session_id)?;
        let tab = self.resolve_tab(&session, tab_id).await?;
        let mut observation = self.observe_tab(&session, &tab.handle, &options).await?;
        observation.notices = session.protocol.take_notices();
        let mut tabs = session.tabs.lock().await;
        if let Some(entry) = tabs.get_mut(&tab.handle.id) {
            entry.url = observation.url.clone();
            entry.title = observation.title.clone();
            entry.revision += 1;
        }
        drop(tabs);
        session
            .observations
            .lock()
            .await
            .insert(tab.handle.id.clone(), observation.clone());
        Ok(observation)
    }

    pub(super) async fn resolve_tab(
        &self,
        session: &Arc<BrowserSession>,
        tab_id: Option<&str>,
    ) -> Result<TabEntry> {
        self.sync_tabs(session).await?;
        let tabs = session.tabs.lock().await;
        match tab_id {
            Some(tab_id) => tabs
                .get(tab_id)
                .cloned()
                .ok_or_else(|| {
                    anyhow!(
                        "tab {tab_id} is not open in this browser session; open tabs: {}",
                        tabs.keys().map(String::as_str).collect::<Vec<_>>().join(", ")
                    )
                }),
            None => tabs
                .values()
                .min_by_key(|tab| tab.opened)
                .cloned()
                .ok_or_else(|| anyhow!("this browser session has no open tab")),
        }
    }

    /// Observe one tab through the real protocol client.
    pub(super) async fn observe_tab(
        &self,
        session: &Arc<BrowserSession>,
        tab: &TabHandle,
        options: &ObserveOptions,
    ) -> Result<Observation> {
        let raw = session
            .protocol
            .evaluate_json(tab, &super::scripts::snapshot_script())
            .await
            .context("read the page snapshot")?;
        let url = string_field(&raw, "url");
        let title = string_field(&raw, "title");
        let ready_state = string_field(&raw, "readyState");
        let text = string_field(&raw, "text");
        let text_truncated = raw
            .get("textTruncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let viewport = raw
            .get("viewport")
            .map(|viewport| Viewport {
                width: viewport
                    .get("width")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32,
                height: viewport
                    .get("height")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32,
                device_scale_factor: viewport
                    .get("deviceScaleFactor")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0),
            })
            .unwrap_or(Viewport {
                width: 0,
                height: 0,
                device_scale_factor: 1.0,
            });
        let links = targets(&raw, "links");
        let inputs = targets(&raw, "inputs");
        let buttons = targets(&raw, "buttons");

        let mut ax_nodes = None;
        let mut ax_available = false;
        let mut ax_note = None;
        if options.accessibility {
            match session.protocol.ax_nodes(tab).await {
                Ok(Some(nodes)) => {
                    ax_available = true;
                    ax_nodes = Some(nodes);
                }
                Ok(None) => {
                    ax_note = Some(
                        "this engine exposes no accessibility tree through its protocol \
                         (CDP does, BiDi does not in this adapter)"
                            .into(),
                    );
                }
                Err(error) => {
                    ax_note = Some(format!("accessibility tree unavailable: {error}"));
                }
            }
        } else {
            ax_note = Some("accessibility tree was not requested for this observation".into());
        }

        let mut screenshot_digest = None;
        let mut screenshot_note = None;
        if options.screenshot {
            match session.protocol.screenshot(tab).await {
                Ok(bytes) => {
                    let sealed = self.store.cas.seal_object(
                        &bytes,
                        "image/png",
                        "browser-effects",
                        "browser-screenshot",
                        1,
                    );
                    match sealed {
                        Ok(sealed) => {
                            screenshot_digest = Some(sealed.object.digest.to_string());
                        }
                        Err(error) => {
                            self.store.close_external_writer();
                            return Err(error.into());
                        }
                    }
                }
                Err(error) => {
                    screenshot_note = Some(format!("the screenshot could not be taken: {error:#}"));
                }
            }
        }

        let identity_digest = digest_hex(
            format!("{url}\n{title}\n{ready_state}\n{}", structure_digest(&raw)).as_bytes(),
        );
        let content_digest = digest_hex(
            format!("{url}\n{title}\n{ready_state}\n{text}\n{}", structure_digest(&raw)).as_bytes(),
        );
        let revision = {
            let tabs = session.tabs.lock().await;
            tabs.get(&tab.id).map(|entry| entry.revision).unwrap_or(0)
        };
        let observation = Observation {
            observation_id: String::new(),
            session_id: session.session_id,
            profile_id: session.profile_id.clone(),
            tab_id: tab.id.clone(),
            group: session
                .tabs
                .lock()
                .await
                .get(&tab.id)
                .map(|entry| entry.group.clone())
                .unwrap_or_default(),
            url,
            title,
            ready_state,
            revision,
            captured_at: now_rfc3339(),
            viewport,
            text,
            text_truncated,
            links,
            inputs,
            buttons,
            ax_nodes,
            ax_available,
            ax_requested: options.accessibility,
            ax_note,
            content_digest,
            identity_digest,
            controller_epoch: session.epoch.load(Ordering::Relaxed),
            valid_for_ms: OBSERVATION_VALIDITY_MS,
            screenshot_digest,
            screenshot_note,
            notices: vec![],
            restore: RestoreCoverage::default(),
        };
        let observation_id = digest_hex(
            serde_json::to_vec(&serde_json::json!({
                "session": observation.session_id.to_string(),
                "tab": &observation.tab_id,
                "url": &observation.url,
                "title": &observation.title,
                "content": &observation.content_digest,
                "identity": &observation.identity_digest,
                "epoch": observation.controller_epoch,
            }))
            .unwrap_or_default()
            .as_slice(),
        );
        Ok(Observation {
            observation_id,
            ..observation
        })
    }
}

fn next_position(tabs: &BTreeMap<String, TabEntry>) -> u64 {
    tabs.values().map(|tab| tab.opened).max().map_or(0, |last| last + 1)
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn targets(raw: &Value, key: &str) -> Vec<PageTarget> {
    raw.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .take(super::protocol::MAX_TARGETS)
                .filter_map(|item| {
                    Some(PageTarget {
                        role: item.get("role")?.as_str()?.to_string(),
                        name: item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        selector: item
                            .get("selector")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        href: item
                            .get("href")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        input_type: item
                            .get("input_type")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        value_len: item
                            .get("value_len")
                            .and_then(Value::as_u64)
                            .map(|length| length as usize),
                        visible: item
                            .get("visible")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        rect: item.get("rect").and_then(|rect| {
                            let values = rect.as_array()?;
                            if values.len() != 4 {
                                return None;
                            }
                            Some([
                                values[0].as_f64().unwrap_or(0.0),
                                values[1].as_f64().unwrap_or(0.0),
                                values[2].as_f64().unwrap_or(0.0),
                                values[3].as_f64().unwrap_or(0.0),
                            ])
                        }),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A digest over the page structure (not its prose), so a live ticker does
/// not invalidate an observation while a real navigation does.
fn structure_digest(raw: &Value) -> String {
    let mut parts = Vec::new();
    for key in ["links", "inputs", "buttons"] {
        if let Some(items) = raw.get(key).and_then(Value::as_array) {
            for item in items {
                parts.push(
                    item.get("selector")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                );
            }
        }
    }
    digest_hex(parts.join("\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_used_profile_is_not_moved_to_another_browser_family() {
        let root = std::env::temp_dir().join(format!("shenko-profile-family-{}", EntityId::new()));
        let provider = || {
            let store = shenko_store::Store::open(root.join("shenko.db"), root.join("cas")).unwrap();
            BrowserProvider::new(Arc::new(store), root.join("browser"))
        };
        std::fs::create_dir_all(&root).unwrap();
        let chromium = EngineSpec {
            name: "chromium".into(), path: "/usr/bin/chromium".into(), family: EngineFamily::Chromium,
            version: "1".into(), env: BTreeMap::new(),
        };
        let found = Discovery { engines: vec![chromium], notes: vec!["plugin engine is not ready yet".into()] };

        let first = provider();
        first.create_identity("kept", EngineFamily::Firefox).unwrap();
        // Nothing is lost while no browser has used the profile.
        assert!(first.select_engine(&found, "kept", &EngineChoice::Any).is_ok());
        std::fs::write(first.profile_dir("kept").join("cookies.sqlite"), "x").unwrap();
        let refused = first.select_engine(&found, "kept", &EngineChoice::Any).unwrap_err().to_string();
        assert!(refused.contains("firefox") && refused.contains("not ready yet"), "{refused}");

        // A named engine opens it once and does not change what it belongs to.
        let named = EngineChoice::Family(EngineFamily::Chromium);
        assert!(first.select_engine(&found, "kept", &named).is_ok());
        first.create_identity("kept", EngineFamily::Chromium).unwrap();
        drop(first);
        assert_eq!(provider().recorded_family("kept"), Some(EngineFamily::Firefox));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
