//! WebSocket handler — versioned UI DTOs over the real subject inbox/outbox.
//! one subject timeline; transport admission is not durable acceptance.
//!
//! One socket serves four durable lanes, all cursor-replayable from the
//! ledger: committed timeline parts (post-S1), public-text stream parts
//! (pre-S1, only when a real producer is wired — never faked), validated
//! semantic documents derived from committed text, and web input
//! receipts/views. Capability facts are negotiated per connection.
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

use axum::{
    extract::{
        Extension, Query,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    response::{IntoResponse, Response},
    http::{HeaderMap, StatusCode, Uri, header},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use shenko_store::Store;
use shenko_store::intents::CommittedPosition;
use shenko_store::output_parts::InspectStreamIdentity;
use shenko_subject::outbox::OutboxMessage;
use shenko_types::ids::EntityId;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::input::{
    ActionSubmission, InputReceipt, SubmissionStage, SubmissionView, UserSubmission,
    WebInputService, WithdrawRequest,
};
use crate::presentation::{
    ClientSurfaceFacts, DegradedDocument, PresentationService, SurfaceCapabilities, degrade,
};
use crate::stream::StreamSink;

/// One committed part on the subject timeline. `observed_at` is the transport
/// observation time, not a fabricated durable-commit wall clock. `terminal`
/// marks the final chunk of the part (set on committed messages; stream
/// chunks carry their own `terminal` flag in the stream DTO).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_content: Option<bool>,
    pub schema_version: u32,
    #[serde(rename = "type")]
    pub kind: String,
    pub role: String,
    pub content: String,
    pub message_id: String,
    pub part_id: String,
    pub part_revision: String,
    pub chunk_seq: u64,
    pub committed_only: bool,
    pub observed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    pub step: u64,
    pub step_id: String,
    pub commit_ref: String,
    /// Receiving-ledger replay position; `commit_ref` may name a foreign source.
    pub commit_seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
}

/// The text part identity shared by the committed projection and the stream
/// sink: `message_id` is the step id, `part_id` names the part within it.
pub use shenko_subject::outbox::TEXT_PART_ID;

fn committed_timeline_message(out: OutboxMessage, replayed: bool) -> TimelineMessage {
    let step_id = out.step_id.to_string();
    let commit_ref = out.commit_ref.to_string();
    TimelineMessage {
        web_content: match out.kind.as_str() { "web_content" => Some(true), "inspect_content" => Some(false), _ => None },
        schema_version: 2,
        kind: "timeline_part".to_string(),
        role: "subject".to_string(),
        content: out.text,
        message_id: step_id.clone(),
        part_id: TEXT_PART_ID.to_owned(),
        part_revision: commit_ref.clone(),
        chunk_seq: 0,
        committed_only: true,
        // Never stamp `Utc::now()` onto replayed historical steps on reload;
        // persisted step timestamps come from `/api/steps` (or future Outbox).
        observed_at: if replayed { String::new() } else { Utc::now().to_rfc3339() },
        recorded_at: None,
        step: out.step,
        step_id,
        commit_ref,
        commit_seq: out.replay_seq,
        terminal: Some(true),
        stream_id: out.origin.stream_id.map(|id| id.to_string()),
        request_id: out.origin.request_id.map(|id| id.to_string()),
        attempt_id: out.origin.attempt_id.map(|id| id.to_string()),
    }
}

/// Build the committed-decision message(s) for one step.
///
/// The committed message always carries the FULL text at chunk_seq 0: every
/// client, live or replaying, ends with the whole committed truth through the
/// parts cursor alone. Clients that already received streamed chunks absorb
/// this message as the S1 binding (commit_ref/step/step_id) instead of
/// re-appending — chunk_seq 0 sits below their part cursor, so absorption is
/// idempotent in both delivery orders. No remainder arithmetic happens here;
/// the only reconciliation is divergence reporting: if the durably stored
/// streamed prefix does not match the committed text, a corrected part under
/// a distinct identity follows the base message so clients replace rather
/// than append.
fn committed_timeline_messages(state: &WsState, out: OutboxMessage, replayed: bool) -> Vec<TimelineMessage> {
    let mut base = committed_timeline_message(out.clone(), replayed);
    let Some(store) = state.read_store() else {
        return vec![base];
    };
    let Some(subject_id) = state.subject_id else {
        return vec![base];
    };
    base.recorded_at = store.step_timestamps(out.step_id).ok().flatten().and_then(|(_, at)| at);
    if out.commit_ref.ledger_id == store.ledger.ledger_id() {
        base.commit_seq = out.commit_ref.seq.0;
    }
    match store.output_part_state(subject_id, out.step_id, TEXT_PART_ID, out.origin) {
        Ok(Some(position)) if !out.text.starts_with(position.content.as_str()) => {
            // Streamed content diverges from the committed decision text —
            // a producer contract violation. The committed truth wins under
            // a corrected part identity so clients replace, not append.
            // A replay repeats what was reported when the step was committed.
            if !replayed {
                warn!(step = out.step, "streamed part diverges from committed text; emitting corrected part");
            }
            base.part_id = format!("{TEXT_PART_ID}@{}", base.commit_ref);
            vec![base]
        }
        Ok(_) => vec![base],
        Err(error) => {
            warn!(%error, "output part state unreadable; committed message emitted without reconciliation");
            vec![base]
        }
    }
}

/// Documents derived from one committed output, degraded for this surface.
#[derive(Debug, Clone, Serialize)]
struct DocumentMessage {
    schema_version: u32,
    #[serde(rename = "type")]
    kind: &'static str,
    source_step_id: String,
    source_commit: String,
    degraded: DegradedDocument,
}

/// Serialize one committed output's documents for a specific capability
/// surface. Used both for the live projection and for re-degrading the newest
/// surface after a `client_hello` renegotiation.
fn degraded_document_messages(
    documents: Vec<crate::presentation::ExtractedDocument>,
    caps: &SurfaceCapabilities,
) -> Vec<serde_json::Value> {
    documents
        .into_iter()
        .map(|extracted| {
            serde_json::to_value(DocumentMessage {
                schema_version: 1,
                kind: "document",
                source_step_id: extracted.source_step_id.to_string(),
                source_commit: extracted.source_commit.to_string(),
                degraded: degrade(&extracted.document, caps),
            })
        })
        .filter_map(Result::ok)
        .collect()
}

/// The failures and then the documents of one committed output.
fn document_messages(
    (documents, errors): (Vec<crate::presentation::ExtractedDocument>, Vec<crate::presentation::DocumentExtractionError>),
    caps: Option<&SurfaceCapabilities>,
) -> Vec<serde_json::Value> {
    let mut messages: Vec<_> = errors.into_iter().filter_map(|error| serde_json::to_value(DocumentErrorMessage {
        schema_version: 1,
        kind: "document_error",
        source_step_id: error.source_step_id.to_string(),
        source_commit: error.source_commit.to_string(),
        reason: error.reason,
    }).ok()).collect();
    if let Some(caps) = caps {
        messages.extend(degraded_document_messages(documents, caps));
    }
    messages
}

#[derive(Debug, Clone, Serialize)]
struct DocumentErrorMessage {
    schema_version: u32,
    #[serde(rename = "type")]
    kind: &'static str,
    source_step_id: String,
    source_commit: String,
    reason: String,
}

/// Server notice that an uncommitted in-flight stream belongs to a step that
/// retired, reset, or was superseded by a branch fork. Raw `subject_output_parts`
/// rows stay intact on disk; the UI stops presenting them as live output.
#[derive(Debug, Clone, Serialize)]
struct StreamRetiredMessage {
    schema_version: u32,
    #[serde(rename = "type")]
    kind: &'static str,
    message_id: String,
    reason: &'static str,
    request_id: EntityId,
    attempt_id: EntityId,
    stream_id: EntityId,
}

/// Lightweight ledger-change notification so open browsers refresh `/api/tasks`
/// and `/api/conversations` promptly when background tasks or publications
/// settle, even when no new subject step commits.
#[derive(Debug, Clone, Serialize)]
struct TasksChangedMessage {
    schema_version: u32,
    #[serde(rename = "type")]
    kind: &'static str,
    /// Moves when a work's record moves, so a reader lists works only then.
    #[serde(skip_serializing_if = "Option::is_none")]
    works_revision: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamStepDisposition {
    /// No subject head exists (standalone stream fixture); preserve raw replay.
    Emit,
    /// Step is the current branch's actively in-flight step; stream live.
    EmitLive,
    /// Step is already committed, retired, retry-pending, or on an older branch;
    /// suppress live `stream_part` replay (committed steps arrive via `recv_committed`).
    Suppress,
}

pub(crate) fn stream_part_disposition(
    store: &shenko_store::Store,
    subject_id: EntityId,
    origin: InspectStreamIdentity,
) -> StreamStepDisposition {
    use shenko_types::subject::SubjectStepState;
    let Ok((head, current_step)) = store.load_subject(subject_id) else {
        return StreamStepDisposition::Emit;
    };
    if origin.message == head.next_step_id
        && matches!(current_step.state, SubjectStepState::AwaitingModel | SubjectStepState::ResultRecorded)
        && current_step.active_request_id == Some(origin.request)
        && match current_step.active_attempt_id {
            Some(id) => id == origin.attempt,
            None => store.subject_request_attempt(origin.request).ok().flatten().is_some_and(|a|
                a.agent_id == subject_id && a.step_id == origin.message && a.attempt_id == origin.attempt),
        }
    {
        StreamStepDisposition::EmitLive
    } else {
        StreamStepDisposition::Suppress
    }
}

/// Whether a previously-live streamed step is now retired/superseded (not
/// committed on the current branch) and therefore needs an explicit
/// `stream_retired` notice to clear live browsers without reload.
fn is_stream_retired_or_superseded(
    store: &shenko_store::Store,
    subject_id: EntityId,
    origin: InspectStreamIdentity,
) -> Option<&'static str> {
    use shenko_types::subject::SubjectStepState;
    let Ok((head, current_step)) = store.load_subject(subject_id) else {
        return None;
    };
    let step_id = origin.message;
    if step_id == head.next_step_id {
        return match current_step.state {
            SubjectStepState::Retired => Some("retired"),
            SubjectStepState::RetryPending => Some("retry_pending"),
            _ if current_step.active_request_id.is_some_and(|id| id != origin.request) => Some("attempt_superseded"),
            _ => None,
        };
    }
    match store.get_step(&head.branch_id, step_id) {
        Ok(Some(step)) if step.state == SubjectStepState::Committed => None,
        Ok(Some(step)) if step.state == SubjectStepState::Retired => Some("retired"),
        Ok(Some(_)) => Some("superseded"),
        Ok(None) => Some("branch_superseded"),
        Err(_) => None,
    }
}

/// Structured supervisor observation of why the subject loop is not advancing.
/// Keeps a concise human-readable `summary` separate from machine/diagnostic
/// fields so UIs can present clear copy by default and fold diagnostics cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubjectBlockedState {
    /// Machine category: `"model_unavailable"`, `"model_rejected"`,
    /// `"model_unconfigured"`, `"paused"`, `"pause_requested"`, `"disk_low"`,
    /// `"step_incomplete"`, or `"other"`.
    pub kind: String,
    /// Visual severity hint: `"warning"`, `"neutral"`, or `"error"`.
    pub severity: String,
    /// Concise human-readable summary sentence (also exposed as `blocked_reason`).
    pub summary: String,
    /// Whether incoming messages are still accepted and durably saved.
    pub ingress_available: bool,
    /// Whether the runtime resumes automatically once the condition clears.
    pub auto_resume: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_recovery_probe_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_failures: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_blocked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_no: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_changes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watchdog_checks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_eligibility: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_mib: Option<u64>,
}

