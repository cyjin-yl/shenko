//! Native task handlers for the browser provider.
//!
//! Five kinds share one `BrowserProvider`, so the session registry, the
//! identity registry and the controller lease are one truth across task
//! kinds. Every handler follows the same contract: arm the durable T1 record
//! before any external effect, run the real browser work, then settle the
//! operation with fresh evidence. Nothing is ever replayed.
use anyhow::{Result, anyhow, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use shenko_store::Store;
use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
use shenko_types::{
    commit::CommitRef,
    effect::{
        CancelContract, CheckpointContract, CompensationContract, EffectActionKind, EffectContract,
        EffectContractBuilder, ExternalEffect, GuaranteeBasis, IdempotencyGuarantee,
        LifecycleContract, ResourceAccess,
    },
    evidence::{DecodeStatus, EvidenceReceipt, ObservationLevel},
    ids::*,
    object::*,
    operation::*,
    task::{ImplementationRef, TaskRecord},
};
use std::sync::Arc;

use super::protocol::{FaultStage, fault_stage};
use super::{
    ActionRequest, BrowserProvider, ControlOp, ControlRequest, IdentityOp, IdentityRequest,
    ObserveOptions, PageAction, RequestedMode, SessionRequest, view,
};
use std::future::Future;

const CONTRACT: &[u8] = super::CONTRACT;

/// One handler outcome: what actually happened, in durable form.
struct BrowserOutcome {
    outcome: OperationOutcome,
    effect: EffectStatus,
    level: Option<ObservationLevel>,
    /// The result document the caller reads.
    normalized: serde_json::Value,
    /// The whole observation behind it, when the result is a part of it.
    raw: Option<serde_json::Value>,
}

impl BrowserOutcome {
    fn done(
        outcome: OperationOutcome,
        effect: EffectStatus,
        level: ObservationLevel,
        normalized: serde_json::Value,
    ) -> Self {
        Self {
            outcome,
            effect,
            level: Some(level),
            normalized,
            raw: None,
        }
    }

    fn with_raw(mut self, raw: serde_json::Value) -> Self {
        self.raw = Some(raw);
        self
    }

    /// What a provider error proves. The provider checks its preconditions
    /// before it sends anything, so an error is a failure without an effect
    /// unless the engine had already accepted a command that `changes`
    /// something. A command that was sent and never answered stays unknown.
    fn failed(error: &anyhow::Error, changes: bool) -> Self {
        let (outcome, effect) = match fault_stage(error).filter(|_| changes) {
            Some(FaultStage::Lost) => (OperationOutcome::Interrupted, EffectStatus::Unknown),
            Some(FaultStage::Answered | FaultStage::Raised) => {
                (OperationOutcome::Failed, EffectStatus::Partial)
            }
            Some(FaultStage::NotSent | FaultStage::Refused) | None => {
                (OperationOutcome::Failed, EffectStatus::None)
            }
        };
        Self {
            outcome,
            effect,
            level: None,
            normalized: serde_json::json!({
                "status": if effect == EffectStatus::Unknown { "unknown" } else { "failed" },
                "effect": effect,
                "detail": view::clip(&format!("{error:#}"), 4000),
            }),
            raw: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Shared drive: arm -> work -> settle
// ---------------------------------------------------------------------------

/// Arm the durable T1 record, run the browser work, settle with fresh
/// evidence. Mirrors the desktop provider's drive; nothing replays. `changes`
/// says whether the work can change the browser or a site.
#[allow(clippy::too_many_arguments)]
async fn drive(
    provider: &Arc<BrowserProvider>,
    invocation: NativeTaskInvocation,
    operation_name: &str,
    logical_key: &str,
    frozen_input: serde_json::Value,
    extra_binding: serde_json::Value,
    acceptance: &str,
    changes: bool,
    work: impl Future<Output = Result<BrowserOutcome>>,
) -> Result<OperationRecord> {
    let store = provider.store();
    let input_ref = seal(store, &frozen_input, "browser-frozen-input")?;
    let bindings = ResourceBindings {
        provider: operation_name.into(),
        account_identity: String::new(),
        runtime_node: invocation.task_invocation.node_id.to_string(),
        mount_generation: 0,
        capability_level: "real_browser_engine_bound_by_frozen_input".into(),
        extra: extra_binding,
    };
    let resource = seal(store, &bindings, "browser-binding")?;
    let acceptance_ref = seal(store, &acceptance, "browser-acceptance")?;
    let retry = seal(
        store,
        &"no automatic replay; an armed browser action without conclusive evidence \
          stays unknown and is reconciled by observation",
        "browser-retry",
    )?;
    let contract_digest = Digest::blake3(CONTRACT);
    let version = VersionRef {
        artifact: ArtifactRef {
            digest: shenko_kernel::native_artifact::native_artifact_digest()?,
            locator: format!("builtin:{operation_name}"),
        },
        symbol: format!("{operation_name}.execute"),
        schema: SchemaRef {
            name: "browser-observation-v2".into(),
            major: 1,
            digest: shenko_kernel::native_artifact::native_schema_digest("browser-observation-v2", 1),
        },
    };
    let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
    let mut operation = OperationRecord {
        record_schema_version: 1,
        operation_id: invocation.operation_id,
        record_revision: RecordRevision(0),
        task_id: invocation.task_invocation.task_id,
        logical_key: logical_key.into(),
        operation_name: operation_name.into(),
        input_schema_version: 1,
        output_schema_version: 1,
        final_input_ref: input_ref.clone(),
        input_digest: input_ref.digest.clone(),
        contract_ref: OperationContractRef {
            plugin_id: browser_plugin_id(),
            artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
            contract_digest,
            receipt_reader_ref: version.clone(),
        },
        resource_bindings_ref: resource,
        authority_ref: invocation.authority,
        acceptance_predicate_ref: acceptance_ref,
        retry_contract_ref: retry,
        checkpoint_scope_ref: None,
        state: OperationState::InFlight,
        outcome: None,
        outcome_conflict: false,
        effect_status: EffectStatus::Unknown,
        retry_of: None,
        compensates: None,
        possible_duplicate_of: vec![],
        prepared_commit: zero,
        evidence_through: None,
    };
    let mut attempt = AttemptRecord {
        record_schema_version: 1,
        attempt_id: EntityId::new(),
        operation_id: invocation.operation_id,
        attempt_no: 1,
        invocation_id: invocation.task_invocation.invocation_id,
        worker_id: invocation.task_invocation.worker_id,
        node_id: invocation.task_invocation.node_id,
        epoch: invocation.task_invocation.epoch,
        implementation_ref: version,
        dispatch_stage: AttemptDispatchStage::Armed,
        armed_commit: zero,
        provider_handle: None,
        provider_idempotency: None,
        transport_ref: None,
        started_at: None,
        last_observed_at: None,
        final_receipt_id: None,
    };
    if let Some(existing) = store.arm_external_operation(
        &invocation.task_invocation,
        &mut operation,
        &mut attempt,
    )? {
        return Ok(existing);
    }

    let outcome = work.await.unwrap_or_else(|error| BrowserOutcome::failed(&error, changes));
    let normalized_ref = seal(store, &outcome.normalized, "browser-result")?;
    let raw = seal(store, outcome.raw.as_ref().unwrap_or(&outcome.normalized), "browser-observation")?;
    let evidence = EvidenceReceipt {
        record_schema_version: 1,
        receipt_id: EntityId::new(),
        operation_id: Some(invocation.operation_id),
        attempt_id: Some(attempt.attempt_id),
        source_id: operation_name.into(),
        source_instance_id: invocation.task_invocation.node_id.to_string(),
        source_event_key: None,
        producer_epoch: Some(invocation.task_invocation.epoch.0),
        producer_schema_version: Some("1".into()),
        raw_ref: raw,
        decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
        decode_status: DecodeStatus::Decoded,
        observation_level: outcome.level,
        normalized_ref: Some(normalized_ref),
        observed_at: Some(chrono::Utc::now()),
        received_commit: operation.prepared_commit,
    };
    store.record_external_evidence(
        invocation.operation_id,
        attempt.attempt_id,
        evidence,
        Some(outcome.outcome),
        outcome.effect,
    )
}

fn seal<T: serde::Serialize + ?Sized>(store: &Store, value: &T, schema: &str) -> Result<ObjectRef> {
    match store
        .cas
        .seal_object(&serde_json::to_vec(value)?, "application/json", "browser-effects", schema, 1)
    {
        Ok(sealed) => Ok(sealed.object),
        Err(error) => {
            store.close_external_writer();
            Err(error.into())
        }
    }
}

fn browser_plugin_id() -> EntityId {
    "7a9c1e2b-4d6f-4a8b-9e3c-1f2a3b4c5d6e"
        .parse()
        .expect("fixed browser plugin UUID")
}

fn descriptor_for(kind: &str, version: u32, authority: &str, prompt: &str) -> Result<NativeTaskDescriptor> {
    Ok(NativeTaskDescriptor {
        kind: kind.into(),
        definition_version: version,
        implementation_ref: ImplementationRef {
            plugin_id: browser_plugin_id(),
            artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
            registry_revision: 0,
        },
        role_revision: format!("native-browser/{version}"),
        authority_refs: vec![authority.into()],
        prompt_section: Some(prompt.into()),
    })
}

fn effect_contract_builder(
    descriptor: &NativeTaskDescriptor,
    operation_name: &str,
) -> EffectContractBuilder {
    EffectContractBuilder::new(
        descriptor.implementation_ref.plugin_id,
        descriptor.implementation(),
        operation_name,
        descriptor.definition_version,
    )
    .checkpoint(CheckpointContract {
        capturable: vec!["frozen input and committed receipts".into()],
        excluded: vec![
            "live tabs, page memory and WebSockets".into(),
            "persistent profile files, cookies and site state".into(),
            "remote sites and network effects".into(),
        ],
        coordinated: false,
        consistency: "receipt evidence only".into(),
    })
    .lifecycle(LifecycleContract {
        on_upgrade: "in-flight browser work is not replayed; the original receipt stays queryable"
            .into(),
        on_uninstall: "new calls are withdrawn; live sessions and persistent profiles remain external state for reconciliation".into(),
        on_crash: "profile state may persist while live tabs and input are lost; the attempt stays unknown until the original session is observed".into(),
        receipt_readable_after_removal: true,
    })
    .basis(GuaranteeBasis::ClaimOnly)
}

// ---------------------------------------------------------------------------
// browser.session — open / close / list real browser sessions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SessionOp {
    #[default]
    Open,
    Close,
    List,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionOpInput {
    /// Default: open.
    #[serde(default)]
    op: SessionOp,
    /// open: the persistent identity; lowercase letters, digits, '-' and '_'. Default: "default" (persists cookies/localStorage/IndexedDB/logins under <data_dir>/browser/profiles/<profile_id>).
    profile_id: Option<String>,
    /// open: set true for a temporary/incognito session whose profile directory is deleted on close. Default: false (persistent).
    #[serde(default)]
    ephemeral: bool,
    /// open: default auto.
    mode: Option<RequestedMode>,
    /// open: "auto", "chromium", "firefox", or a program name or absolute path.
    engine: Option<String>,
    /// open: the first page (supports https://... or local /home/...).
    url: Option<String>,
    /// open: a label for the first tab.
    group: Option<String>,
    /// 整次 open 的秒数上限，含探测、协议连接和首个标签页，默认 120 秒。
    #[schemars(range(min = 1, max = 900))]
    open_timeout_secs: Option<u64>,
    /// close: required.
    session_id: Option<EntityId>,
}

const SESSION_PROMPT: &str = "browser.session/v2 opens, closes and lists real browser sessions of an engine on this device {\"op\":\"open\"|\"close\"|\"list\",\"profile_id\":\"name\",\"ephemeral\":bool,\"mode\":\"auto\"|\"virtual_headed\"|\"headless\",\"engine\":\"auto\"|\"chromium\"|\"firefox\"|<program name or path>,\"url\":\"https://…|/home/…\",\"group\":\"label\",\"session_id\":uuid}. open returns the session_id that the other browser tools need. Order of work: open; browser.page observe; browser.control acquire; browser.action; close when done, which flushes recent cookies and storage to disk. By default (ephemeral: false), sessions use a persistent local profile (default: \"default\", or a named profile_id) whose cookies, localStorage, IndexedDB and logins persist across close/reopen and restarts, kept strictly local outside /home and snapshots; pass ephemeral: true for a clean temporary/incognito profile discarded on close. Without engine, a new profile takes the engine of an enabled browser plugin first, then an installed browser, and a profile that was used before keeps its browser family; when no engine of that family is available, open fails and says why. The default mode is a headed browser on a virtual display, which a human can take over; headless needs no display. A reopened profile restores persistent profile state only, never live tabs or in-page memory.";

pub struct BrowserSessionHandler {
    provider: Arc<BrowserProvider>,
}

impl BrowserSessionHandler {
    pub fn new(provider: Arc<BrowserProvider>) -> Self {
        Self { provider }
    }

    async fn exec(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let input: SessionOpInput = serde_json::from_value(invocation.input.clone())?;
        let caller = invocation.context.caller_instance_id;
        let node = invocation.task_invocation.node_id.to_string();
        match input.op {
            SessionOp::Open => {
                let bound = input.open_timeout_secs.unwrap_or(120);
                ensure!((1..=900).contains(&bound), "open_timeout_secs must be in 1..=900");
                let request = SessionRequest {
                    mode: input.mode,
                    engine: input.engine.clone(),
                    profile_id: input.profile_id.clone(),
                    ephemeral: input.ephemeral,
                    url: input.url.clone(),
                    group: input.group.clone(),
                };
                let frozen = serde_json::to_value(&request)?;
                let provider = Arc::clone(&self.provider);
                drive(&self.provider, invocation,
                "browser.session",
                "browser-session-open",
                frozen.clone(),
                serde_json::json!({"op": "open", "open_timeout_secs":bound}),
                "a real browser process is bound to the persistent profile, its control \
                 endpoint answers, and the session facts name the engine, the mode and the \
                 restore coverage",
                true,
                async move {
                    // LAUNCH_TIMEOUT 只约束引擎发布调试端点，超时不能证明页面从未加载。
                    let facts = tokio::time::timeout(std::time::Duration::from_secs(bound),
                        provider.open_session(request, caller, &node)).await
                        .map_err(|_| super::protocol::fault(FaultStage::Lost,
                            format!("browser open exceeded {bound}s; session and page effects unconfirmed")))??;
                    Ok(BrowserOutcome::done(
                        OperationOutcome::Succeeded,
                        EffectStatus::None,
                        ObservationLevel::PostconditionVerified,
                        view::session(&facts, view::RESULT_BYTES)?,
                    ))
                },)
                .await
            }
            SessionOp::Close => {
                let session_id = input
                    .session_id
                    .ok_or_else(|| anyhow!("close requires session_id"))?;
                let frozen = serde_json::json!({"op":"close","session_id":session_id});
                let provider = Arc::clone(&self.provider);
                drive(&self.provider, invocation,
                "browser.session",
                "browser-session-close",
                frozen.clone(),
                serde_json::json!({"op": "close"}),
                "the browser process is stopped, the virtual display is released and the \
                 profile's single write ownership is given back",
                true,
                async move {
                    let facts = provider
                        .close_session(session_id)
                        .await?;
                    Ok(BrowserOutcome::done(
                        OperationOutcome::Succeeded,
                        EffectStatus::None,
                        ObservationLevel::PostconditionVerified,
                        view::session(&facts, view::RESULT_BYTES)?,
                    ))
                },)
                .await
            }
            SessionOp::List => {
                let frozen = serde_json::json!({"op":"list"});
                let provider = Arc::clone(&self.provider);
                drive(&self.provider, invocation,
                "browser.session",
                "browser-session-list",
                frozen.clone(),
                serde_json::json!({"op": "list"}),
                "every live session of this process is listed with its engine, mode and tabs",
                false,
                async move {
                    let facts = provider.list_sessions().await?;
                    Ok(BrowserOutcome::done(
                        OperationOutcome::Succeeded,
                        EffectStatus::None,
                        ObservationLevel::PostconditionVerified,
                        serde_json::json!({"sessions": facts
                            .iter()
                            .map(|session| view::session(session, view::RESULT_BYTES / facts.len()))
                            .collect::<Result<Vec<_>>>()?}),
                    ))
                },)
                .await
            }
        }
    }
}

// ---------------------------------------------------------------------------
// browser.page — observe / navigate / tab management (read path)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum PageOp {
    #[default]
    Observe,
    Navigate,
    Tabs,
    OpenTab,
    CloseTab,
    Downloads,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct PageOpInput {
    /// Default: observe.
    #[serde(default)]
    op: PageOp,
    session_id: EntityId,
    /// Default: the session's oldest open tab. close_tab: required.
    tab_id: Option<String>,
    /// navigate: required (supports https://..., /home/..., shenko-home:///..., file:///home/...). open_tab: the page to load.
    url: Option<String>,
    /// observe: the first character of the page text to return; pass text_next_offset to read on.
    #[serde(default)]
    text_offset: usize,
    /// observe: capture a PNG screenshot (sealed to CAS, mirrored to /home/.browser/screenshots/, and attached as an image observation).
    screenshot: Option<bool>,
    /// observe: optional /home/... path to save the screenshot PNG (implies screenshot=true).
    save_to: Option<String>,
    /// observe: also return accessibility nodes (Chromium only).
    accessibility: Option<bool>,
}

const PAGE_PROMPT: &str = "browser.page/v2 reads and navigates pages of a live browser session {\"op\":\"observe\"|\"navigate\"|\"tabs\"|\"open_tab\"|\"close_tab\"|\"downloads\",\"session_id\":uuid,\"tab_id\":str,\"url\":\"https://…|/home/…\",\"text_offset\":n,\"screenshot\":bool,\"save_to\":\"/home/…\",\"accessibility\":bool}. observe returns observation_id, url, title, viewport {width,height}, the page text, notices (dialogs and completed downloads), and usable_targets (fields, buttons and links with selector and bounding box rect {x,y,w,h} for browser.action). When screenshot is true or save_to is set, the PNG is sealed to CAS (screenshot_digest), mirrored into the sandbox (sandbox_path), and attached as an image part for direct visual inspection. A long page returns a part of its text: call observe again with text_offset set to text_next_offset until it is null; usable_targets_total says how many targets exist. browser.action must carry the newest observation_id of the tab, and a page that changed since rejects the action. navigate and open_tab accept web URLs and local sandbox files under /home/ (or shenko-home:///… / file:///home/…); navigate waits up to 15 s and reports ready_state. downloads lists managed downloads for the session with filename, bytes, mime, digest, sandbox_path and status. Tabs that a page opens are listed by tabs. Reading needs no input lease.";

pub struct BrowserPageHandler {
    provider: Arc<BrowserProvider>,
}

impl BrowserPageHandler {
    pub fn new(provider: Arc<BrowserProvider>) -> Self {
        Self { provider }
    }

    async fn exec(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let input: PageOpInput = serde_json::from_value(invocation.input.clone())?;
        let session_id = input.session_id;
        match input.op {
            PageOp::Observe => {
                let options = ObserveOptions {
                    screenshot: input.screenshot.unwrap_or(false) || input.save_to.is_some(),
                    accessibility: input.accessibility.unwrap_or(false),
                    save_to: input.save_to.clone(),
                };
                let frozen = serde_json::to_value(&input)?;
                let provider = Arc::clone(&self.provider);
                drive(&self.provider, invocation,
                "browser.page",
                "browser-page-observe",
                frozen.clone(),
                serde_json::json!({"op": "observe"}),
                "the observation is content-bound: its id is the digest of the page state it \
                 actually captured, and its restore coverage says a reopened profile does not \
                 restore live tabs or in-page memory",
                false,
                async move {
                    let observation = provider
                        .observe(session_id, input.tab_id.as_deref(), options)
                        .await?;
                    Ok(BrowserOutcome::done(
                        OperationOutcome::Succeeded,
                        EffectStatus::None,
                        ObservationLevel::PostconditionVerified,
                        view::page(&observation, input.text_offset, view::RESULT_BYTES).into(),
                    )
                    .with_raw(serde_json::to_value(&observation)?))
                },)
                .await
            }
            PageOp::Navigate => {
                let url = input
                    .url
                    .clone()
                    .ok_or_else(|| anyhow!("navigate requires url"))?;
                ensure!(url.len() <= 4096, "url is too long");
                let frozen = serde_json::json!({"op":"navigate","session_id":session_id,"tab_id":input.tab_id,"url":url});
                let provider = Arc::clone(&self.provider);
                drive(&self.provider, invocation,
                "browser.page",
                "browser-page-navigate",
                frozen.clone(),
                serde_json::json!({"op": "navigate"}),
                "the engine accepted the navigation and reports the resulting URL, or names \
                 its own refusal (e.g. net::ERR_NAME_NOT_RESOLVED)",
                true,
                async move {
                    let session = provider
                        .session(session_id)?;
                    let tab = provider
                        .resolve_tab(&session, input.tab_id.as_deref())
                        .await?;
                    let outcome = provider.navigate(&session, &tab.handle, &url).await?;
                    Ok(BrowserOutcome::done(
                        if outcome.error_text.is_none() {
                            OperationOutcome::Succeeded
                        } else {
                            OperationOutcome::Failed
                        },
                        if outcome.may_have_arrived() { EffectStatus::Partial } else { EffectStatus::None },
                        ObservationLevel::RemoteCompleted,
                        serde_json::json!({
                            "url": view::clip(&outcome.url, 1000),
                            "error_text": outcome.error_text,
                            "ready_state": outcome.ready_state,
                            "tab_id": tab.handle.id,
                        }),
                    ))
                },)
                .await
            }
            PageOp::Tabs => {
                let frozen = serde_json::json!({"op":"tabs","session_id":session_id});
                let provider = Arc::clone(&self.provider);
                drive(&self.provider, invocation,
                "browser.page",
                "browser-page-tabs",
                frozen.clone(),
                serde_json::json!({"op": "tabs"}),
                "the engine lists its own open tabs",
                false,
                async move {
                    let session = provider
                        .session(session_id)?;
                    provider.sync_tabs(&session).await?;
                    let tabs = provider.tab_facts(&session).await;
                    Ok(BrowserOutcome::done(
                        OperationOutcome::Succeeded,
                        EffectStatus::None,
                        ObservationLevel::PostconditionVerified,
                        serde_json::json!({"tabs": view::tabs(&tabs, view::RESULT_BYTES), "tabs_total": tabs.len()}),
                    ))
                },)
                .await
            }
            PageOp::OpenTab => {
                let url = input.url.clone().unwrap_or_else(|| super::session::BLANK.into());
                ensure!(url.len() <= 4096, "url is too long");
                let frozen = serde_json::json!({"op":"open_tab","session_id":session_id,"url":url});
                let provider = Arc::clone(&self.provider);
                drive(&self.provider, invocation,
                "browser.page",
                "browser-page-open-tab",
                frozen.clone(),
                serde_json::json!({"op": "open_tab"}),
                "the engine created a new tab and reports its own tab id",
                true,
                async move {
                    let session = provider
                        .session(session_id)?;
                    let (tab, navigation) = provider.open_tab(&session, &url, "default".into()).await?;
                    Ok(BrowserOutcome::done(
                        OperationOutcome::Succeeded,
                        EffectStatus::None,
                        ObservationLevel::PostconditionVerified,
                        serde_json::json!({
                            "tab_id": tab.id,
                            "url": navigation.as_ref().map(|outcome| view::clip(&outcome.url, 1000)),
                            "error_text": navigation.as_ref().and_then(|outcome| outcome.error_text.clone()),
                            "ready_state": navigation.and_then(|outcome| outcome.ready_state),
                        }),
                    ))
                },)
                .await
            }
            PageOp::CloseTab => {
                let tab_id = input
                    .tab_id
                    .clone()
                    .ok_or_else(|| anyhow!("close_tab requires tab_id"))?;
                let frozen = serde_json::json!({"op":"close_tab","session_id":session_id,"tab_id":tab_id});
                let provider = Arc::clone(&self.provider);
                drive(&self.provider, invocation,
                "browser.page",
                "browser-page-close-tab",
                frozen.clone(),
                serde_json::json!({"op": "close_tab"}),
                "the engine closed the tab",
                true,
                async move {
                    let session = provider
                        .session(session_id)?;
                    let closed = provider.close_tab(&session, &tab_id).await?;
                    Ok(BrowserOutcome::done(
                        if closed { OperationOutcome::Succeeded } else { OperationOutcome::Failed },
                        EffectStatus::None,
                        ObservationLevel::PostconditionVerified,
                        serde_json::json!({
                            "tab_id": tab_id,
                            "closed": closed,
                            "detail": (!closed).then_some("the engine accepted the close but still lists the tab"),
                        }),
                    ))
                },)
                .await
            }
            PageOp::Downloads => {
                let frozen = serde_json::json!({"op":"downloads","session_id":session_id});
                let provider = Arc::clone(&self.provider);
                drive(&self.provider, invocation,
                "browser.page",
                "browser-page-downloads",
                frozen.clone(),
                serde_json::json!({"op": "downloads"}),
                "the managed per-profile download directory and protocol download events are reconciled and completed files are sealed in CAS",
                false,
                async move {
                    let (downloads_dir, downloads) = provider.list_downloads(session_id).await?;
                    let items: Vec<serde_json::Value> = downloads
                        .iter()
                        .map(|d| serde_json::json!({
                            "filename": d.filename,
                            "bytes": d.bytes,
                            "mime": d.mime,
                            "digest": d.digest,
                            "sandbox_path": d.sandbox_path,
                            "status": d.status,
                            "url": d.url,
                            "updated_at": d.updated_at,
                        }))
                        .collect();
                    Ok(BrowserOutcome::done(
                        OperationOutcome::Succeeded,
                        EffectStatus::None,
                        ObservationLevel::PostconditionVerified,
                        serde_json::json!({
                            "session_id": session_id,
                            "downloads_dir": downloads_dir,
                            "downloads": items,
                        }),
                    ))
                },)
                .await
            }
        }
    }
}

// ---------------------------------------------------------------------------
// browser.action — bound, leased page actions
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ActionOpInput {
    session_id: EntityId,
    /// Default: the session's oldest open tab.
    tab_id: Option<String>,
    /// The newest observation_id of this tab.
    observation_id: String,
    /// From browser.control acquire.
    lease_token: EntityId,
    /// Run in order.
    #[schemars(length(min = 1, max = 32))]
    actions: Vec<PageAction>,
}

const ACTION_PROMPT: &str = "browser.action/v2 performs page actions bound to one observation and one input lease {\"session_id\":uuid,\"tab_id\":str,\"observation_id\":\"blake3:…\",\"lease_token\":uuid,\"actions\":[{\"kind\":\"navigate\",\"url\":\"…\"}|{\"kind\":\"click\",\"selector\":\"…\"}|{\"kind\":\"click\",\"text\":\"Sign in\"}|{\"kind\":\"click_at\",\"x\":n,\"y\":n,\"button\":\"left\"|\"right\"|\"middle\",\"count\":1|2}|{\"kind\":\"hover\",\"selector\":\"…\"|\"x\":n,\"y\":n}|{\"kind\":\"drag\",\"from_x\":n,\"from_y\":n,\"to_x\":n,\"to_y\":n}|{\"kind\":\"fill\",\"selector\":\"…\",\"value\":\"…\",\"submit\":bool}|{\"kind\":\"type\",\"text\":\"…\"}|{\"kind\":\"press\",\"key\":\"Enter\",\"modifiers\":[\"Control\"|\"Shift\"|\"Alt\"|\"Meta\"]}|{\"kind\":\"scroll\",\"dx\":n,\"dy\":n,\"x\":n,\"y\":n}|{\"kind\":\"wait_for\",\"selector\":\"…\",\"timeout_ms\":n}|{\"kind\":\"evaluate\",\"script\":\"…\"}|{\"kind\":\"screenshot\",\"save_to\":\"/home/…\"}]}. The result has one receipt per action, then the page after the batch with its new observation_id for the next call. screenshot seals PNG to CAS, mirrors it to sandbox_path (/home/.browser/screenshots/… or save_to), and attaches the image directly for vision. A receipt with effect partial means the page took the input but nobody checked what the application did: read the page that follows, or observe again if it loads later. transport rejected or refused means the action was not run, and detail says why. unknown means it was sent and never answered; do not repeat it before you looked at the page. evaluate returns any value, a plain string too; about 4 KB of it is shown when it is the only action, so return only the part you need. While an action runs, alerts are accepted and confirm or prompt dialogs dismissed; notices lists them, completed downloads, and any tab that opened. A human takeover revokes the lease and rejects later input.";

pub struct BrowserActionHandler {
    provider: Arc<BrowserProvider>,
}

impl BrowserActionHandler {
    pub fn new(provider: Arc<BrowserProvider>) -> Self {
        Self { provider }
    }

    async fn exec(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let input: ActionOpInput = serde_json::from_value(invocation.input.clone())?;
        let ActionOpInput { session_id, tab_id, observation_id, lease_token, actions } = input;
        ensure!(
            !actions.is_empty() && actions.len() <= 32,
            "actions must be 1..=32 entries"
        );
        let caller = invocation.context.caller_instance_id;
        let frozen = serde_json::json!({
            "session_id": session_id,
            "tab_id": tab_id,
            "observation_id": observation_id,
            "lease_token": lease_token,
            "actions": actions,
        });
        let provider = Arc::clone(&self.provider);
        drive(&self.provider, invocation,
        "browser.action",
        "browser-action",
        frozen.clone(),
        serde_json::json!({"op": "action"}),
        "every action ran only after the bound observation re-verified and the lease epoch \
         was live; each receipt says how far its action got and what is not verified",
        false,
        async move {
            let report = provider
                .act(ActionRequest {
                    session_id,
                    tab_id,
                    observation_id,
                    lease_token,
                    actions,
                }, caller)
                .await?;
            let effect = match report.effect.as_str() {
                "complete" => EffectStatus::Complete,
                "partial" => EffectStatus::Partial,
                "none" => EffectStatus::None,
                _ => EffectStatus::Unknown,
            };
            let level = if effect == EffectStatus::Complete {
                ObservationLevel::PostconditionVerified
            } else {
                ObservationLevel::RemoteCompleted
            };
            let acknowledged = report.receipts.iter().any(|receipt| receipt.transport == "acked");
            Ok(BrowserOutcome::done(
                match effect {
                    EffectStatus::Unknown => OperationOutcome::Interrupted,
                    _ if acknowledged => OperationOutcome::Succeeded,
                    _ => OperationOutcome::Failed,
                },
                effect,
                level,
                view::report(&report),
            )
            .with_raw(serde_json::to_value(&report)?))
        },)
        .await
    }
}

// ---------------------------------------------------------------------------
// browser.control — controller epoch / input lease
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ControlOpInput {
    /// Default: status.
    #[serde(default)]
    op: ControlOp,
    session_id: EntityId,
    role: Option<super::ControllerRole>,
    /// release: the lease to give back.
    lease_token: Option<EntityId>,
}

const CONTROL_PROMPT: &str = "browser.control/v1 manages the single controller of a live browser session {\"op\":\"acquire\"|\"release\"|\"takeover\"|\"hand_back\"|\"status\",\"session_id\":uuid,\"role\":\"agent\"|\"human\",\"lease_token\":uuid?}. acquire returns the lease_token that browser.action needs. Exactly one controller writes input at a time: takeover revokes the agent's epoch so its late input is rejected; hand_back lets the agent acquire a new lease and observe again. Reading never needs the lease.";

pub struct BrowserControlHandler {
    provider: Arc<BrowserProvider>,
}

impl BrowserControlHandler {
    pub fn new(provider: Arc<BrowserProvider>) -> Self {
        Self { provider }
    }

    async fn exec(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let input: ControlOpInput = serde_json::from_value(invocation.input.clone())?;
        let ControlOpInput { op, session_id, .. } = input;
        let caller = invocation.context.caller_instance_id;
        let frozen = serde_json::json!({
            "op": op,
            "session_id": session_id,
            "role": input.role,
            "lease_token": input.lease_token,
        });
        let provider = Arc::clone(&self.provider);
        drive(&self.provider, invocation,
        "browser.control",
        "browser-control",
        frozen.clone(),
        serde_json::json!({"op": op}),
        "exactly one controller holds the session's input at any time; a takeover moves the \
         controller epoch so the previous controller's late input is rejected",
        false,
        async move {
            let facts = provider
                .control(
                    ControlRequest {
                        session_id,
                        op,
                        role: input.role,
                        lease_token: input.lease_token,
                    },
                    caller,
                )
                .await?;
            Ok(BrowserOutcome::done(
                OperationOutcome::Succeeded,
                EffectStatus::None,
                ObservationLevel::PostconditionVerified,
                serde_json::to_value(&facts)?,
            ))
        },)
        .await
    }
}

// ---------------------------------------------------------------------------
// browser.identity — persistent identities and storageState
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdentityOpInput {
    /// Default: list.
    #[serde(default)]
    op: IdentityOp,
    /// create, describe: required.
    profile_id: Option<String>,
    /// create: "chromium" (default) or "firefox".
    engine: Option<String>,
    /// export_state, import_state: required.
    session_id: Option<EntityId>,
    tab_id: Option<String>,
    /// import_state: the exported storage state document.
    state: Option<serde_json::Value>,
}

const IDENTITY_PROMPT: &str = "browser.identity/v1 manages persistent browser identities and the weaker storageState form {\"op\":\"create\"|\"list\"|\"describe\"|\"export_state\"|\"import_state\",\"profile_id\":\"name\",\"engine\":\"chromium\"|\"firefox\",\"session_id\":uuid,\"tab_id\":str?,\"state\":{…}}. Identities are the browser's own profile directories: separate identities keep separate cookies and storage. storageState (cookies + origin localStorage) can be exported/imported through a live session; it is not live page state.";

pub struct BrowserIdentityHandler {
    provider: Arc<BrowserProvider>,
}

impl BrowserIdentityHandler {
    pub fn new(provider: Arc<BrowserProvider>) -> Self {
        Self { provider }
    }

    async fn exec(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let input: IdentityOpInput = serde_json::from_value(invocation.input.clone())?;
        let op = input.op;
        let frozen = serde_json::json!({
            "op": op,
            "profile_id": input.profile_id,
            "engine": input.engine,
        });
        let provider = Arc::clone(&self.provider);
        drive(&self.provider, invocation,
        "browser.identity",
        "browser-identity",
        frozen.clone(),
        serde_json::json!({"op": op}),
        "the operation is bound to the real profile directory or the live session's own \
         storage; storageState is reported as the weaker form it is, never as live page \
         continuity",
        matches!(op, IdentityOp::ImportState),
        async move {
            let facts = provider
                .identity_op(IdentityRequest {
                    op,
                    profile_id: input.profile_id,
                    engine: input.engine,
                    session_id: input.session_id,
                    tab_id: input.tab_id,
                    state: input.state,
                })
                .await?;
            Ok(BrowserOutcome::done(
                OperationOutcome::Succeeded,
                EffectStatus::None,
                ObservationLevel::PostconditionVerified,
                serde_json::to_value(&facts)?,
            ))
        },)
        .await
    }
}

// ---------------------------------------------------------------------------
// NativeTaskHandler impls + reconcile
// ---------------------------------------------------------------------------

#[async_trait]
impl NativeTaskHandler for BrowserSessionHandler {
    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        descriptor_for("browser.session", 2, "browser.session.manage/v1", SESSION_PROMPT)
    }

    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<SessionOpInput>()
    }

    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        Ok(vec![effect_contract_builder(&descriptor, "browser.session")
            .resource("browser_process", "installed_engine_session", ResourceAccess::Execute)
            .resource("browser_profile", "persistent_profile_identity", ResourceAccess::ReadWrite)
            .action(EffectActionKind::Cancel)
            .action(EffectActionKind::Compensate)
            .idempotency(IdempotencyGuarantee::BestEffort)
            .external_effect(ExternalEffect {
                kind: "browser_session".into(),
                description: "open starts a real browser process and close ends that session; persistent profile state is not reverted and remote page effects are not undone".into(),
                reversible: false,
                compensation_possible: true,
            })
            .cancel(CancelContract {
                can_cancel_before_start: true,
                can_cancel_in_flight: false,
                cancel_confirms_stopped: false,
                may_have_partial_effect: true,
            })
            .compensation(CompensationContract {
                compensation_operation: "browser.session".into(),
                preconditions: vec!["the original session_id is still known".into()],
                may_fail: true,
                leaves_traces: true,
            })
            .build()])
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        self.exec(invocation).await
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        reconcile_browser(&self.provider, task, operation_id, "browser.session").await
    }
}

#[async_trait]
impl NativeTaskHandler for BrowserPageHandler {
    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        descriptor_for("browser.page", 2, "browser.page.observe/v1", PAGE_PROMPT)
    }

    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<PageOpInput>()
    }

    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        Ok(vec![effect_contract_builder(&descriptor, "browser.page")
            .resource("browser_tab", "live_session_tab", ResourceAccess::ReadWrite)
            .resource("remote_site", "navigated_url", ResourceAccess::ReadWrite)
            .action(EffectActionKind::Cancel)
            .idempotency(IdempotencyGuarantee::None)
            .external_effect(ExternalEffect {
                kind: "browser_navigation".into(),
                description: "navigate/open_tab/close_tab changes live page state and may issue real network requests; observe/tabs only read the live session".into(),
                reversible: false,
                compensation_possible: false,
            })
            .cancel(CancelContract {
                can_cancel_before_start: true,
                can_cancel_in_flight: false,
                cancel_confirms_stopped: false,
                may_have_partial_effect: true,
            })
            .build()])
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        self.exec(invocation).await
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        reconcile_browser(&self.provider, task, operation_id, "browser.page").await
    }
}