impl SubjectBlockedState {
    pub fn new(kind: impl Into<String>, severity: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            severity: severity.into(),
            summary: summary.into(),
            ingress_available: true,
            auto_resume: true,
            retry_after: None,
            next_recovery_probe_after: None,
            generation_failures: None,
            generation_blocked: None,
            pause_state: None,
            step_no: None,
            record_revision: None,
            observed_changes: None,
            watchdog_checks: None,
            model_eligibility: None,
            free_mib: None,
            required_mib: None,
        }
    }
}

/// Live facts shared by the WS layer and the read-only `/api/self` endpoint.
#[derive(Debug)]
pub struct LiveStatus {
    connections: AtomicUsize,
    wired: AtomicBool,
    /// Unix seconds of the last observed subject outbox message; -1 = never.
    last_outbox_unix: AtomicI64,
    /// Step number carried by the last observed outbox message; -1 = unknown.
    last_step: AtomicI64,
    /// A direct supervisor observation, not inferred from silence or recency.
    subject_blocked: std::sync::RwLock<Option<SubjectBlockedState>>,
}

impl LiveStatus {
    pub fn new() -> Self {
        Self {
            connections: AtomicUsize::new(0),
            wired: AtomicBool::new(false),
            last_outbox_unix: AtomicI64::new(-1),
            last_step: AtomicI64::new(-1),
            subject_blocked: std::sync::RwLock::new(None),
        }
    }

    pub fn set_wired(&self, wired: bool) {
        self.wired.store(wired, Ordering::Relaxed);
    }

    pub fn is_wired(&self) -> bool {
        self.wired.load(Ordering::Relaxed)
    }

    pub fn set_subject_blocked_state(&self, state: Option<SubjectBlockedState>) {
        *self.subject_blocked.write().unwrap_or_else(std::sync::PoisonError::into_inner) = state;
    }

    pub fn subject_blocked_state(&self) -> Option<SubjectBlockedState> {
        self.subject_blocked.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    pub fn subject_blocked(&self) -> Option<String> {
        self.subject_blocked_state().map(|state| state.summary)
    }

    pub fn connection_added(self: &Arc<Self>) -> ConnectionGuard {
        self.connections.fetch_add(1, Ordering::Relaxed);
        ConnectionGuard { live: Arc::clone(self) }
    }

    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    /// Record observation of a committed thought, not a claim that the subject
    /// is currently thinking, idle, online, or holding an inference slot.
    pub fn record_outbox(&self, step: u64) {
        self.last_step.store(step as i64, Ordering::Relaxed);
        self.last_outbox_unix.store(Utc::now().timestamp(), Ordering::Relaxed);
    }

    /// Seed the persisted committed step number on startup/reopen without
    /// fabricating a live observation timestamp.
    pub fn seed_committed_step(&self, step: u64) {
        if step == 0 {
            return;
        }
        let target = step as i64;
        let _ = self.last_step.fetch_max(target, Ordering::Relaxed);
    }

    pub fn last_step(&self) -> Option<u64> {
        match self.last_step.load(Ordering::Relaxed) {
            s if s < 0 => None,
            s => Some(s as u64),
        }
    }

    pub fn last_outbox_observed_at(&self) -> Option<chrono::DateTime<Utc>> {
        match self.last_outbox_unix.load(Ordering::Relaxed) {
            seconds if seconds < 0 => None,
            seconds => chrono::DateTime::from_timestamp(seconds, 0),
        }
    }

    pub fn seconds_since_activity(&self) -> Option<i64> {
        match self.last_outbox_unix.load(Ordering::Relaxed) {
            t if t < 0 => None,
            t => Some(Utc::now().timestamp().saturating_sub(t)),
        }
    }
}

impl Default for LiveStatus {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
pub struct ConnectionGuard {
    live: Arc<LiveStatus>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.live.connections.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct WsState {
    pub subject_tx: std::sync::Arc<broadcast::Sender<TimelineMessage>>,
    pub outbox_tx: Option<std::sync::Arc<broadcast::Sender<OutboxMessage>>>,
    pub live: Arc<LiveStatus>,
    pub store: Option<Arc<Store>>,
    // UiServer attaches the store after construction. Bind its view on first
    // use, before the socket starts polling, and share it with older pages.
    read_store: OnceLock<Arc<Store>>,
    /// Real genesis subject identity shared with `/api/self`; never a browser-
    /// supplied actor or a hard-coded "primary" alias.
    pub subject_id: Option<EntityId>,
    /// Durable web input service. Present iff store + subject are.
    pub input: Option<Arc<WebInputService>>,
    /// Rich presentation service: document validation, degradation, caps.
    pub presentation: Option<Arc<PresentationService>>,
    /// Durable stream sink. Absent = no real producer wired; the UI then
    /// honestly reports streaming:false and never fabricates chunks.
    pub stream: Option<Arc<StreamSink>>,
    /// Live physical resource-domain diagnostics; absent means unprobed.
    pub capacity: Option<shenko_broker::BrokerHandle>,
    /// Identifies this process to its clients. The replay fills the document
    /// cache that validates actions, so a cursor is valid in one process only.
    pub replay_epoch: EntityId,
}

/// Committed steps in the first replay and in each older page.
const TIMELINE_PAGE: usize = 64;
/// A browser that missed more steps than this starts again from the newest page.
const RESUME_STEPS: usize = 256;

/// The start of one connection's committed lane.
#[derive(Debug, Default, PartialEq, Eq)]
struct LaneStart {
    cursor: (u64, Option<EntityId>),
    /// The browser keeps what it holds and the lane continues it.
    resumed: bool,
    /// The oldest step that the lane sends, when the ledger holds older ones.
    floor: Option<CommittedPosition>,
}

/// The last committed step a reconnecting browser holds, from the `/ws` query.
#[derive(Debug, Clone, Deserialize)]
struct ResumeCursor {
    branch: EntityId,
    epoch: EntityId,
    after_seq: u64,
    after_step: EntityId,
}

impl WsState {
    fn read_store(&self) -> Option<&Arc<Store>> {
        let store = self.store.as_ref()?;
        Some(self.read_store.get_or_init(|| {
            // build_router already supplies a read view. Direct users of
            // ws_state() can still have the writer here.
            if store.ledger.writer_is_open() { store.read_view() } else { Arc::clone(store) }
        }))
    }

    pub(crate) fn timeline_head(&self) -> Option<(EntityId, EntityId)> {
        let (head, _) = self.read_store()?.load_subject(self.subject_id?).ok()?;
        Some((EntityId(head.branch_id.0), head.next_step_id))
    }

    /// Where the committed lane starts: after the client's last step when this
    /// process issued that position for the current branch and few steps followed
    /// it, otherwise at the newest page. A page never starts at the first step
    /// because the ledger holds thousands of them.
    fn replay_start(&self, resume: Option<ResumeCursor>, branch: Option<EntityId>) -> LaneStart {
        let newest = self.read_store().zip(self.subject_id).map_or_else(Vec::new, |(store, subject)|
            store.committed_positions_before(subject, None, RESUME_STEPS).unwrap_or_else(|error| {
                warn!(%error, "newest committed steps unavailable");
                Vec::new()
            }));
        if let Some(resume) = resume
            && Some(resume.branch) == branch && resume.epoch == self.replay_epoch
            && newest.iter().any(|at| at.step_id == resume.after_step && at.seq == resume.after_seq) {
            return LaneStart { cursor: (resume.after_seq, Some(resume.after_step)), resumed: true, floor: None };
        }
        match newest.get(TIMELINE_PAGE) {
            Some(before) => LaneStart { cursor: (before.seq, Some(before.step_id)), resumed: false,
                floor: newest.get(TIMELINE_PAGE - 1).copied() },
            None => LaneStart::default(),
        }
    }

    /// The committed steps just before a position, oldest first, as the same
    /// messages the live lane sends.
    fn timeline_page(&self, caps: Option<&SurfaceCapabilities>, before: CommittedPosition) -> anyhow::Result<serde_json::Value> {
        let (Some(store), Some(subject)) = (self.read_store(), self.subject_id) else {
            anyhow::bail!("no committed timeline on this connection");
        };
        let mut positions = store.committed_positions_before(subject, Some(before), TIMELINE_PAGE + 1)?;
        let more = positions.len() > TIMELINE_PAGE;
        positions.truncate(TIMELINE_PAGE);
        let floor = if more { positions.last().copied() } else { None };
        positions.reverse();
        let mut items = Vec::new();
        for out in shenko_subject::outbox::committed_at(store, subject, &positions)? {
            let documents = self.presentation.as_ref()
                .map(|presentation| presentation.project_older(&out.text, out.step_id, out.commit_ref));
            for message in committed_timeline_messages(self, out, true) {
                items.push(serde_json::to_value(message)?);
            }
            if let Some(extracted) = documents {
                items.extend(document_messages(extracted, caps));
            }
        }
        Ok(serde_json::json!({ "floor": floor, "items": items }))
    }

    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            subject_tx: std::sync::Arc::new(tx),
            outbox_tx: None,
            live: Arc::new(LiveStatus::new()),
            store: None,
            read_store: OnceLock::new(),
            subject_id: None,
            input: None,
            presentation: None,
            stream: None,
            capacity: None,
            replay_epoch: EntityId::new(),
        }
    }

    pub fn with_capacity(mut self, capacity: shenko_broker::BrokerHandle) -> Self {
        self.capacity = Some(capacity);
        self
    }

    pub fn with_outbox(mut self, outbox_tx: broadcast::Sender<OutboxMessage>) -> Self {
        self.outbox_tx = Some(std::sync::Arc::new(outbox_tx));
        self
    }

    pub fn with_input(mut self, input: Arc<WebInputService>) -> Self {
        self.input = Some(input);
        self
    }

    pub fn with_presentation(mut self, presentation: Arc<PresentationService>) -> Self {
        self.presentation = Some(presentation);
        self
    }