#[async_trait]
impl NativeTaskHandler for BrowserActionHandler {
    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        descriptor_for("browser.action", 2, "browser.action.perform/v1", ACTION_PROMPT)
    }

    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<ActionOpInput>()
    }

    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        Ok(vec![effect_contract_builder(&descriptor, "browser.action")
            .resource("browser_input", "observation_bound_lease", ResourceAccess::Write)
            .resource("remote_site", "current_page_origin", ResourceAccess::Unknown)
            .action(EffectActionKind::Cancel)
            .idempotency(IdempotencyGuarantee::None)
            .external_effect(ExternalEffect {
                kind: "browser_page_action".into(),
                description: "click/fill/type/press/evaluate may submit forms, mutate remote state or run page code; delivery ACK is not proof of the application effect and nothing is replayed".into(),
                reversible: false,
                compensation_possible: false,
            })
            .cancel(CancelContract {
                can_cancel_before_start: true,
                can_cancel_in_flight: false,
                cancel_confirms_stopped: false,
                may_have_partial_effect: true,
            })
            .build()])
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        self.exec(invocation).await
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        reconcile_browser(&self.provider, task, operation_id, "browser.action").await
    }
}

#[async_trait]
impl NativeTaskHandler for BrowserControlHandler {
    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        descriptor_for("browser.control", 1, "browser.control.lease/v1", CONTROL_PROMPT)
    }

    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<ControlOpInput>()
    }

    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        Ok(vec![effect_contract_builder(&descriptor, "browser.control")
            .resource("browser_controller_lease", "live_session_epoch", ResourceAccess::ReadWrite)
            .action(EffectActionKind::Cancel)
            .idempotency(IdempotencyGuarantee::BestEffort)
            .external_effect(ExternalEffect {
                kind: "browser_writer_epoch".into(),
                description: "acquire/release/takeover/hand_back changes which controller may act; it does not undo actions already delivered".into(),
                reversible: false,
                compensation_possible: false,
            })
            .cancel(CancelContract {
                can_cancel_before_start: true,
                can_cancel_in_flight: false,
                cancel_confirms_stopped: false,
                may_have_partial_effect: true,
            })
            .build()])
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        self.exec(invocation).await
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        reconcile_browser(&self.provider, task, operation_id, "browser.control").await
    }
}

#[async_trait]
impl NativeTaskHandler for BrowserIdentityHandler {
    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        descriptor_for("browser.identity", 1, "browser.identity.manage/v1", IDENTITY_PROMPT)
    }

    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<IdentityOpInput>()
    }

    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        Ok(vec![effect_contract_builder(&descriptor, "browser.identity")
            .resource("browser_profile", "persistent_profile_identity", ResourceAccess::ReadWrite)
            .resource("browser_storage_state", "cookies_and_origin_local_storage", ResourceAccess::ReadWrite)
            .action(EffectActionKind::Cancel)
            .idempotency(IdempotencyGuarantee::BestEffort)
            .external_effect(ExternalEffect {
                kind: "browser_identity_state".into(),
                description: "create/import_state changes persistent cookies and storage; export_state reads them; live page state is never restored".into(),
                reversible: false,
                compensation_possible: false,
            })
            .cancel(CancelContract {
                can_cancel_before_start: true,
                can_cancel_in_flight: false,
                cancel_confirms_stopped: false,
                may_have_partial_effect: true,
            })
            .build()])
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        self.exec(invocation).await
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        reconcile_browser(&self.provider, task, operation_id, "browser.identity").await
    }
}

/// Shared reconcile. An armed operation with no conclusive evidence is not
/// replayed: the live session, when it still exists, is re-observed and that
/// fresh state is recorded; the original effect stays unknown. A session
/// that is gone stays unknown with the reason named.
async fn reconcile_browser(
    provider: &Arc<BrowserProvider>,
    task: &TaskRecord,
    operation_id: EntityId,
    operation_name: &str,
) -> Result<OperationRecord> {
    let store = provider.store();
    let operation = store.external_operation(operation_id)?;
    ensure!(
        operation.task_id == task.task_id && operation.operation_name == operation_name,
        "original_operation_contract_mismatch"
    );
    if operation.state == OperationState::Resolved {
        return Ok(operation);
    }
    let attempt = store.external_operation_attempt(operation_id)?;
    if attempt.dispatch_stage == AttemptDispatchStage::Ended {
        return Ok(operation);
    }
    let reads_only = reads_only(store, &operation);
    // The live session is the only honest oracle. When it is gone, the
    // effect of the armed operation is not observable: keep it unknown.
    let session = resolve_reconcile_session(provider, &operation).filter(|_| !reads_only);
    let observation = match session {
        Some(session) => match provider.resolve_tab(&session, None).await {
            Ok(tab) => provider.observe_tab(&session, &tab.handle, &ObserveOptions::default()).await.ok(),
            Err(_) => None,
        },
        None => None,
    };
    let (normalized, outcome, effect) = match observation {
        _ if reads_only => (
            serde_json::json!({
                "status": "failed",
                "effect": EffectStatus::None,
                "detail": "the call was interrupted before its result was stored; it only reads, so nothing was changed and it can be made again",
            }),
            Some(OperationOutcome::Failed),
            EffectStatus::None,
        ),
        Some(observation) => (
            serde_json::json!({
                "status": "reconciling",
                "note": "the live session still exists; the current page state is recorded as \
                         fresh evidence and the original effect stays unknown until observed",
                "current_page": serde_json::to_value(&observation).unwrap_or(serde_json::Value::Null),
            }),
            None,
            EffectStatus::Unknown,
        ),
        None => (
            serde_json::json!({
                "status": "reconciling",
                "note": "the browser session is not live in this process; the armed operation's \
                         external effect is not observable and is never replayed",
            }),
            None,
            EffectStatus::Unknown,
        ),
    };
    let raw = seal(store, &normalized, "browser-recovery")?;
    let evidence = EvidenceReceipt {
        record_schema_version: 1,
        receipt_id: EntityId::new(),
        operation_id: Some(operation_id),
        attempt_id: Some(attempt.attempt_id),
        source_id: format!("{operation_name}.recovery"),
        source_instance_id: store.capabilities.incarnation.to_string(),
        source_event_key: Some(format!("controller-recovery:{}", attempt.attempt_id)),
        producer_epoch: None,
        producer_schema_version: Some("1".into()),
        normalized_ref: outcome.is_some().then(|| raw.clone()),
        raw_ref: raw,
        decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
        decode_status: DecodeStatus::Decoded,
        observation_level: None,
        observed_at: Some(chrono::Utc::now()),
        received_commit: operation.prepared_commit,
    };
    store.record_external_evidence(
        operation_id,
        attempt.attempt_id,
        evidence,
        outcome,
        effect,
    )
}