    pub fn with_stream(mut self, stream: Arc<StreamSink>) -> Self {
        self.stream = Some(stream);
        self
    }

    pub fn broadcast(&self, msg: TimelineMessage) {
        let _ = self.subject_tx.send(msg);
    }
}

impl Default for WsState {
    fn default() -> Self {
        Self::new()
    }
}

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    Extension(state): Extension<WsState>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if !browser_origin_matches_host(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let resume = Query::<ResumeCursor>::try_from_uri(&uri).ok().map(|Query(resume)| resume);
    ws.on_upgrade(move |socket| handle_socket(socket, state, resume))
}

fn browser_origin_matches_host(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        // Non-browser fixture clients do not necessarily send Origin. Browser
        // cross-origin WebSocket requests always carry it and fail closed here.
        return true;
    };
    let Some(host) = headers.get(header::HOST).and_then(|value| value.to_str().ok()) else {
        return false;
    };
    origin
        .to_str()
        .ok()
        .and_then(|value| value.parse::<axum::http::Uri>().ok())
        .and_then(|uri| uri.authority().map(|authority| authority.as_str().eq_ignore_ascii_case(host)))
        .unwrap_or(false)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmissionQuery {
    schema_version: u32,
    #[serde(rename = "type")]
    kind: String,
    submission_id: String,
    subject_id: String,
    // Client-scoped attempt counter; echoed back, never trusted as ordering
    // or identity on the server side.
    #[serde(default)]
    send_epoch: Option<u64>,
}

#[derive(Deserialize)]
struct ClientHello {
    schema_version: u32,
    #[serde(rename = "type")]
    kind: String,
    #[serde(flatten)]
    facts: ClientSurfaceFacts,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectSubscription {
    schema_version: u32,
    #[serde(rename = "type")]
    kind: String,
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct TimelineBefore {
    schema_version: u32,
    #[serde(rename = "type")]
    kind: String,
    before: CommittedPosition,
}

#[derive(Default)]
struct SocketStats {
    sent: u64,
    subject_lag: u64,
    committed_lag: u64,
    stream_lag: u64,
}

#[derive(Debug, thiserror::Error)]
#[error("{branch} {detail:?}")]
struct Disconnect {
    branch: &'static str,
    code: Option<u16>,
    detail: Option<String>,
}

impl Disconnect {
    fn peer(frame: Option<CloseFrame>) -> Self {
        Self { branch: "peer_close", code: frame.as_ref().map(|f| f.code), detail: frame.map(|f| f.reason.to_string()) }
    }

    fn failure(branch: &'static str, error: impl std::fmt::Display) -> Self {
        Self { branch, code: None, detail: Some(error.to_string()) }
    }
}

async fn handle_socket(mut socket: WebSocket, state: WsState, resume: Option<ResumeCursor>) {
    let id = Uuid::new_v4();
    let started = std::time::Instant::now();
    info!(%id, "ws client connected");
    let _connection = state.live.connection_added();
    let mut stats = SocketStats::default();
    let end = match serve_socket(&mut socket, state, resume, &mut stats).await {
        Ok(frame) => Disconnect::peer(frame),
        Err(error) => error,
    };
    info!(%id, branch = end.branch, code = end.code, reason = ?end.detail,
        elapsed_ms = started.elapsed().as_millis() as u64, sent = stats.sent,
        subject_lag = stats.subject_lag, committed_lag = stats.committed_lag, stream_lag = stats.stream_lag,
        "ws disconnected");
}

async fn serve_socket(
    socket: &mut WebSocket, state: WsState, resume: Option<ResumeCursor>, stats: &mut SocketStats,
) -> Result<Option<CloseFrame>, Disconnect> {
    let mut rx = state.subject_tx.subscribe();
    let mut outbox_rx = state.outbox_tx.as_ref().map(|tx| tx.subscribe());
    let mut stream_rx = state.stream.as_ref().map(|sink| sink.subscribe());

    // Per-connection capability facts. Revision 0 = server baseline before
    // the client attests its display facts; a client_hello renegotiates.
    let mut caps = state.presentation.as_ref().map(|presentation| {
        presentation
            .capability_provider()
            .capabilities_for(&ClientSurfaceFacts::default(), 0)
    });
    let mut caps_revision = 0u64;

    let head = state.timeline_head();
    // 先取坐标，再发 hello。浏览器收到 hello 会读取快照，这样连接间隙的收件也能追回。
    let subject_store = state.read_store().zip(state.subject_id);
    // Submission lookups also traverse the lineage. Keep the service with
    // the real inbox and writer exclusively for submit/action/withdraw.
    let input_reader = state.input.as_ref().map(|input| match (subject_store, &state.presentation) {
        (Some((store, subject)), Some(presentation)) =>
            WebInputService::new(Arc::clone(store), subject, None, Arc::clone(presentation)),
        _ => Arc::clone(input),
    });
    let mut inbox_revision = subject_store.and_then(|(store, id)| store.conversation_inbox_revision(id).ok());
    let mut last_read_model_fp = subject_store.and_then(|(store, id)| store.trajectory_revision(id).ok());
    let start = state.replay_start(resume, head.map(|(branch, _)| branch));
    let hello = serde_json::json!({
        "schema_version": 2,
        "type": "hello",
        "timeline": { "resumed": start.resumed, "floor": start.floor },
        "subject_id": state.subject_id,
        "branch_id": head.map(|(branch, _)| branch),
        "active_step_id": head.map(|(_, step)| step),
        "replay_epoch": state.replay_epoch,
        "server_version": env!("CARGO_PKG_VERSION"),
        "capabilities": {
            "append": state.input.is_some(),
            "steer": state.input.is_some(),
            "withdraw": state.input.is_some(),
            "actions": state.input.is_some() && state.presentation.is_some(),
            "documents": state.presentation.is_some(),
            "attachments": state.input.is_some(),
            "durable_input_receipts": state.input.is_some(),
            "committed_replay": state.read_store().is_some() && state.subject_id.is_some(),
            "streaming": state.stream.is_some(),
        },
        "surface": caps,
    });
    send_json(socket, &mut stats.sent, "hello", &hello).await?;

    let mut identity_revision: Option<u64> = None;
    let mut committed = CommittedLane::new(start.cursor);
    // Newest committed output observed by this connection. A later
    // `client_hello` re-degrades its documents for the renegotiated surface,
    // so a richer client is not left holding the baseline fallback.
    let mut last_committed: Option<OutboxMessage> = None;
    let mut stream_cursor = match (state.read_store(), state.subject_id) {
        (Some(store), Some(subject)) => store.live_output_replay_start(subject).unwrap_or_else(|error| {
            warn!(%error, "live replay start unavailable; replaying durable stream from beginning");
            None
        }),
        _ => None,
    };
    let mut older: Option<tokio::task::JoinHandle<serde_json::Value>> = None;
    let mut loaded = None;
    let mut inspect_enabled = false;
    let mut inspect_cursor = 0;
    let mut inspect_ready = false;
    let mut inspect_wake = state.stream.as_ref().map(|sink| sink.subscribe_reasoning());
    let mut live_tools = state.stream.as_ref().map(|sink| sink.subscribe_tool_calls());
    let mut tool_cursor = crate::stream::LiveToolCursor::default();
    let mut stream_history = std::collections::VecDeque::new();
    let mut active_stream_messages = std::collections::HashSet::<InspectStreamIdentity>::new();
    let mut state_poll = tokio::time::interval(std::time::Duration::from_millis(1000));
    state_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The receivers below are rebuilt on every loop wakeup. Their idle poll
    // deadlines live here, so a wakeup from another branch does not re-run
    // the ledger reads before the poll interval has passed.
    let mut stream_poll_at = tokio::time::Instant::now();
    // 让空闲连接也有流量。慢读或后台标签页不会因错过一次 Pong 被主动踢下线。
    let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(20));
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    keepalive.tick().await;
    loop {
        tokio::select! {
            _ = keepalive.tick() => {
                socket.send(Message::Ping(Default::default())).await.map_err(|e| Disconnect::failure("ping", e))?;
            }
            msg = rx.recv() => {
                match msg {
                    Ok(m) => send_json(socket, &mut stats.sent, "subject", &m).await?,
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        note_lag(&mut stats.subject_lag, "subject", n);
                        committed.poll_at = tokio::time::Instant::now();
                    }
                    Err(broadcast::error::RecvError::Closed) => return Err(Disconnect::failure("subject", "channel closed")),
                }
            }
            out = recv_committed(&state, &mut committed, &mut outbox_rx, &mut stats.committed_lag) => {
                match out? {
                    // The durable replay drained for this connection: tell the
                    // client so it may show counts that sum the whole history.
                    CommittedReplay::CaughtUp => {
                        let note = serde_json::json!({ "schema_version": 2, "type": "replay_caught_up" });
                        send_json(socket, &mut stats.sent, "replay_caught_up", &note).await?;
                    }
                    CommittedReplay::Message(boxed, replayed) => {
                        let out = *boxed;
                        active_stream_messages.retain(|origin| origin.message != out.step_id);
                        if out.identity_revision.is_some() && out.identity_revision != identity_revision {
                            identity_revision = out.identity_revision;
                            let note = serde_json::json!({ "type": "identity", "revision": identity_revision });
                            send_json(socket, &mut stats.sent, "identity", &note).await?;
                        }
                        if replayed {
                            state.live.seed_committed_step(out.step);
                        } else {
                            state.live.record_outbox(out.step);
                        }
                        // Documents derive from the same committed text and
                        // follow the part message; degradation uses this
                        // connection's current capability facts.
                        last_committed = Some(out.clone());
                        let documents = state.presentation.as_ref()
                            .map(|presentation| presentation.project(&out.text, out.step_id, out.commit_ref));
                        for message in committed_timeline_messages(&state, out, replayed) {
                            send_json(socket, &mut stats.sent, "timeline_part", &message).await?;
                        }
                        for payload in documents.map(|extracted| document_messages(extracted, caps.as_ref())).unwrap_or_default() {
                            send_json(socket, &mut stats.sent, "document", &payload).await?;
                        }
                    }
                }
            }
            chunk = recv_stream(&state, &mut stream_cursor, &mut stream_history, &mut stream_poll_at, &mut stream_rx, &mut stats.stream_lag) => {
                let chunk = chunk?;
                let origin = InspectStreamIdentity { message: chunk.part.message_id, request: chunk.part.request_id,
                    attempt: chunk.part.attempt_id, stream: chunk.part.stream_id };
                let disposition = match (state.read_store(), state.subject_id) {
                    (Some(store), Some(subject_id)) => {
                        stream_part_disposition(store, subject_id, origin)
                    }
                    _ => StreamStepDisposition::Emit,
                };
                if disposition == StreamStepDisposition::Suppress {
                    continue;
                }
                if disposition == StreamStepDisposition::EmitLive {
                    active_stream_messages.insert(origin);
                }
                send_json(socket, &mut stats.sent, "stream_part", &crate::stream::StreamChunkDto::from(chunk)).await?;
            }
            _ = async {
                match &mut older {
                    Some(page) => loaded = Some(page.await),
                    None => std::future::pending().await,
                }
            } => {
                older = None;
                let Some(page) = loaded.take() else { continue };
                let page = page.unwrap_or_else(|error| serde_json::json!({
                    "schema_version": 2, "type": "timeline_page", "error": error.to_string() }));
                send_json(socket, &mut stats.sent, "timeline_page", &page).await?;
            }
            _ = async {
                if !inspect_ready {
                    match &mut inspect_wake {
                        Some(rx) => { let _ = rx.changed().await; }
                        None => std::future::pending::<()>().await,
                    }
                }
            }, if inspect_enabled => {
                inspect_ready = false;
                if let (Some(store), Some(subject)) = (state.read_store(), state.subject_id) {
                    let result = store.live_inspect_reasoning_after(subject, inspect_cursor);
                    match result {
                        Ok(parts) => {
                            inspect_ready = parts.len() == 64;
                            for part in parts {
                                let commit_ref = shenko_types::commit::CommitRef::new(store.ledger.ledger_id(),
                                    shenko_types::ids::LedgerSeq(part.commit_seq));
                                let frame = serde_json::json!({"type":"inspect_reasoning", "schema_version":2,
                                    "part":part, "commit_ref":commit_ref.to_string()});
                                send_json(socket, &mut stats.sent, "inspect_reasoning", &frame).await?;
                                active_stream_messages.insert(InspectStreamIdentity { message: part.message_id, request: part.request_id,
                                    attempt: part.attempt_id, stream: part.stream_id });
                                inspect_cursor = part.commit_seq;
                            }
                        }
                        Err(error) => warn!(%error, "Inspect reasoning replay unavailable"),
                    }
                }
            }
            _ = async {
                match &mut live_tools {
                    Some(rx) => { let _ = rx.changed().await; }
                    None => std::future::pending::<()>().await,
                }
            }, if inspect_enabled => {
                let frames = live_tools.as_mut().map(|rx| {
                    let live = rx.borrow_and_update();
                    (live.origin, tool_cursor.frames(&live))
                });
                if let Some((Some(origin), frames)) = frames && !frames.is_empty() {
                    // A step that already committed or was superseded shows its own record.
                    let live = matches!((state.read_store(), state.subject_id), (Some(store), Some(subject))
                        if stream_part_disposition(store, subject, origin) == StreamStepDisposition::EmitLive);
                    if live {
                        active_stream_messages.insert(origin);
                        for frame in frames {
                            send_json(socket, &mut stats.sent, "inspect_tool_call", &frame).await?;
                        }
                    }
                }
            }
            _ = state_poll.tick(), if state.read_store().is_some() && state.subject_id.is_some() => {
                if let (Some(store), Some(subject_id)) = (state.read_store(), state.subject_id) {
                    if !active_stream_messages.is_empty() {
                        let retired: Vec<_> = active_stream_messages.iter()
                            .filter_map(|origin| {
                                is_stream_retired_or_superseded(store, subject_id, *origin)
                                    .map(|reason| (*origin, reason))
                            })
                            .collect();
                        for (origin, reason) in retired {
                            active_stream_messages.remove(&origin);
                            let notice = StreamRetiredMessage {
                                schema_version: 2,
                                kind: "stream_retired",
                                message_id: origin.message.to_string(),
                                request_id: origin.request,
                                attempt_id: origin.attempt,
                                stream_id: origin.stream,
                                reason,
                            };
                            send_json(socket, &mut stats.sent, "stream_retired", &notice).await?;
                        }
                    }
                    if let Ok(next) = store.conversation_inbox_revision(subject_id)
                        && inbox_revision != Some(next)
                    {
                        inbox_revision = Some(next);
                        let notice = serde_json::json!({ "schema_version": 2, "type": "conversations_changed" });
                        send_json(socket, &mut stats.sent, "conversations_changed", &notice).await?;
                    }
                    let next_fp = store.trajectory_revision(subject_id).ok();
                    if next_fp.is_some() && next_fp != last_read_model_fp {
                        last_read_model_fp = next_fp;
                        let notice = TasksChangedMessage {
                            schema_version: 2,
                            kind: "tasks_changed",
                            works_revision: store.artifact_records_revision().ok(),
                        };
                        send_json(socket, &mut stats.sent, "tasks_changed", &notice).await?;
                    }
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        debug!("ws recv {} bytes", text.len());
                        if let Ok(user_msg) = serde_json::from_str::<UserSubmission>(&text) {
                            let Some(input) = &state.input else {
                                let reply = InputReceipt {
                                    schema_version: 2,
                                    kind: "receipt",
                                    submission_id: user_msg.submission_id.clone(),
                                    stage: SubmissionStage::Unavailable,
                                    mode: Some(user_msg.mode),
                                    durability: None,
                                    event_id: None,
                                    accepted_commit: None,
                                    replayed: None,
                                    placement: None,
                                    detail: "持久输入服务不可用；未接纳，未生成新身份。".to_owned(),
                                };
                                send_json(socket, &mut stats.sent, "receipt", &reply).await?;
                                continue;
                            };
                            let reply = input.submit(&user_msg);
                            send_json(socket, &mut stats.sent, "receipt", &reply).await?;
                        } else if let Ok(query) = serde_json::from_str::<SubmissionQuery>(&text) {
                            let view = if query.schema_version == 2
                                && query.kind == "query_submission"
                                && !query.submission_id.is_empty()
                            {
                                match &input_reader {
                                    Some(input) => {
                                        let input = Arc::clone(input);
                                        let unavailable = SubmissionView::unavailable(&query.submission_id, query.send_epoch);
                                        tokio::task::spawn_blocking(move || input.get(&query.submission_id, &query.subject_id, query.send_epoch))
                                            .await.unwrap_or(unavailable)
                                    }
                                    None => SubmissionView {
                                        result: "temporarily_unavailable",
                                        ..SubmissionView::unavailable(&query.submission_id, query.send_epoch)
                                    },
                                }
                            } else {
                                SubmissionView {
                                    result: "not_admitted",
                                    ..SubmissionView::unavailable(&query.submission_id, query.send_epoch)
                                }
                            };
                            send_json(socket, &mut stats.sent, "submission_view", &view).await?;
                        } else if let Ok(withdraw) = serde_json::from_str::<WithdrawRequest>(&text) {
                            let view = match &state.input {
                                Some(input) => input.withdraw(&withdraw),
                                None => SubmissionView::unavailable(&withdraw.submission_id, None),
                            };
                            send_json(socket, &mut stats.sent, "withdraw", &view).await?;
                        } else if let Ok(action) = serde_json::from_str::<ActionSubmission>(&text) {
                            let reply = match (&state.input, &caps) {
                                (Some(input), Some(caps)) => input.submit_action(&action, caps),
                                _ => InputReceipt {
                                    schema_version: 2,
                                    kind: "receipt",
                                    submission_id: action.submission_id.clone(),
                                    stage: SubmissionStage::Rejected,
                                    mode: None,
                                    durability: None,
                                    event_id: None,
                                    accepted_commit: None,
                                    replayed: None,
                                    placement: None,
                                    detail: "动作服务不可用；未接纳。".to_owned(),
                                },
                            };
                            send_json(socket, &mut stats.sent, "action", &reply).await?;
                        } else if let Ok(query) = serde_json::from_str::<InspectSubscription>(&text)
                            && query.schema_version == 2 && query.kind == "inspect_subscription" {
                            inspect_enabled = query.enabled && state.read_store().is_some() && state.stream.is_some();
                            inspect_cursor = 0;
                            inspect_ready = inspect_enabled;
                            tool_cursor = Default::default();
                            if let Some(rx) = &mut live_tools { rx.mark_changed(); }
                        } else if let Ok(request) = serde_json::from_str::<TimelineBefore>(&text)
                            && request.schema_version == 2 && request.kind == "timeline_before" {
                            let (reader, caps) = (state.clone(), caps.clone());
                            older = Some(tokio::task::spawn_blocking(move || {
                                let mut page = reader.timeline_page(caps.as_ref(), request.before).unwrap_or_else(|error| {
                                    warn!(%error, "older timeline page unavailable");
                                    serde_json::json!({ "error": error.to_string() })
                                });
                                page["schema_version"] = 2.into();
                                page["type"] = "timeline_page".into();
                                page["before"] = serde_json::json!(request.before);
                                page
                            }));
                        } else if let Ok(hello) = serde_json::from_str::<ClientHello>(&text) {
                            if hello.schema_version == 2 && hello.kind == "client_hello" {
                                if let Some(presentation) = &state.presentation {
                                    caps_revision += 1;
                                    let next = presentation
                                        .capability_provider()
                                        .capabilities_for(&hello.facts, caps_revision);
                                    caps = Some(next.clone());
                                    let note = serde_json::json!({
                                        "schema_version": 2,
                                        "type": "capabilities",
                                        "surface": next,
                                    });
                                    send_json(socket, &mut stats.sent, "capabilities", &note).await?;
                                    // Renegotiation changes how documents may be
                                    // presented, so the newest committed surface
                                    // is re-degraded instead of leaving the client
                                    // with the baseline fallback it already got.
                                    // The client replaces by document_id; no
                                    // timeline part is resent and older surfaces
                                    // keep the degradation they were admitted with.
                                    if let Some(out) = &last_committed {
                                        let (documents, _) = presentation.project(
                                            &out.text,
                                            out.step_id,
                                            out.commit_ref,
                                        );
                                        for payload in degraded_document_messages(documents, &next) {
                                            send_json(socket, &mut stats.sent, "document", &payload).await?;
                                        }
                                    }
                                }
                            }
                        } else {
                            let submission_id = serde_json::from_str::<serde_json::Value>(&text)
                                .ok()
                                .and_then(|value| {
                                    value.get("submission_id")?.as_str().map(ToOwned::to_owned)
                                })
                                .unwrap_or_else(|| Uuid::new_v4().to_string());
                            let reply = InputReceipt {
                                schema_version: 2,
                                kind: "receipt",
                                submission_id,
                                stage: SubmissionStage::Rejected,
                                mode: None,
                                durability: None,
                                event_id: None,
                                accepted_commit: None,
                                replayed: None,
                                placement: None,
                                detail: "无效或未知字段的输入协议；未接纳输入。".to_owned(),
                            };
                            send_json(socket, &mut stats.sent, "rejected", &reply).await?;
                        }
                    }
                    Some(Ok(Message::Close(frame))) => return Ok(frame),
                    None => return Err(Disconnect::failure("eof", "no close frame")),
                    Some(Err(e)) => return Err(Disconnect::failure("receive", e)),
                    _ => {}
                }
            }
        }
    }
}