/// The operation of a frozen input.
fn frozen_input(store: &Store, operation: &OperationRecord) -> Option<serde_json::Value> {
    serde_json::from_slice(&store.cas.read_object(&operation.final_input_ref.digest).ok()?).ok()
}

/// Whether the operation could change neither the browser nor a site.
fn reads_only(store: &Store, operation: &OperationRecord) -> bool {
    let op = frozen_input(store, operation).and_then(|input| input.get("op")?.as_str().map(str::to_string));
    match (operation.operation_name.as_str(), op.as_deref()) {
        ("browser.control", _) => true,
        ("browser.identity", Some(op)) => op != "import_state",
        ("browser.page", Some(op)) => matches!(op, "observe" | "tabs" | "downloads"),
        ("browser.session", Some(op)) => op == "list",
        _ => false,
    }
}

/// Recover the live session an armed operation belongs to. The frozen input
/// was sealed into the operation before any external effect, so it is the
/// one trustworthy source of the session/profile identity; caller text is
/// never trusted. A session open names only its profile, so the live
/// session is resolved through the profile's current session.
fn resolve_reconcile_session(
    provider: &Arc<BrowserProvider>,
    operation: &OperationRecord,
) -> Option<Arc<super::BrowserSession>> {
    let frozen = frozen_input(provider.store(), operation)?;
    if let Some(session_id) = frozen.get("session_id").and_then(|value| {
        value
            .as_str()
            .and_then(|text| text.parse::<EntityId>().ok())
            .or_else(|| None)
    }) {
        return provider.session(session_id).ok();
    }
    let profile_id = frozen.get("profile_id").and_then(|value| value.as_str())?;
    let state = provider.state();
    state
        .sessions
        .values()
        .find(|session| session.profile_id == profile_id)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::super::protocol::fault;
    use super::*;

    /// Only a command that was sent and never answered keeps an operation
    /// open. Every other error settles it with the reason.
    #[test]
    fn provider_errors_settle_unless_a_sent_command_was_lost() {
        use EffectStatus::{None, Partial, Unknown};
        for (error, changes, effect) in [
            (anyhow!("unknown tab tab-9"), true, None),
            (fault(FaultStage::NotSent, "the connection is closed"), true, None),
            (fault(FaultStage::Refused, "invalid argument"), true, None),
            (fault(FaultStage::Answered, "target crashed"), true, Partial),
            (fault(FaultStage::Lost, "no answer"), true, Unknown),
            (fault(FaultStage::Lost, "no answer"), false, None),
        ] {
            let text = error.to_string();
            let outcome = BrowserOutcome::failed(&error.context("navigate"), changes);
            assert_eq!(outcome.effect, effect, "{text}");
            assert_eq!(outcome.outcome == OperationOutcome::Interrupted, effect == Unknown, "{text}");
            assert!(outcome.normalized["detail"].as_str().unwrap().contains(&text), "{}", outcome.normalized);
        }
    }
}