async fn send_json(
    socket: &mut WebSocket, sent: &mut u64, branch: &'static str, value: &impl Serialize,
) -> Result<(), Disconnect> {
    let json = serde_json::to_string(value).map_err(|e| Disconnect::failure(branch, e))?;
    socket.send(Message::Text(json.into())).await.map_err(|e| Disconnect::failure(branch, e))?;
    *sent += 1;
    Ok(())
}

fn note_lag(total: &mut u64, lane: &'static str, skipped: u64) {
    if *total == 0 {
        info!(lane, skipped, "ws broadcast lagged");
    }
    *total = total.saturating_add(skipped);
}

async fn recv_outbox(rx: &mut Option<broadcast::Receiver<OutboxMessage>>, lag: &mut u64) -> Option<OutboxMessage> {
    match rx {
        Some(rx) => loop {
            match rx.recv().await {
                Ok(m) => return Some(m),
                Err(broadcast::error::RecvError::Lagged(n)) => note_lag(lag, "outbox", n),
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        },
        None => std::future::pending().await,
    }
}

/// One connection's position in the committed timeline.
struct CommittedLane {
    cursor: (u64, Option<EntityId>),
    history: std::collections::VecDeque<OutboxMessage>,
    caught_up: bool,
    last_empty_commit_seq: Option<u64>,
    poll_at: tokio::time::Instant,
    /// The receiver future is dropped whenever another branch of the socket
    /// loop is ready. The running read is kept, so frequent stream chunks
    /// can neither starve it nor start it again.
    page: Option<tokio::task::JoinHandle<anyhow::Result<CommittedPage>>>,
}

struct CommittedPage {
    messages: Vec<OutboxMessage>,
    empty_at: Option<u64>,
}

impl CommittedLane {
    fn new(cursor: (u64, Option<EntityId>)) -> Self {
        Self {
            cursor,
            history: std::collections::VecDeque::new(),
            caught_up: false,
            last_empty_commit_seq: None,
            poll_at: tokio::time::Instant::now(),
            page: None,
        }
    }
}

fn committed_page(
    store: &Store, subject: EntityId, (seq, step): (u64, Option<EntityId>), last_empty: Option<u64>,
) -> anyhow::Result<CommittedPage> {
    // Sample BEFORE the scan. S1, forks and imports advance the receiving
    // ledger in the same transaction. A racing commit can cause an extra
    // scan, but cannot be hidden behind a newer empty watermark.
    let current = store.current_commit_seq()?;
    let messages = if last_empty == Some(current) {
        Vec::new()
    } else {
        shenko_subject::outbox::committed_after(store, subject, seq, step, 64)?
    };
    // An import can span multiple pages at one sequence. Only an empty
    // page proves there is nothing left after this exact cursor.
    Ok(CommittedPage { empty_at: messages.is_empty().then_some(current), messages })
}

/// One event of the committed replay lane: a durable message (with whether it
/// belongs to the connection's initial replay), or the moment the initial
/// replay drained for this connection.
/// The message is boxed to keep the caught-up variant from dragging the
/// whole envelope into every lane size (clippy::large_enum_variant).
enum CommittedReplay {
    Message(Box<OutboxMessage>, bool),
    CaughtUp,
}

async fn recv_committed(
    state: &WsState,
    lane: &mut CommittedLane,
    wake: &mut Option<broadcast::Receiver<OutboxMessage>>,
    lag: &mut u64,
) -> Result<CommittedReplay, Disconnect> {
    let Some(store) = state.read_store() else {
        return recv_outbox(wake, lag).await.map(|m| CommittedReplay::Message(Box::new(m), false))
            .ok_or_else(|| Disconnect::failure("outbox", "channel closed"));
    };
    let Some(subject_id) = state.subject_id else {
        // Missing or ambiguous local identity never selects another subject.
        return std::future::pending().await;
    };
    loop {
        if let Some(out) = lane.history.pop_front() {
            lane.cursor = (out.replay_seq, Some(out.step_id));
            return Ok(CommittedReplay::Message(Box::new(out), !lane.caught_up));
        }
        // The outbox only shortens the wait: a step imported from another Node
        // is committed without one, so the ledger is also read at the deadline.
        if lane.page.is_none() && tokio::time::Instant::now() < lane.poll_at {
            tokio::select! {
                _ = recv_wake(wake, lag, "committed") => {}
                _ = tokio::time::sleep_until(lane.poll_at) => {}
            }
        }
        let page = lane.page.get_or_insert_with(|| {
            let (reader, (seq, step)) = (std::sync::Arc::clone(store), lane.cursor);
            let last_empty = lane.last_empty_commit_seq;
            tokio::task::spawn_blocking(move || committed_page(&reader, subject_id, (seq, step), last_empty))
        });
        let read = page.await.map_err(anyhow::Error::from).and_then(|page| page);
        lane.page = None;
        let page = read.map_err(|e| Disconnect::failure("committed_replay", e))?;
        lane.last_empty_commit_seq = page.empty_at;
        lane.history.extend(page.messages);
        lane.poll_at = tokio::time::Instant::now();
        if lane.history.is_empty() {
            let just_caught_up = !lane.caught_up;
            lane.caught_up = true;
            lane.poll_at = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            if just_caught_up {
                return Ok(CommittedReplay::CaughtUp);
            }
        }
    }
}

/// Durable stream-part receiver: the store cursor is authoritative; the
/// broadcast channel only shortens the wait. A lagged or lost wake re-reads
/// the ledger, so a reconnect never depends on volatile delivery.
async fn recv_stream(
    state: &WsState,
    cursor: &mut Option<shenko_store::output_parts::OutputPartCursor>,
    history: &mut std::collections::VecDeque<shenko_store::output_parts::StoredOutputPart>,
    poll_at: &mut tokio::time::Instant,
    wake: &mut Option<broadcast::Receiver<crate::stream::StreamChunkDto>>,
    lag: &mut u64,
) -> Result<shenko_store::output_parts::StoredOutputPart, Disconnect> {
    let Some(sink) = &state.stream else {
        return std::future::pending().await;
    };
    loop {
        if let Some(chunk) = history.pop_front() {
            if history.is_empty() {
                *cursor = Some((&chunk).into());
            }
            return Ok(chunk);
        }
        // An idle cursor waits for a wake or its deadline. A wake that came
        // while this future was dropped is still queued in the receiver.
        if tokio::time::Instant::now() < *poll_at {
            tokio::select! {
                _ = recv_wake(wake, lag, "stream") => {}
                _ = tokio::time::sleep_until(*poll_at) => {}
            }
        }
        let parts = match (state.read_store(), state.subject_id) {
            (Some(store), Some(subject)) => store.output_parts_after(subject, cursor.as_ref(), 64).map_err(Into::into),
            // A standalone sink can supply its own store and subject.
            _ => sink.parts_after(cursor.as_ref(), 64),
        };
        match parts {
            Ok(parts) if !parts.is_empty() => {
                // 一次唤醒可能覆盖多页，直到读空才重新等待。
                *poll_at = tokio::time::Instant::now();
                history.extend(parts);
            }
            Ok(_) => {
                *poll_at = tokio::time::Instant::now() + std::time::Duration::from_millis(150);
            }
            Err(e) => return Err(Disconnect::failure("stream_replay", e)),
        }
    }
}

/// One broadcast wake. `None` = channel closed; `Some(())` = message or lag,
/// in both cases the durable cursor re-read is the source of truth. A closed
/// channel is dropped, so later waits last until their own deadline.
async fn recv_wake<T: Clone>(rx: &mut Option<broadcast::Receiver<T>>, lag: &mut u64, lane: &'static str) -> Option<()> {
    let Some(receiver) = rx else { return std::future::pending().await };
    match receiver.recv().await {
        Ok(_) => Some(()),
        Err(broadcast::error::RecvError::Lagged(n)) => {
            note_lag(lag, lane, n);
            // 唤醒只提示账本变化。合并积压通知后从原游标读取，重读期间的新通知仍会排队。
            *receiver = receiver.resubscribe();
            Some(())
        }
        Err(broadcast::error::RecvError::Closed) => { *rx = None; None }
    }
}

#[cfg(test)]
#[path = "../../shenko-store/tests/support/canonical_subject.rs"]
mod canonical_subject;
#[cfg(test)]
#[path = "../../shenko-store/tests/support/subject_genesis.rs"]
mod subject_genesis;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::SubmissionMode;
    use crate::presentation::SurfaceCapabilityProvider;
    use anyhow::Context;
    use shenko_types::commit::CommitRef;
    use shenko_types::ids::LedgerSeq;

    fn presentation() -> Arc<PresentationService> {
        PresentationService::new(
            8,
            SurfaceCapabilityProvider::new(false, "test-runtime".to_owned()),
        )
    }

    fn service_state() -> (
        std::path::PathBuf,
        WsState,
        Arc<WebInputService>,
        tokio::sync::mpsc::Receiver<shenko_types::inbox::InboxEvent>,
    ) {
        let dir = std::env::temp_dir().join(format!("shenko-web-input-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(shenko_store::Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let subject_id = EntityId::new();
        let presentation = presentation();
        let input = WebInputService::new(
            Arc::clone(&store),
            subject_id,
            Some(Arc::new(tx)),
            Arc::clone(&presentation),
        );
        let mut state = WsState::new();
        state.store = Some(store);
        state.subject_id = Some(subject_id);
        state.input = Some(Arc::clone(&input));
        state.presentation = Some(presentation);
        (dir, state, input, rx)
    }

    fn submission(mode: SubmissionMode) -> UserSubmission {
        UserSubmission {
            schema_version: 2,
            kind: "submit".into(),
            submission_id: "submission-1".into(),
            message_id: "message-1".into(),
            subject_id: EntityId::new().to_string(),
            mode,
            content: "继续".into(),
            attachment_refs: vec![],
            rich_content_ref: None,
            observed_step_id: None,
            observed_request_id: None,
        }
    }

    #[tokio::test]
    async fn disconnect_preserves_peer_frame_and_sent_count() -> anyhow::Result<()> {
        use futures::StreamExt;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let app = axum::Router::new().route("/ws", axum::routing::get(move |ws: WebSocketUpgrade| async move {
            ws.on_upgrade(move |mut socket| async move {
                let mut stats = SocketStats::default();
                let result = serve_socket(&mut socket, WsState::new(), None, &mut stats).await;
                let _ = tx.send((result, stats.sent)).await;
            })
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}/ws", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (mut client, _) = tokio_tungstenite::connect_async(url).await?;
        let hello = client.next().await.context("缺少 hello")??;
        assert_eq!(serde_json::from_str::<serde_json::Value>(hello.to_text()?)?["type"], "hello");
        client.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
            code: 1001u16.into(), reason: "切换页面".into(),
        })).await?;
        let (result, sent) = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv()).await?
            .context("缺少关闭记录")?;
        server.abort();
        let end = Disconnect::peer(result?);
        assert_eq!((end.branch, end.code, end.detail.as_deref()), ("peer_close", Some(1001), Some("切换页面")));
        assert_eq!(sent, 1);
        Ok(())
    }

    #[test]
    fn append_and_steer_bind_real_subject_with_next_boundary_placement() {
        let (dir, state, input, _rx) = service_state();
        let subject = state.subject_id.unwrap();
        let mut append = submission(SubmissionMode::Append);
        append.subject_id = subject.to_string();
        let accepted = input.submit(&append);
        assert!(matches!(accepted.stage, SubmissionStage::Accepted));
        assert!(accepted.placement.is_some());
        assert_eq!(
            accepted.placement.as_ref().unwrap().actual,
            crate::input::PlacementActual::NextBoundary
        );
        // Steer is durably admitted like append; without a verified in-request
        // control capability its placement is honestly next_boundary (UI02).
        let mut steer = submission(SubmissionMode::Steer);
        steer.subject_id = subject.to_string();
        steer.submission_id = "submission-steer".into();
        steer.message_id = "message-steer".into();
        let steered = input.submit(&steer);
        assert!(matches!(steered.stage, SubmissionStage::Accepted));
        let placement = steered.placement.expect("steer placement recorded");
        assert_eq!(placement.requested, SubmissionMode::Steer);
        assert_eq!(placement.actual, crate::input::PlacementActual::NextBoundary);
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wrong_subject_is_rejected_without_admission() {
        let (dir, _state, input, _rx) = service_state();
        let mut input_msg = submission(SubmissionMode::Append);
        input_msg.subject_id = EntityId::new().to_string();
        let reply = input.submit(&input_msg);
        assert!(matches!(reply.stage, SubmissionStage::Rejected));
        assert!(reply.event_id.is_none());
        drop(input);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn full_inbox_does_not_delay_durable_acceptance() {
        let (dir, state, input, _rx) = service_state();
        let mut first = submission(SubmissionMode::Append);
        first.subject_id = state.subject_id.unwrap().to_string();
        // The first wake fills the single-slot inbox while its consumer is
        // intentionally stopped (the same backpressure as a paused subject).
        input.submit(&first);
        let mut next = submission(SubmissionMode::Append);
        next.subject_id = first.subject_id.clone();
        next.submission_id = "submission-2".into();
        next.message_id = "message-2".into();
        let accepted = input.submit(&next);
        assert!(matches!(accepted.stage, SubmissionStage::Accepted));
        assert!(accepted.accepted_commit.is_some());
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn closed_writer_reconciles_lost_ack_from_original_record() {
        let (dir, state, input, _rx) = service_state();
        let mut first = submission(SubmissionMode::Append);
        first.subject_id = state.subject_id.unwrap().to_string();
        let original = input.submit(&first);
        state.store.as_ref().unwrap().close_external_writer();
        let replay = input.submit(&first);
        assert!(matches!(replay.stage, SubmissionStage::Accepted));
        assert_eq!(replay.event_id, original.event_id);
        assert_eq!(replay.accepted_commit, original.accepted_commit);
        assert_eq!(replay.replayed, Some(true));
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn conflicting_payload_cannot_rewrite_the_original_submission() {
        let (dir, state, input, _rx) = service_state();
        let mut first = submission(SubmissionMode::Append);
        first.subject_id = state.subject_id.unwrap().to_string();
        input.submit(&first);
        // The stored admission payload is the canonical dedup record.
        let payload = state.store.as_ref().unwrap()
            .web_submission(state.subject_id.unwrap(), &first.submission_id).unwrap().unwrap()
            .payload;
        first.content = "不能用原 ID 改写".into();
        assert!(matches!(input.submit(&first).stage, SubmissionStage::Conflict));
        let original = state.store.as_ref().unwrap()
            .web_submission(state.subject_id.unwrap(), &first.submission_id).unwrap().unwrap();
        assert_eq!(original.payload, payload);
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn input_history_retains_admission_order_and_withdrawal_after_reopen() -> anyhow::Result<()> {
        let (dir, state, input, mut rx) = service_state();
        let subject = state.subject_id.context("fixture has no subject identity")?;
        let store = state.store.as_ref().context("fixture has no Store")?;
        let mut first_time = None;
        for number in 0..3 {
            let mut message = submission(SubmissionMode::Append);
            message.subject_id = subject.to_string();
            message.submission_id = format!("history-{number}");
            message.message_id = format!("message-{number}");
            message.content = format!("历史正文 {number}");
            assert!(matches!(input.submit(&message).stage, SubmissionStage::Accepted));
            if number == 0 {
                first_time = Some(rx.try_recv()?.created_at
                    .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true));
            }
            // Another subject's admission creates a real gap in ledger seq;
            // it must neither appear nor terminate this subject's page.
            if number == 1 {
                let other = EntityId::new();
                let foreign = WebInputService::new(Arc::clone(store), other, None, presentation());
                let mut message = submission(SubmissionMode::Append);
                message.subject_id = other.to_string();
                assert!(matches!(foreign.submit(&message).stage, SubmissionStage::Accepted));
            }
        }
        let withdrawal = input.withdraw(&WithdrawRequest {
            schema_version: 2, kind: "withdraw".into(), submission_id: "history-0".into(),
            subject_id: subject.to_string(), cancel_id: "cancel-history-0".into(),
        });
        assert_eq!(withdrawal.withdrawal.context("withdrawal receipt is missing")?.result, "withdrawn_before_presentation");
        let page = WebInputService::history(store, subject, None, 2)?;
        assert_eq!(page.total, 3);
        assert_eq!(page.items.iter().map(|row| row.payload["submission_id"].as_str()
            .context("history row has no string submission identity"))
            .collect::<anyhow::Result<Vec<_>>>()?, ["history-2", "history-1"]);
        assert!(page.has_older);
        let before = page.next_before.context("older history cursor is missing")?;
        let accepted = input.get("history-0", &subject.to_string(), None).accepted_commit
            .context("original submission has no acceptance commit")?;
        drop(input);
        drop(state);
        let reopened = shenko_store::Store::open(dir.join("store.db"), dir.join("cas"))?;
        let older = WebInputService::history(&reopened, subject, Some(&before), 2)?;
        assert_eq!(older.total, 3);
        assert!(!older.has_older);
        assert_eq!(older.next_before, None);
        assert_eq!(older.items[0].payload["content"], "历史正文 0");
        assert_eq!(older.items[0].created_at, first_time.context("original admission wake has no timestamp")?);
        assert_eq!(older.items[0].view.accepted_commit.as_deref(), Some(accepted.as_str()));
        assert_eq!(older.items[0].view.withdrawal.as_ref().context("reopened history lost its withdrawal")?.cancel_id, "cancel-history-0");
        assert_eq!(WebInputService::history(&reopened, EntityId::new(), None, 2)?.total, 0);
        Ok(())
    }

    #[test]
    fn an_unreadable_submission_table_does_not_report_not_admitted() -> anyhow::Result<()> {
        let (dir, state, input, _rx) = service_state();
        let subject = state.subject_id.context("fixture has no subject identity")?;
        let mut message = submission(SubmissionMode::Append);
        message.subject_id = subject.to_string();
        assert!(matches!(input.submit(&message).stage, SubmissionStage::Accepted));
        // Preserve the original rows while making the normal reader fail.
        let database = rusqlite::Connection::open(dir.join("store.db"))?;
        database.execute("ALTER TABLE web_input_submissions RENAME TO retained_unavailable_submissions", [])?;
        assert_eq!(input.get(&message.submission_id, &message.subject_id, None).result, "temporarily_unavailable");
        assert!(WebInputService::history(state.store.as_ref().context("fixture has no Store")?, subject, None, 10).is_err());
        assert_eq!(database.query_row("SELECT COUNT(*) FROM retained_unavailable_submissions", [],
            |row| row.get::<_, i64>(0))?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn committed_replay_does_not_wait_for_the_writer_connection() -> anyhow::Result<()> {
        use std::time::Duration;
        let (dir, state, _input, _rx) = service_state();
        let writer = Arc::clone(state.store.as_ref().context("missing writer")?);
        assert!(writer.capabilities.wal_mode);
        let (locked, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let holder = tokio::task::spawn_blocking(move || {
            let mut locked = Some(locked);
            // Statement completion runs synchronously under ledger.conn.
            shenko_store::test_support::with_sqlite_statement_completion(&writer, move |_| {
                if let Some(signal) = locked.take() {
                    let _ = signal.send(());
                    wait.recv_timeout(Duration::from_secs(10)).expect("writer was never released");
                }
            }, || writer.current_commit_seq()).0
        });
        tokio::time::timeout(Duration::from_secs(3), ready).await??;
        let mut lane = CommittedLane::new((0, None));
        let result = tokio::time::timeout(Duration::from_secs(3),
            recv_committed(&state, &mut lane, &mut None, &mut 0)).await;
        release.send(())?;
        holder.await??;
        assert!(matches!(result??, CommittedReplay::CaughtUp));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn idle_replay_skips_lineage_until_local_wake_or_silent_import() -> anyhow::Result<()> {
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("shenko-ws-commits-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let source = Arc::new(Store::open(dir.join("source.db"), dir.join("source-cas"))?);
        let subject = subject_genesis::initialize_subject_in_with_route(&source, b"{}", None)?;
        let mut state = WsState::new();
        state.store = Some(Arc::clone(&source));
        state.subject_id = Some(subject);
        let (tx, rx) = broadcast::channel(1);
        let mut wake = Some(rx);
        let mut lag = 0;
        let mut lane = CommittedLane::new((0, None));
        assert!(matches!(recv_committed(&state, &mut lane, &mut wake, &mut lag).await?, CommittedReplay::CaughtUp));
        let reader = state.read_store().context("missing reader")?;
        assert_eq!(lane.last_empty_commit_seq, Some(source.current_commit_seq()?));
        for _ in 0..2 {
            let (page, statements) = shenko_store::test_support::with_sqlite_work_observation(reader, ||
                committed_page(reader, subject, lane.cursor, lane.last_empty_commit_seq));
            assert!(page?.messages.is_empty());
            assert_eq!(statements.len(), 1, "idle replay should only check the receiving sequence");
            assert!(statements[0].sql.contains("commit_log"));
        }

        let (head, planned) = source.load_subject(subject)?;
        let step_id = planned.step_id;
        let recorded = canonical_subject::recorded_result_with_docket(&source, &head, planned, None, &[])?;
        let next = EntityId::new();
        let step = canonical_subject::committed_candidate_with(&source, recorded, next, vec![]);
        let receipt = source.commit_step_and_advance_head(&step, &head, next)?;
        let out = shenko_subject::outbox::committed_after(&source, subject, 0, None, 1)?.pop().context("missing S1")?;
        // Make a deadline fallback impossible for the local delivery.
        lane.poll_at = tokio::time::Instant::now() + Duration::from_secs(30);
        tx.send(out)?;
        let live = tokio::time::timeout(Duration::from_secs(3),
            recv_committed(&state, &mut lane, &mut wake, &mut lag)).await??;
        assert!(matches!(live, CommittedReplay::Message(out, false) if out.step_id == step_id));
        assert_eq!(lane.last_empty_commit_seq, None);

        // A second ledger imports the same decision without any outbox wake.
        let mut archive = Vec::new();
        source.write_cognition_archive(&Default::default(), None, &mut archive)?;
        let receiver = Arc::new(Store::open(dir.join("receiver.db"), dir.join("receiver-cas"))?);
        let mut remote = WsState::new();
        remote.store = Some(Arc::clone(&receiver));
        remote.subject_id = Some(subject);
        let mut lane = CommittedLane::new((0, None));
        assert!(matches!(recv_committed(&remote, &mut lane, &mut None, &mut lag).await?, CommittedReplay::CaughtUp));
        let deadline = lane.poll_at;
        let before = receiver.current_commit_seq()?;
        receiver.import_cognition_archive(&archive[..], &Default::default())?;
        let after = receiver.current_commit_seq()?;
        assert!(after > before);
        let imported = tokio::time::timeout_at(deadline + Duration::from_secs(2),
            recv_committed(&remote, &mut lane, &mut None, &mut lag)).await??;
        assert!(tokio::time::Instant::now() >= deadline);
        assert!(matches!(imported, CommittedReplay::Message(out, false)
            if out.step_id == step_id && out.replay_seq == after && out.commit_ref == receipt.commit_ref));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn imported_output_pages_reach_stream_receiver_and_live_boundary() -> anyhow::Result<()> {
        use shenko_store::output_parts::{OutputPart, OutputPartAdmission, OutputPartKind};
        use std::collections::{BTreeMap, VecDeque};
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!("shenko-output-replay-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let source_db = dir.join("source.db");
        let source = shenko_store::Store::open(source_db.clone(), dir.join("source-cas"))?;
        let subject = EntityId::new();
        let messages = [EntityId::new(), EntityId::new()];
        let mut ordered = BTreeMap::new();
        // 144 real append admissions become one receiver-local import commit.
        // Streams and messages reuse part IDs; every part reuses chunk 0/1.
        for stream_id in [EntityId::new(), EntityId::new()] {
            for message_id in messages {
                for number in 0..18 {
                    let request_id = EntityId::new();
                    let attempt_id = EntityId::new();
                    for chunk_seq in 0..2 {
                        let part = OutputPart {
                            stream_id, message_id,
                            request_id, attempt_id,
                            part_id: format!("text/{number:02}"), part_revision: "r1".into(),
                            chunk_seq, terminal: chunk_seq == 1,
                            content: format!("{stream_id}/{message_id}/{number}/{chunk_seq}"),
                            kind: OutputPartKind::PublicText,
                        };
                        assert!(matches!(source.append_output_part(subject, &part)?,
                            OutputPartAdmission::Appended(_)));
                        ordered.insert((stream_id.to_string(), message_id.to_string(),
                            part.part_id.clone(), chunk_seq), part);
                    }
                }
            }
        }
        let imported_parts: Vec<_> = ordered.into_values().collect();
        // Identical output keys under another agent travel in the same import.
        // They must never consume a page slot or appear in this agent's stream.
        assert!(matches!(source.append_output_part(EntityId::new(), &imported_parts[0])?,
            OutputPartAdmission::Appended(_)));
        // Historical exports can carry uppercase UUID text. Keep the
        // native rows and exercise that spelling through the actual archive.
        let source_sql = rusqlite::Connection::open(source_db)?;
        assert_eq!(source_sql.execute(
            "UPDATE subject_output_parts SET stream_id=upper(stream_id), message_id=upper(message_id)", [],
        )?, imported_parts.len() + 1);
        drop(source_sql);
        let mut archive = Vec::new();
        let receipt = source.write_cognition_archive(&Default::default(), None, &mut archive)?;
        assert!(receipt.complete, "incomplete source archive: {:?}", receipt.gaps);
        let receiver_path = dir.join("receiver.db");
        let receiver_cas = dir.join("receiver-cas");
        let receiver = shenko_store::Store::open(receiver_path.clone(), receiver_cas.clone())?;
        let outcome = receiver.import_cognition_archive(&archive[..], &Default::default())?;
        assert!(outcome.conflicts.is_empty(), "import conflicts: {:?}", outcome.conflicts);
        assert!(outcome.ack(EntityId::new()).verified);
        drop(receiver);
        let receiver = Arc::new(shenko_store::Store::open(receiver_path, receiver_cas)?);
        let sink = crate::stream::StreamSink::new(Arc::clone(&receiver), subject, 16);
        let first_page = sink.parts_after(None, 64)?;
        assert_eq!(first_page.len(), 64);
        let import_commit = first_page[0].commit;
        assert!(first_page.iter().all(|row| row.commit == import_commit));
        assert_eq!(import_commit.ledger_id, receiver.ledger.ledger_id());
        assert!(sink.parts_after(None, 0)?.is_empty());
        drop(first_page);

        let mut state = WsState::new();
        state.store = Some(receiver);
        state.subject_id = Some(subject);
        state.stream = Some(Arc::clone(&sink));
        let mut wake = Some(sink.subscribe());
        let mut cursor = None;
        let mut lag = 0;
        let mut history = VecDeque::new();
        let mut expected = imported_parts;
        let imported_count = expected.len();
        let live_parts: Vec<_> = (0..20).map(|number| OutputPart {
            stream_id: EntityId::new(), message_id: EntityId::new(),
            request_id: EntityId::new(), attempt_id: EntityId::new(),
            part_id: "text/0".into(), part_revision: "r1".into(),
            chunk_seq: 0, terminal: false, content: format!("live-{number}"),
            kind: OutputPartKind::PublicText,
        }).collect();
        expected.extend(live_parts.iter().cloned());
        let mut poll_at = tokio::time::Instant::now();
        for (index, expected_part) in expected.iter().enumerate() {
            if index == 17 {
                // Broadcasts arrive while an imported page is only partly read.
                // Overflow the volatile wake channel; durable replay must win.
                for part in &live_parts {
                    sink.publish(part)?.context("live append has no commit")?;
                }
                // 下一页只能靠 Lagged 唤醒，后续页须连续补齐，不能等到轮询截止时间。
                poll_at = tokio::time::Instant::now() + Duration::from_secs(10);
            }
            let stored = tokio::time::timeout(Duration::from_secs(2),
                recv_stream(&state, &mut cursor, &mut history, &mut poll_at, &mut wake, &mut lag))
                .await.context("stream receiver stalled at a page boundary")?
                .context("stream receiver closed before the expected output")?;
            assert_eq!(&stored.part, expected_part, "wrong output at row {index}");
            assert!(history.len() < 64, "receiver exceeded its bounded replay page");
            if index < imported_count {
                assert_eq!(stored.commit, import_commit, "import split its local commit");
                assert_eq!(stored.commit_seq, import_commit.seq.0);
            } else {
                assert!(stored.commit_seq > import_commit.seq.0);
            }
            // The normal receiver still emits the established v2 wire envelope.
            let wire = serde_json::to_value(crate::stream::StreamChunkDto::from(stored))?;
            assert_eq!(wire["schema_version"], 2);
            assert_eq!(wire["type"], "stream_part");
            assert_eq!(wire["message_id"], expected_part.message_id.to_string());
            assert_eq!(wire["part_id"], expected_part.part_id);
            assert_eq!(wire["chunk_seq"], expected_part.chunk_seq);
            assert_eq!(wire["content"], expected_part.content);
            assert_eq!(wire["committed_only"], true);
        }
        assert!(history.is_empty());
        assert!(sink.parts_after(cursor.as_ref(), 64)?.is_empty());
        assert_eq!(lag, 4);

        // Cross the empty durable-read / broadcast-wait boundary as well.
        let tail = OutputPart { content: "after replay drained".into(),
            stream_id: EntityId::new(), ..live_parts[0].clone() };
        let waiting = async {
            tokio::time::timeout(Duration::from_secs(2),
                recv_stream(&state, &mut cursor, &mut history, &mut poll_at, &mut wake, &mut lag))
                .await.context("live boundary did not resume")?
                .context("live boundary closed the stream")
        };
        let publishing = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            sink.publish(&tail)
        };
        let (received, published) = tokio::join!(waiting, publishing);
        assert_eq!(received?.part, tail);
        assert!(published?.is_some());
        assert!(sink.parts_after(cursor.as_ref(), 64)?.is_empty());
        Ok(())
    }

    #[test]
    fn committed_projection_reuses_message_part_identity() {
        let step_id = EntityId::new();
        let commit_ref = CommitRef::new(EntityId::new(), LedgerSeq(700));
        let origin = shenko_store::output_parts::OutputOrigin { request_id: Some(EntityId::new()), attempt_id: Some(EntityId::new()), stream_id: Some(EntityId::new()) };
        let out = OutboxMessage {
            origin,
            kind: "thought".into(),
            step: 3,
            step_id,
            commit_ref,
            replay_seq: 7,
            text: "已提交正文".into(),
            publications: vec![],
            identity_revision: None,
        };
        let state = WsState::new();
        let historical = committed_timeline_message(OutboxMessage { origin: Default::default(), ..out.clone() }, true);
        assert!(historical.stream_id.is_none() && historical.request_id.is_none() && historical.attempt_id.is_none());
        let messages = committed_timeline_messages(&state, out, true);
        assert_eq!(messages.len(), 1);
        let first = &messages[0];
        assert!(first.observed_at.is_empty(), "replayed committed messages must not fabricate Utc::now()");
        assert_eq!(first.message_id, step_id.to_string());
        assert_eq!(first.commit_ref, commit_ref.to_string());
        assert_eq!(first.commit_seq, 7);
        assert_eq!(first.part_id, TEXT_PART_ID);
        assert_eq!(first.chunk_seq, 0);
        assert_eq!(first.terminal, Some(true));
        assert!(first.committed_only);
        assert_eq!(first.request_id, origin.request_id.map(|id| id.to_string()));
        assert_eq!(first.attempt_id, origin.attempt_id.map(|id| id.to_string()));
        assert_eq!(first.stream_id, origin.stream_id.map(|id| id.to_string()));
    }

    #[test]
    fn reopened_store_suppresses_committed_and_retired_streams_and_seeds_step() -> anyhow::Result<()> {
        use shenko_store::output_parts::{OutputPart, OutputPartKind};
        use shenko_types::ids::{BranchId, ControllerEpoch, RecordRevision, RuntimeGeneration};
        use shenko_types::output::ParsedOutput;
        use shenko_types::subject::{
            GenesisRef, StepDecision, SubjectBranchHead, SubjectGenesis, SubjectMode,
            SubjectStep, SubjectStepState,
        };
        use shenko_types::task::TaskRecord;

        let dir = std::env::temp_dir().join(format!("shenko-ui-reopen-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let db = dir.join("store.db");
        let cas = dir.join("cas");
        let agent = EntityId::new();
        let branch = BranchId::new();
        let step1_id = EntityId::new();
        let step2_retired_id = EntityId::new();
        let step2_active_id = EntityId::new();
        let active = InspectStreamIdentity { message: step2_active_id, request: EntityId::new(), attempt: EntityId::new(), stream: EntityId::new() };

        {
            let store = shenko_store::Store::open(db.clone(), cas.clone())?;
            let zero = CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO);
            let seed = store.cas.seal_object(b"{}", "application/json", "seed", "seed", 1)?.object;
            let genesis = SubjectGenesis {
                genesis_id: EntityId::new(),
                subject_id: agent,
                bootstrap_id: EntityId::new(),
                launch_id: EntityId::new(),
                seed_manifest_ref: seed.clone(),
                initial_profile_ref: seed.clone(),
                home_manifest_ref: seed.clone(),
                bootstrap_event_ref: seed.clone(),
                created_commit: zero,
            };
            let head = SubjectBranchHead {
                branch_origin: None,
                agent_id: agent,
                branch_id: branch.clone(),
                subject_root_task_id: EntityId::new(),
                controller_epoch: ControllerEpoch(1),
                software_generation: RuntimeGeneration::default(),
                genesis_ref: GenesisRef { ledger_id: store.ledger.ledger_id(), genesis_id: genesis.genesis_id },
                committed_step_no: 0,
                committed_step_id: None,
                committed_at: zero,
                next_step_id: step1_id,
                mode: SubjectMode::Active,
                mode_reason_ref: None,
                record_revision: RecordRevision(0),
            };
            let step1 = SubjectStep {
                step_id: step1_id,
                branch_id: branch.clone(),
                step_no: 1,
                expected_parent_commit: zero,
                controller_epoch: ControllerEpoch(1),
                software_generation: RuntimeGeneration::default(),
                state: SubjectStepState::Planned,
                input_plan_ref: None,
                context_revision: None,
                active_request_id: None,
                active_attempt_id: None,
                model_result_ref: None,
                model_outcome_ref: None,
                decision_ref: None,
                commit_ref: None,
                retry_reason_ref: None,
                record_revision: RecordRevision(0),
                created_by_step_id: None,
            };
            let root = TaskRecord::subject_root(head.subject_root_task_id, agent, seed.clone(), zero);
            store.initialize_genesis(&genesis, &head, &step1, &root)?;

            // Append durable stream parts for committed, retired, and active steps.
            for (msg_id, text) in [
                (step1_id, "第一轮流式"),
                (step2_retired_id, "被拒绝的草稿"),
                (step2_active_id, "正在进行的第二轮"),
            ] {
                store.append_output_part(agent, &OutputPart {
                    stream_id: active.stream,
                    request_id: active.request,
                    attempt_id: active.attempt,
                    message_id: msg_id,
                    part_id: TEXT_PART_ID.into(),
                    part_revision: "r1".into(),
                    chunk_seq: 0,
                    content: text.into(),
                    kind: OutputPartKind::PublicText,
                    terminal: false,
                })?;
            }

            // Seal real Step 1 decision in CAS and persist committed/retired/active states.
            let decision = StepDecision {
                schema_version: 9,
                step_id: step1_id,
                output: ParsedOutput {
                    direct_input_ids: Vec::new(), schema_version: 1,
                    step_id: step1_id,
                    raw_ref: seed.clone(),
                    text: "第一轮已提交".into(),
                    controls: vec![],
                },
                identity_intent: None,
                input_plan_ref: seed.clone(),
                model_result_ref: Some(seed.clone()),
                applied_steering_refs: vec![],
                event_dispositions: vec![],
                delegated_task_intents: vec![],
                child_dialogue_intents: vec![],
                memory_intents: vec![],
                policy_intents: vec![],
                publication_intents: vec![],
                pending_obligations: vec![],
                unknown_acknowledgements: vec![],
                attention_policy: None,
                evidence_refs: vec![],
                successor_step_id: step2_retired_id,
            };
            let dec_ref = store.cas.seal_object(
                &serde_json::to_vec(&decision)?, "application/json", "decisions", "StepDecision", 9,
            )?.object;
            let commit1 = CommitRef::new(store.ledger.ledger_id(), LedgerSeq(50));
            let committed_step1 = SubjectStep {
                state: SubjectStepState::Committed,
                decision_ref: Some(dec_ref),
                commit_ref: Some(commit1),
                record_revision: RecordRevision(2),
                ..step1.clone()
            };
            let retired_step2 = SubjectStep {
                step_id: step2_retired_id,
                step_no: 2,
                state: SubjectStepState::Retired,
                expected_parent_commit: commit1,
                record_revision: RecordRevision(1),
                ..step1.clone()
            };
            let active_step2 = SubjectStep {
                step_id: step2_active_id,
                step_no: 2,
                state: SubjectStepState::AwaitingModel,
                active_request_id: Some(active.request),
                active_attempt_id: Some(active.attempt),
                expected_parent_commit: commit1,
                record_revision: RecordRevision(0),
                ..step1.clone()
            };
            let advanced_head = SubjectBranchHead {
                committed_step_no: 1,
                committed_step_id: Some(step1_id),
                committed_at: commit1,
                next_step_id: step2_active_id,
                record_revision: RecordRevision(2),
                ..head
            };
            drop(store);

            let conn = rusqlite::Connection::open(&db)?;
            conn.execute(
                "UPDATE subject_steps SET state='committed', record_revision=2, data=?1, updated_commit_seq=50 WHERE step_id=?2",
                rusqlite::params![serde_json::to_string(&committed_step1)?, step1_id.to_string()],
            )?;
            conn.execute(
                "INSERT INTO subject_steps (step_id, branch_id, step_no, state, record_revision, data, updated_commit_seq) VALUES (?1,?2,2,'retired',1,?3,60)",
                rusqlite::params![step2_retired_id.to_string(), branch.0.to_string(), serde_json::to_string(&retired_step2)?],
            )?;
            conn.execute(
                "INSERT INTO subject_steps (step_id, branch_id, step_no, state, record_revision, data, updated_commit_seq) VALUES (?1,?2,2,'awaiting_model',0,?3,70)",
                rusqlite::params![step2_active_id.to_string(), branch.0.to_string(), serde_json::to_string(&active_step2)?],
            )?;
            conn.execute(
                "UPDATE subject_branch_heads SET committed_step_no=1, committed_step_id=?1, next_step_id=?2, record_revision=2, data=?3, updated_commit_seq=70 WHERE agent_id=?4",
                rusqlite::params![step1_id.to_string(), step2_active_id.to_string(), serde_json::to_string(&advanced_head)?, agent.to_string()],
            )?;
        }

        // Reopen Store + UiServer from disk (simulating process restart).
        let reopened = Arc::new(shenko_store::Store::open(db, cas)?);
        assert!(reopened.load_subject(agent).is_ok(), "reopened fixture must load valid subject head");
        let server = crate::server::UiServer::new(0).with_store(Arc::clone(&reopened));
        assert_eq!(server.ws_state().live.last_step(), Some(1), "reopen must retain persisted step count");
        assert!(server.ws_state().live.last_outbox_observed_at().is_none(), "reopen must not fabricate observed_at");
        assert_eq!(stream_part_disposition(&reopened, agent, InspectStreamIdentity { message: step1_id, ..active }), StreamStepDisposition::Suppress);
        assert_eq!(stream_part_disposition(&reopened, agent, InspectStreamIdentity { message: step2_retired_id, ..active }), StreamStepDisposition::Suppress);
        assert_eq!(stream_part_disposition(&reopened, agent, active), StreamStepDisposition::EmitLive);
        assert_eq!(is_stream_retired_or_superseded(&reopened, agent, InspectStreamIdentity { message: step2_retired_id, ..active }), Some("retired"));
        assert_eq!(is_stream_retired_or_superseded(&reopened, agent, InspectStreamIdentity { message: step1_id, ..active }), None);
        assert_eq!(is_stream_retired_or_superseded(&reopened, agent, active), None);
        let previous = InspectStreamIdentity { request: EntityId::new(), ..active };
        assert_eq!(stream_part_disposition(&reopened, agent, previous), StreamStepDisposition::Suppress);
        assert_eq!(is_stream_retired_or_superseded(&reopened, agent, previous), Some("attempt_superseded"));
        let cursor = reopened.live_output_replay_start(agent)?.context("current stream cursor")?;
        let current = reopened.output_parts_after(agent, Some(&cursor), 10)?;
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].part.message_id, step2_active_id);
        assert_eq!(crate::stream::StreamChunkDto::from(current[0].clone()).recorded_at.as_deref(), Some(current[0].created_at.as_str()));
        assert!(reopened.live_output_replay_start(EntityId::new())?.is_none());
        // Raw subject_output_parts facts remain intact on disk (never deleted).
        assert_eq!(reopened.output_parts_after(agent, None, 10)?.len(), 3);
        // Committed step still replays cleanly after reopen.
        let committed = shenko_subject::outbox::committed_after(&reopened, agent, 0, None, 10)?;
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].step, 1);
        assert_eq!(committed[0].text, "第一轮已提交");
        // A cursor continues only in the process and on the branch it came from.
        let state = server.ws_state();
        let uri: Uri = format!("/ws?branch={}&epoch={}&after_seq={}&after_step={step1_id}",
            branch.0, state.replay_epoch, committed[0].commit_ref.seq.0).parse()?;
        let Query(resume) = Query::<ResumeCursor>::try_from_uri(&uri)?;
        let current = state.timeline_head().map(|(branch, _)| branch);
        let start = state.replay_start(Some(resume.clone()), current);
        assert_eq!(start, LaneStart { cursor: (50, Some(step1_id)), resumed: true, floor: None });
        assert!(shenko_subject::outbox::committed_after(&reopened, agent, 50, Some(step1_id), 10)?.is_empty());
        for stale in [
            state.replay_start(Some(resume.clone()), Some(EntityId::new())),
            state.replay_start(Some(ResumeCursor { epoch: EntityId::new(), ..resume.clone() }), current),
            // An unknown step at a real sequence, and a real step at another one.
            state.replay_start(Some(ResumeCursor { after_step: EntityId::new(), ..resume.clone() }), current),
            state.replay_start(Some(ResumeCursor { after_seq: 51, ..resume }), current),
        ] {
            assert_eq!(stale, LaneStart::default());
        }
        assert!(reopened.trajectory_revision(agent).is_ok());
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }
}
